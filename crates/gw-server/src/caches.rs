//! Lends the caches of `gw-discovery` to the runner of `gw-attempts`, which knows only the trait.

use bytes::Bytes;
use gw_attempts::{Filled, LocalAnswer, LocalReplies, Upstream};
use gw_discovery::{ChatCache, ChatReuse, EmbeddingCache, EmbeddingReuse, Query, Reused};
use gw_policy_config::{CacheConfig, Route};
use gw_types::{
    BoxFuture, Caller, ConfigError, GatewayError, Gone, HttpRequest, Operation, ResponseWriter,
};
use std::sync::Arc;
use tokio::time::Instant;

/// The name of the reply check that every reply passes here. Python can choose others (ruling D8).
const CONTRACT: &str = "enforce";

/// The caches that the policy asks for. In memory, and only of this process.
pub(crate) struct Caches {
    chat: Option<ChatCache>,
    embedding: Option<EmbeddingCache>,
}

impl Caches {
    pub fn new(config: &CacheConfig) -> Result<Self, ConfigError> {
        Ok(Self {
            chat: config.chat.as_ref().map(ChatCache::new).transpose()?,
            embedding: config.embedding.as_ref().map(EmbeddingCache::new).transpose()?,
        })
    }

    /// The place of one checked request, or `None` if it has nothing to do with a cache. `op` is
    /// what the client called: a converted request is never cached. `restricted` says that the
    /// alias has tool rules.
    pub fn bind(
        &self,
        op: Operation,
        route: Option<&Route>,
        caller: &Caller,
        req: &HttpRequest,
        restricted: bool,
    ) -> Option<Arc<dyn LocalReplies>> {
        gw_discovery::cacheable_target(route?)?;
        let query = Query::parse(req.query.as_deref());
        let (headers, body) = (&req.headers, &req.body);
        match op {
            Operation::Chat => {
                let bound = self.chat.as_ref()?.request(caller, headers, &query, body, restricted);
                Some(Arc::new(Chat(bound?)))
            }
            Operation::Embeddings => {
                let bound = self.embedding.as_ref()?.request(caller, headers, &query, body);
                Some(Arc::new(Embedding(bound?)))
            }
            _ => None,
        }
    }
}

fn answer(found: Reused) -> LocalAnswer {
    match found {
        Reused::Hit { body, delivered } => LocalAnswer::Hit { body, delivered },
        Reused::Miss => LocalAnswer::Miss,
        Reused::Bypass => LocalAnswer::Bypass,
    }
}

fn filled<'a>(reply: &Filled<'a>) -> gw_discovery::Filled<'a> {
    gw_discovery::Filled { head: reply.head, raw: reply.raw, body: reply.body }
}

struct Chat(ChatReuse);
impl LocalReplies for Chat {
    fn acquire<'a>(
        &'a self,
        upstream: Upstream<'a>,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<LocalAnswer, GatewayError>> {
        Box::pin(async move {
            let found = self.0.acquire(upstream.body, upstream.model, CONTRACT, deadline).await;
            found.map(answer)
        })
    }

    fn done(&self, reply: Option<Filled<'_>>) {
        self.0.done(reply.as_ref().map(filled));
    }
}

struct Embedding(EmbeddingReuse);
impl LocalReplies for Embedding {
    fn acquire<'a>(
        &'a self,
        _: Upstream<'a>,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<LocalAnswer, GatewayError>> {
        Box::pin(async move { self.0.acquire(deadline).await.map(answer) })
    }

    fn done(&self, reply: Option<Filled<'_>>) {
        let model = reply.as_ref().map_or("", |reply| reply.model);
        self.0.done(reply.as_ref().map(filled), model);
    }
}

/// Says that a hit was free, where the policy wants `x-litellm-response-cost`. The runner writes
/// that header only for replies of a provider.
pub(crate) struct Free<'a>(pub &'a mut dyn ResponseWriter);
impl ResponseWriter for Free<'_> {
    fn buffered(
        &mut self,
        status: u16,
        mut headers: Vec<(String, String)>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        if headers.iter().any(|(name, value)| name == "x-forgebench-cache" && value == "hit") {
            headers.push(("x-litellm-response-cost".to_owned(), "0".to_owned()));
        }
        self.0.buffered(status, headers, body)
    }
    fn start(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        self.0.start(status, headers)
    }
    fn chunk<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), Gone>> {
        self.0.chunk(data)
    }
    fn end(&mut self) -> BoxFuture<'_, Result<(), Gone>> {
        self.0.end()
    }
    fn gone(&mut self) -> BoxFuture<'_, ()> {
        self.0.gone()
    }
    fn cut(&self) -> bool {
        self.0.cut()
    }
    fn broke_off(&mut self, upstream: Option<&str>) {
        self.0.broke_off(upstream);
    }
}
