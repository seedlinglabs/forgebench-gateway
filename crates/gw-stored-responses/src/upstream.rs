//! One send to OpenAI, never two.

use crate::contract::{Wire, strict_object};
use crate::json::encode;
use crate::reply::{self, Accepted, Expected, MAX_BYTES, Rejected, Usage};
use bytes::Bytes;
use gw_types::{
    AttemptCx, AuthStyle, Body, BoxFuture, ErrorKind, GatewayError, Outbound, ProviderClient,
    ProviderReply, Sent, Target, Value,
};
use std::sync::Arc;
use tokio::time::Instant;

const URL: &str = "https://api.openai.com/v1/responses";

/// HTTP method.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verb {
    /// Create.
    Post,
    /// Read.
    Get,
    /// Delete.
    Delete,
}

/// A provider client with methods. `gw_types::ProviderClient` can only POST; INTERFACE_NOTES.md
/// asks for the rest. Same rules: only 2xx is a reply, and `AttemptCx::mark_sent` comes before
/// the first byte.
pub trait StoredClient: Send + Sync {
    /// Send once. Never repeat anything after the first byte.
    fn send<'a>(
        &'a self,
        verb: Verb,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>>;
}

/// Today's client. It creates, and refuses to read or delete, because it would send a POST.
pub struct PostOnly(pub Arc<dyn ProviderClient>);

impl StoredClient for PostOnly {
    fn send<'a>(
        &'a self,
        verb: Verb,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        match verb {
            Verb::Post => self.0.send(out, target, cx),
            _ => Box::pin(std::future::ready(Err(GatewayError::unavailable(
                "The provider client has no such method",
            )))),
        }
    }
}

/// Why there is nothing to show. It holds no text of the provider.
#[derive(Clone, Debug, Default)]
pub(crate) struct Failed {
    /// The provider's status, if one arrived.
    pub status: Option<u16>,
    /// Certainly nothing was sent.
    pub unsent: bool,
    /// The reply was refused, but its cost is known.
    pub usage: Option<Usage>,
    /// The provider's name for the request.
    pub request_id: Option<(&'static str, String)>,
    /// The provider was too busy and did nothing ([`AttemptCx::turned_away`]). For the log.
    pub busy: Option<String>,
}

pub(crate) struct Upstream<'a> {
    pub client: &'a dyn StoredClient,
    pub target: &'a Target,
    pub snapshots: &'a [String],
}

