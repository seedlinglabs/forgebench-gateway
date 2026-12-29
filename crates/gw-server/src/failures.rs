//! One line in the log for every call that failed, so that a client's error can be found again and
//! a provider can be asked about it.

use bytes::Bytes;
use gw_http_server::{BodyError, Exchange};
use gw_types::{BoxFuture, Gone, ResponseWriter};

/// The provider's request ID, as an error shows it.
const UPSTREAM: &str = "x-upstream-request-id";

/// Passes everything on and notes how the answer went.
pub(crate) struct Noted<'a> {
    inner: &'a mut dyn Exchange,
    /// The model's public name. Known once the caller may use it.
    alias: Option<String>,
    status: u16,
    upstream: Option<String>,
    broken: bool,
}

impl<'a> Noted<'a> {
    pub fn new(inner: &'a mut dyn Exchange) -> Self {
        Self { inner, alias: None, status: 0, upstream: None, broken: false }
    }

    fn head(&mut self, status: u16, headers: &[(String, String)]) {
        self.status = status;
        let id = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(UPSTREAM));
        self.upstream = id.map(|(_, id)| id.clone());
    }

    /// The line for a failed call. `call` is our own name for the route: what a client wrote never
    /// gets into the log.
    pub fn line(&self, call: &str) -> Option<String> {
        if self.status < 400 && !self.broken {
            return None;
        }
        let alias = self.alias.as_deref().map(|alias| format!(" for {alias}")).unwrap_or_default();
        let end = if self.broken { ", broken off" } else { "" };
        let upstream = self.upstream.as_deref().unwrap_or("none");
        Some(format!(
            "Failed: {call}{alias}, status {}{end}, request ID {}, provider's request ID {upstream}",
            self.status,
            self.inner.request_id(),
        ))
    }
}

impl ResponseWriter for Noted<'_> {
    fn buffered(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        self.head(status, &headers);
        self.inner.buffered(status, headers, body)
    }

    fn start(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        self.head(status, &headers);
        self.inner.start(status, headers)
    }

    fn chunk<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), Gone>> {
        self.inner.chunk(data)
    }

    fn end(&mut self) -> BoxFuture<'_, Result<(), Gone>> {
        self.inner.end()
    }

    fn gone(&mut self) -> BoxFuture<'_, ()> {
        self.inner.gone()
    }

    fn cut(&self) -> bool {
        self.inner.cut()
    }

    fn broke_off(&mut self, upstream: Option<&str>) {
        self.broken = true;
        self.upstream = upstream.map(str::to_owned);
    }
}

impl Exchange for Noted<'_> {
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
        self.alias = Some(alias.to_owned());
        self.inner.granted_alias(alias);
    }
    fn relay(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        length: Option<u64>,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        self.head(status, &headers);
        self.inner.relay(status, headers, length)
    }
}
