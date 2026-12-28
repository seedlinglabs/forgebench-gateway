//! One bounded exchange with the provider. Ported from `batch_transport.py`.

use crate::error::{Error, Result};
use bytes::{Bytes, BytesMut};
use gw_types::{
    AttemptCx, AuthStyle, Body, BoxFuture, GatewayError, JsonText, Outbound, ProviderReply, Target,
    Value,
};
use tokio::time::{Instant, timeout_at};

/// The HTTP methods of the Files and Batches APIs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum Method {
    Get,
    Post,
    Delete,
}

/// The provider client. [`ProviderClient`](gw_types::ProviderClient) only sends POST. When
/// `Outbound` has a method, this trait goes away.
///
/// The rules are the same: at most one write, [`AttemptCx::mark_sent`] before the first byte,
/// only 2xx is a reply, and no redirects.
pub trait Http: Send + Sync {
    /// Send one request.
    fn send<'a>(
        &'a self,
        method: Method,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, std::result::Result<ProviderReply, GatewayError>>;
}

/// The longest reply that isn't the content of a file.
pub(crate) const METADATA: usize = 1 << 20;

pub(crate) struct Ask<'a> {
    pub method: Method,
    /// From `/v1` on.
    pub path: &'a str,
    pub mime: Option<String>,
    pub body: Bytes,
    pub limit: usize,
}

impl<'a> Ask<'a> {
    pub fn get(path: &'a str, limit: usize) -> Self {
        Self { method: Method::Get, path, mime: None, body: Bytes::new(), limit }
    }
}

/// A context for one request to this target.
pub(crate) fn attempt(target: &Target) -> AttemptCx {
    AttemptCx::new(Instant::now() + target.timeout)
}

/// The status and the whole body.
pub(crate) async fn exchange(
    http: &dyn Http,
    target: &Target,
    cx: &AttemptCx,
    ask: Ask<'_>,
) -> Result<(u16, Bytes)> {
    let mut headers = vec![("accept-encoding", "identity".to_owned())];
    headers.extend(ask.mime.map(|mime| ("content-type", mime)));
    if ask.method == Method::Delete {
        headers.push(("accept", "application/json".to_owned()));
    }
    let out = Outbound {
        url: format!("https://api.openai.com{}", ask.path),
        headers,
        auth: AuthStyle::Bearer,
        body: Body::Owned(ask.body),
    };
    let work = async {
        let mut reply = http.send(ask.method, out, target, cx).await?;
        let head = &reply.head;
        let plain = |encoding: &str| encoding.eq_ignore_ascii_case("identity");
        let length = match head.header("content-length") {
            Some(text) => Some(text.parse::<usize>().map_err(|_| Error::Provider(502))?),
            None => None,
        };
        if !head.header("content-encoding").is_none_or(plain)
            || length.is_some_and(|length| length > ask.limit)
        {
            return Err(Error::Provider(502));
        }
        let (status, mut data) = (head.status, BytesMut::with_capacity(length.unwrap_or(0)));
        while let Some(chunk) = reply.body.next().await? {
            if chunk.len() > length.unwrap_or(ask.limit).saturating_sub(data.len()) {
                reply.body.close().await;
                return Err(Error::Provider(502));
            }
            data.extend_from_slice(&chunk);
        }
        if length.is_some_and(|length| length != data.len()) {
            return Err(Error::Provider(502));
        }
        Ok((status, data.freeze()))
    };
    timeout_at(cx.deadline, work).await.unwrap_or(Err(Error::Failed))
}

/// A reply that must be exactly one unambiguous JSON object and status 200.
pub(crate) fn object(reply: &(u16, Bytes)) -> Result<Value> {
    let text = JsonText::client(reply.1.clone()).map_err(|_| Error::Provider(502))?;
    let value = text.value();
    if reply.0 != 200 || value.as_object().is_none() || value.get("error").is_some() {
        return Err(Error::Provider(502));
    }
    Ok(value)
}
