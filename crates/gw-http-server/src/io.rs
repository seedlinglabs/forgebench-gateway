//! One client socket, plain or with TLS.
use bytes::BytesMut;
use std::io::{self, IoSlice};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::server::TlsStream;

pub(crate) enum Io {
    Tcp(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl Io {
    fn tcp(&self) -> &TcpStream {
        match self {
            Io::Tcp(s) => s,
            Io::Tls(s) => s.get_ref().0,
        }
    }

    /// Append what is available, waiting for the first byte. Returns 0 if the client has left.
    /// Safe to cancel. A plain connection holds no buffer while it waits.
    pub(crate) async fn fill(&mut self, buf: &mut BytesMut, want: usize) -> usize {
        match self {
            Io::Tcp(s) => loop {
                if s.readable().await.is_err() {
                    return 0;
                }
                room(buf, want);
                match s.try_read_buf(buf) {
                    Ok(n) => return n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => release(buf),
                    Err(_) => return 0,
                }
            },
            Io::Tls(s) => {
                room(buf, want);
                s.read_buf(buf).await.unwrap_or(0)
            }
        }
    }

    pub(crate) async fn write(&mut self, parts: &[IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Io::Tcp(s) => s.write_vectored(parts).await,
            Io::Tls(s) => s.write_vectored(parts).await,
        }
    }

    /// Without this, TLS keeps the last record to itself.
    pub(crate) async fn flush(&mut self) -> io::Result<()> {
        match self {
            Io::Tcp(_) => Ok(()),
            Io::Tls(s) => s.flush().await,
        }
    }

    pub(crate) async fn shutdown(&mut self) {
        let _ = match self {
            Io::Tcp(s) => s.shutdown().await,
            Io::Tls(s) => s.shutdown().await,
        };
    }

    /// Whether the client has closed its side, even if bytes before that are still unread.
    pub(crate) async fn hung_up(&self) -> bool {
        match self.tcp().ready(tokio::io::Interest::READABLE).await {
            Ok(ready) => ready.is_read_closed() || ready.is_error(),
            Err(_) => true,
        }
    }

    /// Make the coming close a reset, so that the client can't mistake it for a proper end.
    pub(crate) fn reset_on_close(&self) {
        let _ = self.tcp().set_zero_linger();
    }
}

fn room(buf: &mut BytesMut, want: usize) {
    if buf.capacity() == buf.len() {
        buf.reserve(want.max(4 << 10));
    }
}

fn release(buf: &mut BytesMut) {
    if buf.is_empty() {
        *buf = BytesMut::new();
    }
}
