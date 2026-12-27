//! Connects stored responses (P26) and batches (P27, P28) to the real provider client.
//! Proposed as `gw-server/src/managed_http.rs`. `tests/managed.rs` tests this very file.

use gw_batches::Http;
use gw_http_client::{Client, Method, ObjectRequest};
use gw_stored_responses::{StoredClient, Verb};
use gw_types::{AttemptCx, BoxFuture, GatewayError, Outbound, ProviderReply, Target};
use std::sync::Arc;

/// Above the largest reply either crate accepts: a result file of 50 MiB. Both also check
/// their own smaller limits.
const MAX_REPLY: u64 = 50 << 20;

/// Implements the traits of both crates.
pub struct ManagedHttp {
    client: Arc<Client>,
    direct: bool,
}

impl ManagedHttp {
    /// For stored responses. Python never sends those through a proxy.
    pub fn stored(client: Arc<Client>) -> Self {
        Self { client, direct: true }
    }

    /// For files and batches. Python uses the configured proxies, except to delete a file.
    pub fn batches(client: Arc<Client>) -> Self {
        Self { client, direct: false }
    }

    /// The same with or without the configured proxies.
    #[must_use]
    pub fn with_proxies(self, proxies: bool) -> Self {
        Self { direct: !proxies, ..self }
    }

    fn object<'a>(
        &'a self,
        method: Method,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        let body = out.body.to_bytes();
        let request = ObjectRequest {
            method,
            url: out.url,
            headers: out.headers,
            auth: out.auth,
            body: vec![body],
            max_reply: MAX_REPLY,
            direct: self.direct,
        };
        Box::pin(self.client.object(request, target, cx))
    }
}

impl StoredClient for ManagedHttp {
    fn send<'a>(
        &'a self,
        verb: Verb,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        let method = match verb {
            Verb::Get => Method::Get,
            Verb::Post => Method::Post,
            Verb::Delete => Method::Delete,
        };
        self.object(method, out, target, cx)
    }
}

impl Http for ManagedHttp {
    fn send<'a>(
        &'a self,
        method: gw_batches::Method,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        let method = match method {
            gw_batches::Method::Get => Method::Get,
            gw_batches::Method::Post => Method::Post,
            gw_batches::Method::Delete => Method::Delete,
        };
        self.object(method, out, target, cx)
    }
}
