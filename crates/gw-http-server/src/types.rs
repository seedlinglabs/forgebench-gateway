//! What the server adds to the HTTP types in gw-types. INTERFACE_NOTES.md gives the reasons.
use bytes::Bytes;
use gw_types::{BoxFuture, Gone, HttpRequest, ResponseWriter};

/// Why a request body could not be read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BodyError {
    /// 413
    TooLarge,
    /// 400
    Malformed,
    /// 408
    Timeout,
    /// The client left, so nobody is there to answer.
    Gone,
}

impl BodyError {
    /// Status and message of the refusal. `None` if the client has gone.
    pub fn refusal(self) -> Option<(u16, &'static str)> {
        match self {
            Self::TooLarge => Some((413, "Request body too large")),
            Self::Malformed => Some((400, "Invalid HTTP request body")),
            Self::Timeout => Some((408, "Request body timed out")),
            Self::Gone => None,
        }
    }
}

/// One request and its response.
///
/// The body stays on the socket until the application asks for it, so a request without a valid
/// credential costs no memory. Response header values are Latin-1, as in ASGI. The server adds
/// `content-length`, `transfer-encoding`, `connection`, `date` and the request IDs, and drops the
/// caller's.
pub trait Exchange: ResponseWriter {
    /// The path to route on: percent-decoded like Python's `scope["path"]`, and with `/v1` added
    /// when the operator allows unversioned routes. `HttpRequest::path` stays as sent.
    fn route(&self) -> &str;
    /// The ID that the client gets in `x-request-id`.
    fn request_id(&self) -> &str;
    /// The declared length, or `None` for a chunked body.
    fn body_length(&self) -> Option<u64>;
    /// The whole body. A longer one is refused as soon as that is known.
    fn read_body(&mut self, limit: u64) -> BoxFuture<'_, Result<Bytes, BodyError>>;
    /// The next piece of the body, or `None` at its end. Safe to cancel.
    fn next_body(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, BodyError>>;
    /// Record the public alias once the caller's model check has passed. The LiteLLM correlation
    /// headers name it.
    fn granted_alias(&mut self, alias: &str);
    /// Start a response that the Python gateway made. Its headers stay as they are, except for
    /// the request ID. `length` is its `content-length`.
    fn relay(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        length: Option<u64>,
    ) -> BoxFuture<'_, Result<(), Gone>>;
}

/// The application behind the server.
pub trait Service: Send + Sync + 'static {
    /// Answer one request. `req.body` is empty: read it from `exchange`.
    ///
    /// The future runs to its end even if the client leaves. Watch [`ResponseWriter::gone`] to
    /// stop earlier. It is dropped only when a graceful stop has run out of all its time.
    fn call<'a>(&'a self, req: HttpRequest, exchange: &'a mut dyn Exchange) -> BoxFuture<'a, ()>;
}
