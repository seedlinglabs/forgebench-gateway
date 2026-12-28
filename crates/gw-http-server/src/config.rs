//! Limits and timeouts, with defaults for a public gateway.
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Receives one line of text for the operator. It never contains client data.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Settings of one server.
#[derive(Clone)]
pub struct Config {
    /// How long a connection may wait for its next request.
    pub keep_alive: Duration,
    /// From the first byte of a request head to its last.
    pub head_timeout: Duration,
    /// Between two pieces of a request body.
    pub body_timeout: Duration,
    /// Bytes for which a body may take one more second than `body_timeout` in all. A client that
    /// sends a byte now and then would otherwise hold its place, and its memory, for ever. Only
    /// time that is spent waiting for the client counts. 0 turns this off.
    pub body_rate: u32,
    /// How long a client may accept no byte of its response.
    pub write_timeout: Duration,
    /// Bytes in a request head. Beyond it: 431.
    pub max_head: usize,
    /// Lines in a request head. Beyond it: 431.
    pub max_headers: usize,
    /// Open connections. Further ones wait in the kernel's queue, unanswered but not refused.
    /// `None` derives it from the process's descriptor limit.
    pub max_connections: Option<usize>,
    /// Length of the kernel's queue of new connections.
    pub backlog: u32,
    /// After a stop signal, how long requests may go on.
    pub graceful_timeout: Duration,
    /// After that, how long cancelled requests may take to settle.
    pub settle_timeout: Duration,
    /// `FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES`: accept LiteLLM paths without `/v1`.
    pub unversioned_routes: bool,
    /// `FORGEBENCH_GATEWAY_LITELLM_CORRELATION`: add `x-litellm-call-id` and `x-litellm-model-group`.
    pub litellm_correlation: bool,
    /// Answer the health routes here. Off while Python owns them.
    pub health_routes: bool,
    /// Serve TLS. See [`crate::tls::load`].
    pub tls: Option<Arc<rustls::ServerConfig>>,
    /// Where messages for the operator go. Standard error by default.
    pub log: Log,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            keep_alive: Duration::from_secs(75),
            head_timeout: Duration::from_secs(30),
            body_timeout: Duration::from_secs(30),
            body_rate: 16 << 10,
            write_timeout: Duration::from_secs(300),
            max_head: 64 << 10,
            max_headers: 256,
            max_connections: None,
            backlog: 4096,
            graceful_timeout: Duration::from_secs(20),
            settle_timeout: Duration::from_secs(5),
            unversioned_routes: false,
            litellm_correlation: false,
            health_routes: true,
            tls: None,
            log: Arc::new(|line| eprintln!("{line}")),
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("keep_alive", &self.keep_alive)
            .field("max_head", &self.max_head)
            .field("max_connections", &self.max_connections)
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}
