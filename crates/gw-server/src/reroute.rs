//! Send provider requests to one other address. For tests and for lab builds only: nothing in a
//! normal build makes one from a setting.

use gw_types::{
    AttemptCx, BoxFuture, GatewayError, Outbound, ProviderClient, ProviderReply, Target,
};
use std::sync::Arc;

/// Replaces scheme and host of every URL. The path stays, so one fake provider can serve all.
pub struct Reroute {
    inner: Arc<dyn ProviderClient>,
    base: String,
}

impl Reroute {
    /// `base` is a scheme and an authority, such as `http://127.0.0.1:9000`.
    pub fn new(inner: Arc<dyn ProviderClient>, base: &str) -> Self {
        Self { inner, base: base.trim_end_matches('/').to_owned() }
    }
}

impl ProviderClient for Reroute {
    fn send<'a>(
        &'a self,
        mut out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        let rest = out.url.split_once("://").map_or("", |(_, rest)| rest);
        let path = rest.find('/').and_then(|at| rest.get(at..)).unwrap_or("/");
        out.url = format!("{}{path}", self.base);
        self.inner.send(out, target, cx)
    }
}