impl Upstream<'_> {
    fn attempt(&self) -> AttemptCx {
        let mut cx = AttemptCx::new(Instant::now() + self.target.timeout);
        cx.secrets = vec![self.target.key.clone()];
        cx
    }

    pub async fn create(&self, wire: &Wire, capture: bool) -> Result<Accepted, Failed> {
        let cx = self.attempt();
        let unsent = || Failed { unsent: true, ..Failed::default() };
        let sent = encode(&wire.body).ok_or_else(unsent)?;
        let answer = self.exchange(Verb::Post, URL.into(), sent.clone().into(), &cx).await;
        let failed = |status, usage| Failed {
            status,
            unsent: false,
            usage,
            request_id: cx.evidence.request_id().map(|(name, id)| (name, id.to_owned())),
            busy: None,
        };
        let data = match answer {
            Ok(data) => data,
            Err(Failed { unsent: true, .. }) => return Err(unsent()),
            Err(Failed { status, .. }) if cx.turned_away() => {
                return Err(Failed { busy: Some(busy(status, &cx)), ..failed(status, None) });
            }
            Err(Failed { status, .. }) => return Err(failed(status, None)),
        };
        let (key, limit) = (self.target.key.expose(), wire.output);
        let expected = Expected::Created { wire: &wire.body, sent: &sent, limit, capture };
        match reply::accept(&data, &self.target.model, key, self.snapshots, &expected) {
            // A reply that came too late has still been paid.
            Ok(reply) if Instant::now() >= cx.deadline => Err(failed(Some(200), Some(reply.usage))),
            Ok(reply) => Ok(reply),
            Err(Rejected::Incomplete(usage)) => Err(failed(Some(200), Some(usage))),
            Err(Rejected::Invalid) => Err(failed(Some(200), None)),
        }
    }

    pub async fn read(
        &self,
        upstream_id: &str,
        local_id: &str,
        projection: Option<&str>,
    ) -> Result<Accepted, Failed> {
        let cx = self.attempt();
        let url = self.resource(upstream_id, local_id)?;
        let data = self.exchange(Verb::Get, url, Bytes::new(), &cx).await?;
        let expected = Expected::Read { upstream_id, local_id, projection };
        let key = self.target.key.expose();
        reply::accept(&data, &self.target.model, key, self.snapshots, &expected)
            .ok()
            .filter(|_| Instant::now() < cx.deadline)
            .ok_or(Failed { status: Some(200), ..Failed::default() })
    }

    pub async fn delete(&self, upstream_id: &str, local_id: &str) -> Result<Value, Failed> {
        let cx = self.attempt();
        let url = self.resource(upstream_id, local_id)?;
        let data = self.exchange(Verb::Delete, url, Bytes::new(), &cx).await?;
        reply::accept_deleted(&data, self.target.key.expose(), upstream_id, local_id)
            .filter(|_| Instant::now() < cx.deadline)
            .ok_or(Failed { status: Some(200), ..Failed::default() })
    }

    /// The ID comes from an authenticated record. It is checked again, because it becomes a path.
    fn resource(&self, upstream_id: &str, local_id: &str) -> Result<String, Failed> {
        let key = self.target.key.expose();
        let fits = reply::is_upstream_id(upstream_id)
            && !local_id.contains(upstream_id)
            && !upstream_id.contains(key)
            && !local_id.contains(key);
        if fits { Ok(format!("{URL}/{upstream_id}")) } else { Err(Failed::default()) }
    }

    /// Send, and read one JSON object of limited size.
    async fn exchange(
        &self,
        verb: Verb,
        url: String,
        body: Bytes,
        cx: &AttemptCx,
    ) -> Result<Value, Failed> {
        let mut headers =
            vec![("accept", "application/json".into()), ("accept-encoding", "identity".into())];
        if verb == Verb::Post {
            headers.push(("content-type", "application/json".into()));
        }
        let out = Outbound { url, headers, auth: AuthStyle::Bearer, body: Body::Owned(body) };
        let work = async {
            let mut answer =
                self.client.send(verb, out, self.target, cx).await.map_err(|error| Failed {
                    status: error.status.filter(|_| error.kind == ErrorKind::Provider),
                    unsent: error.sent == Sent::No && cx.sent() == Sent::No,
                    ..Failed::default()
                })?;
            let status = answer.head.status;
            let refused = || Failed { status: Some(status), ..Failed::default() };
            let data = match status {
                200 => collect(&mut answer).await,
                _ => None,
            };
            answer.body.close().await;
            data.and_then(|data| strict_object(&data)).ok_or_else(refused)
        };
        match tokio::time::timeout_at(cx.deadline, work).await {
            Ok(result) => result,
            Err(_) => Err(Failed { unsent: cx.sent() == Sent::No, ..Failed::default() }),
        }
    }
}

/// What a released attempt leaves in the log, in case the provider bills it all the same.
fn busy(status: Option<u16>, cx: &AttemptCx) -> String {
    let show = |text: Option<String>| text.unwrap_or_else(|| "unknown".to_owned());
    let status = show(status.map(|status| status.to_string()));
    let id = cx.evidence.request_id().map(|(_, id)| id.to_owned());
    format!("The provider was too busy. Status {status}, its request {}", show(id))
}

async fn collect(answer: &mut ProviderReply) -> Option<Vec<u8>> {
    let coding = answer.head.header("content-encoding").unwrap_or("identity");
    if !coding.eq_ignore_ascii_case("identity") {
        return None;
    }
    let length = match answer.head.header("content-length") {
        None => None,
        Some(text) => Some(text.parse::<usize>().ok().filter(|n| *n <= MAX_BYTES)?),
    };
    let mut data = Vec::new();
    while let Some(chunk) = answer.body.next().await.ok()? {
        if data.len() + chunk.len() > MAX_BYTES {
            return None;
        }
        data.extend_from_slice(&chunk);
    }
    (length.is_none_or(|length| length == data.len())).then_some(data)
}
