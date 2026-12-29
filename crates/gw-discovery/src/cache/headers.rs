//! Which HTTP headers allow reuse.

use bytes::Bytes;
use gw_types::text::strip;

/// Headers of ordinary HTTP and of the SDKs. Any other header may change the answer.
const KNOWN: [&str; 18] = [
    "accept",
    "accept-encoding",
    "cache-control",
    "connection",
    "content-length",
    "content-type",
    "host",
    "user-agent",
    "x-stainless-arch",
    "x-stainless-async",
    "x-stainless-lang",
    "x-stainless-os",
    "x-stainless-package-version",
    "x-stainless-raw-response",
    "x-stainless-read-timeout",
    "x-stainless-retry-count",
    "x-stainless-runtime",
    "x-stainless-runtime-version",
];

const BLOCKING: [&str; 12] = [
    "cache-control",
    "cdn-cache-control",
    "surrogate-control",
    "pragma",
    "expires",
    "cookie",
    "set-cookie",
    "set-cookie2",
    "vary",
    "clear-site-data",
    "content-range",
    "trailer",
];

/// What the client allows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    /// Read and write.
    Use,
    /// Write only, for `no-cache` or `max-age=0`.
    Refresh,
}

/// A client's headers without its credential.
pub(super) struct Sent<'a>(&'a [(String, Bytes)]);

impl<'a> Sent<'a> {
    pub fn new(headers: &'a [(String, Bytes)]) -> Self {
        Self(headers)
    }

    fn names(&self) -> impl Iterator<Item = String> {
        let names = self.0.iter().map(|(name, _)| name.to_ascii_lowercase());
        names.filter(|name| !matches!(name.as_str(), "authorization" | "x-api-key"))
    }

    pub fn has(&self, name: &str) -> bool {
        self.names().any(|sent| sent == name)
    }

    fn values(&self, name: &str) -> impl Iterator<Item = &'a Bytes> {
        self.0.iter().filter(move |(sent, _)| sent.eq_ignore_ascii_case(name)).map(|(_, v)| v)
    }

    /// From `cache-control` alone. An unknown directive may forbid storage, so it means `None`.
    pub fn cache_mode(&self) -> Option<Mode> {
        let mut mode = Mode::Use;
        for value in self.values("cache-control") {
            // HTTP header values are Latin-1.
            let line: String = value.iter().map(|&c| char::from(c).to_ascii_lowercase()).collect();
            for directive in line.split(',') {
                match strip(directive) {
                    "no-cache" | "max-age=0" => mode = Mode::Refresh,
                    _ => return None,
                }
            }
        }
        Some(mode)
    }

    /// Like `cache_mode`, and `None` if any header is unknown.
    pub fn request_mode(&self) -> Option<Mode> {
        if self.names().any(|name| !KNOWN.contains(&name.as_str())) {
            return None;
        }
        // The SDK sets this for its own handling of the reply.
        let mut raw = self.values("x-stainless-raw-response");
        match (raw.next(), raw.next()) {
            (None, _) => {}
            (Some(value), None) if &**value == b"true" => {}
            _ => return None,
        }
        self.cache_mode()
    }
}

/// Whether the provider's headers leave reuse to us.
pub(super) fn reusable(headers: &[(String, String)]) -> bool {
    headers.iter().all(|(name, _)| {
        let name = strip(name).to_lowercase();
        !BLOCKING.contains(&name.as_str())
    })
}

/// The shorter list that applies to embeddings without coalescing.
pub(super) fn reusable_embedding(headers: &[(String, String)]) -> bool {
    headers.iter().all(|(name, _)| {
        let name = name.to_lowercase();
        !["cache-control", "pragma", "expires", "set-cookie", "vary"].contains(&name.as_str())
    })
}
