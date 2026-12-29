//! Section 11: what the HTTP server gives to the application, and the migration bridge.

use crate::{BoxFuture, JsonText, Operation};
use bytes::Bytes;
use std::fmt;
use std::net::SocketAddr;

/// One complete client request.
#[derive(Clone)]
pub struct HttpRequest {
    /// Uppercase method.
    pub method: String,
    /// Path without the query, as sent.
    pub path: String,
    /// Text after `?`, as sent.
    pub query: Option<String>,
    /// In order, as sent. Values need not be UTF-8.
    pub headers: Vec<(String, Bytes)>,
    /// Decoded from its transfer encoding.
    pub body: Bytes,
    /// The other end of the connection.
    pub peer: SocketAddr,
}

impl HttpRequest {
    /// Every value of one header, whatever the case of its name.
    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Bytes> + 'a {
        self.headers.iter().filter(move |(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v)
    }
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A header value can be a credential, and so can a query.
        let names: Vec<_> = self.headers.iter().map(|(name, _)| name).collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("headers", &names)
            .field("body_len", &self.body.len())
            .field("peer", &self.peer)
            .finish_non_exhaustive()
    }
}

/// The client left. Not an error to report.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Gone;

/// Sends one response. Call either `buffered`, or `start`, `chunk` and `end`.
pub trait ResponseWriter: Send {
    /// A whole response with its length.
    fn buffered(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<(), Gone>>;
    /// The head of a streamed response.
    fn start(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<(), Gone>>;
    /// Written to the socket before it returns. No batching.
    fn chunk<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), Gone>>;
    /// The proper end of a stream. Without it the connection is cut.
    fn end(&mut self) -> BoxFuture<'_, Result<(), Gone>>;
    /// Resolves when the client disconnects, or when the server gives up waiting because it stops.
    fn gone(&mut self) -> BoxFuture<'_, ()>;
    /// Whether the server itself ends this connection. Then nobody can tell whether the client
    /// left, so it doesn't count as leaving. A writer that wraps another one has to ask it.
    fn cut(&self) -> bool {
        false
    }
    /// The answer failed after its start, for the operator's log. The client learns that from the
    /// stream. `upstream` is the provider's request ID. A writer that wraps another one has to pass
    /// this on.
    fn broke_off(&mut self, _upstream: Option<&str>) {}
}

/// The application behind the server.
pub trait Handler: Send + Sync {
    /// Answer one request.
    fn handle<'a>(&'a self, req: HttpRequest, out: &'a mut dyn ResponseWriter)
    -> BoxFuture<'a, ()>;
}

/// Which half serves a request during the migration.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Owner {
    /// This process.
    Native,
    /// The Python process.
    Python {
        /// Metric label.
        reason: &'static str,
    },
}

/// The bridge to Python. No bridge keeps everything native. Removed in the last wave.
pub trait Fallback: Send + Sync {
    /// Decide after authentication and before anything is held.
    fn owner(&self, op: Operation, alias: &str, stream: bool, req: &JsonText) -> Owner;
    /// Forward the untouched request over the private Unix socket.
    fn forward<'a>(
        &'a self,
        req: HttpRequest,
        out: &'a mut dyn ResponseWriter,
    ) -> BoxFuture<'a, ()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_credentials_and_lookup_ignores_case() {
        let request = HttpRequest {
            method: "POST".into(),
            path: "/v1/chat/completions".into(),
            query: Some("key=hidden".into()),
            headers: vec![("Authorization".into(), Bytes::from_static(b"Bearer hidden"))],
            body: Bytes::from_static(b"hidden"),
            peer: SocketAddr::from(([127, 0, 0, 1], 1)),
        };
        assert!(!format!("{request:?}").contains("hidden"));
        assert_eq!(request.header_values("authorization").count(), 1);
    }
}
