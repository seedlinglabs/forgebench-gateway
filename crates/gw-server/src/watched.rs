//! Follows one response for the operator's metrics.

use bytes::Bytes;
use gw_discovery::Watch;
use gw_http_server::{BodyError, Exchange};
use gw_types::{BoxFuture, Gone, ResponseWriter};

/// Passes everything on and counts it.
pub(crate) struct Watched<'a> {
    inner: &'a mut dyn Exchange,
    watch: Watch,
    /// Bytes still to come of a relayed response with a known length.
    left: Option<u64>,
}

impl<'a> Watched<'a> {
    pub fn new(inner: &'a mut dyn Exchange, watch: Watch) -> Self {
        Self { inner, watch, left: None }
    }
}

impl ResponseWriter for Watched<'_> {
    fn buffered(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        self.watch.status(status);
        let length = body.len();
        Box::pin(async move {
            let sent = self.inner.buffered(status, headers, body).await;
            if sent.is_ok() {
                self.watch.sent(length, true);
            }
            sent
        })
    }

    fn start(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        self.watch.status(status);
        self.inner.start(status, headers)
    }

    fn chunk<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), Gone>> {
        Box::pin(async move {
            let sent = self.inner.chunk(data).await;
            if sent.is_ok() {
                self.left = self.left.map(|left| left.saturating_sub(data.len() as u64));
                self.watch.sent(data.len(), self.left == Some(0));
            }
            sent
        })
    }

    fn end(&mut self) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(async move {
            let sent = self.inner.end().await;
            if sent.is_ok() {
                self.watch.sent(0, true);
            }
            sent
        })
    }

    fn gone(&mut self) -> BoxFuture<'_, ()> {
        self.inner.gone()
    }

    fn cut(&self) -> bool {
        self.inner.cut()
    }

    fn broke_off(&mut self, upstream: Option<&str>) {
        self.inner.broke_off(upstream);
    }
}

impl Exchange for Watched<'_> {
    fn route(&self) -> &str {
        self.inner.route()
    }
    fn request_id(&self) -> &str {
        self.inner.request_id()
    }
    fn body_length(&self) -> Option<u64> {
        self.inner.body_length()
    }
    fn read_body(&mut self, limit: u64) -> BoxFuture<'_, Result<Bytes, BodyError>> {
        self.inner.read_body(limit)
    }
    fn next_body(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, BodyError>> {
        self.inner.next_body()
    }
    fn granted_alias(&mut self, alias: &str) {
        self.inner.granted_alias(alias);
    }
    fn relay(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        length: Option<u64>,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        self.watch.status(status);
        self.left = length;
        self.inner.relay(status, headers, length)
    }
}
