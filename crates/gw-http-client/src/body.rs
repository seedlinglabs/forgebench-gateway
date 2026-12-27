//! The body of a 2xx reply. It reads from the provider only when asked, so a slow client slows
//! the provider down.

use crate::dial::Io;
use crate::errors::{Fail, Kind};
use crate::inflate::Inflater;
use crate::pool::Lease;
use crate::wire::{Framing, invalid};
use bytes::{Bytes, BytesMut};
use gw_types::{BoxFuture, GatewayError, ProviderBody, Secret};
use std::io;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::time::{Instant, timeout_at};

const READ: usize = 16 * 1024;

/// One connection in use, with what was read from it but not used yet.
pub(crate) struct Conn {
    pub io: Io,
    pub lease: Lease,
    pub buf: BytesMut,
}

impl Conn {
    /// Read more. `Ok(false)` at the end of the connection.
    pub async fn fill(&mut self) -> Result<bool, Fail> {
        self.buf.reserve(READ);
        match self.io.read_buf(&mut self.buf).await {
            Ok(n) => Ok(n > 0),
            // TLS without its closing message. The missing part could be anything.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                Err(invalid("Connection closed without a TLS close"))
            }
            Err(e) => Err(Fail::new(Kind::ReadError, e.kind().to_string())),
        }
    }

    /// Back to the pool, unless the provider sent more than its reply.
    pub fn keep(self) {
        if self.buf.is_empty() {
            self.lease.keep(self.io);
        }
    }
}

/// The part of a body that knows where it ends.
pub(crate) struct Framed {
    /// `None` once the body ended or broke.
    pub conn: Option<Conn>,
    pub framing: Framing,
    pub reusable: bool,
}

impl Framed {
    /// The next bytes, still compressed. `None` at a proven end. Safe to cancel.
    pub async fn next(&mut self) -> Result<Option<Bytes>, Fail> {
        loop {
            if self.framing.done() {
                self.release();
                return Ok(None);
            }
            let Some(conn) = &mut self.conn else { return Err(invalid("Response body is closed")) };
            let (data, result) = self.framing.take(&mut conn.buf);
            if self.framing.done() {
                self.release(); // Now, and not only when the caller asks for more.
            } else if result.is_err() {
                self.conn = None;
            }
            if !data.is_empty() {
                // After an error the next call finds no connection and fails too.
                return Ok(Some(data));
            }
            result?;
            let Some(conn) = &mut self.conn else { continue };
            match conn.fill().await {
                Ok(true) => {}
                Ok(false) if matches!(self.framing, Framing::Close) => self.framing = Framing::Done,
                Ok(false) => {
                    self.conn = None;
                    return Err(invalid("Connection closed before the end of the body"));
                }
                Err(fail) => {
                    self.conn = None;
                    return Err(fail);
                }
            }
        }
    }

    fn release(&mut self) {
        if let Some(conn) = self.conn.take().filter(|_| self.reusable) {
            conn.keep();
        }
    }
}

pub(crate) struct Body {
    pub framed: Framed,
    pub inflater: Option<Inflater>,
    /// Compressed bytes that were not decoded yet.
    pub packed: Bytes,
    pub deadline: Instant,
    /// `None` for a buffered reply: the deadline then covers all of it.
    pub idle: Option<Duration>,
    /// When the present wait for the provider ends. A caller that cancels `next` and calls it
    /// again continues the same wait.
    pub idle_until: Option<Instant>,
    pub started: bool,
    pub failed: Option<Fail>,
    /// Bytes that may still come, if the request had a limit.
    pub left: Option<u64>,
    pub secrets: Vec<Secret>,
}

impl Body {
    async fn step(&mut self) -> Result<Option<Bytes>, Fail> {
        loop {
            if let Some(inflater) = &mut self.inflater {
                let decoding = |why| Fail::new(Kind::DecodingError, why);
                let out = inflater.step(&mut self.packed).map_err(decoding)?;
                if !out.is_empty() {
                    return Ok(Some(out.into()));
                }
            }
            let next = match self.idle.filter(|_| self.started) {
                Some(idle) => {
                    let until = *self.idle_until.get_or_insert_with(|| Instant::now() + idle);
                    let next = timeout_at(until, self.framed.next()).await;
                    self.idle_until = None;
                    next.map_err(|_| Fail::new(Kind::ReadTimeout, "Provider stream idle timeout"))?
                }
                None => timeout_at(self.deadline, self.framed.next())
                    .await
                    .map_err(|_| Fail::deadline())?,
            }?;
            match (next, &self.inflater) {
                (Some(data), Some(_)) => self.packed = data,
                (None, Some(inflater)) if !inflater.finished() => {
                    return Err(Fail::new(Kind::DecodingError, "Compressed body ended early"));
                }
                (next, _) => return Ok(next),
            }
        }
    }
}

impl ProviderBody for Body {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, GatewayError>> {
        Box::pin(async {
            let result = match &self.failed {
                Some(fail) => Err(fail.clone()), // Once broken, always broken.
                None => self.step().await.and_then(|next| {
                    if let (Some(left), Some(chunk)) = (&mut self.left, &next) {
                        *left = left.checked_sub(chunk.len() as u64).ok_or_else(Fail::too_large)?;
                    }
                    Ok(next)
                }),
            };
            result.inspect(|next| self.started |= next.is_some()).map_err(|fail| {
                self.framed.conn = None;
                self.failed = Some(fail.clone());
                fail.accepted(self.secrets.iter().map(Secret::expose))
            })
        })
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        // A connection with an unread body is dropped here. After a clean end it is back in
        // the pool already.
        self.framed.conn = None;
        if !self.framed.framing.done() && self.failed.is_none() {
            self.failed = Some(invalid("Response body is closed"));
        }
        Box::pin(std::future::ready(()))
    }
}

/// Read a whole reply of at most `limit` bytes.
///
/// A longer one is an error with an unknown proof, because the provider may bill it.
pub async fn read_all(body: &mut dyn ProviderBody, limit: usize) -> Result<Bytes, GatewayError> {
    let mut all = BytesMut::new();
    let mut first: Option<Bytes> = None;
    while let Some(chunk) = body.next().await? {
        if first.as_ref().map_or(0, Bytes::len) + all.len() + chunk.len() > limit {
            body.close().await;
            return Err(GatewayError::reply_rejected("Provider reply too large"));
        }
        if first.is_none() && all.is_empty() {
            first = Some(chunk); // Most replies are one chunk. Don't copy it.
        } else {
            all.extend_from_slice(&first.take().unwrap_or_default());
            all.extend_from_slice(&chunk);
        }
    }
    Ok(first.unwrap_or_else(|| all.freeze()))
}
