//! Which provider request ID belongs to one admitted send.
//!
//! Only the direct provider's response can supply an ID. Raw headers, payloads
//! and charges are never kept. A possible second send makes a match ambiguous,
//! and an ambiguous match is dropped.

use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::types::{ErrorKind, Family, GatewayError, Operation, Proof, Secret};

struct Route {
    provider: &'static str,
    endpoint: &'static str,
}

fn route(family: Family, op: Operation) -> Option<Route> {
    let (provider, endpoint) = match (family.0, op) {
        ("openai", Operation::Chat) => ("openai", "https://api.openai.com/v1/chat/completions"),
        ("openai", Operation::Responses) => ("openai", "https://api.openai.com/v1/responses"),
        ("openai", Operation::Compact) => ("openai", "https://api.openai.com/v1/responses/compact"),
        ("openai", Operation::Embeddings) => ("openai", "https://api.openai.com/v1/embeddings"),
        ("openai", Operation::Speech) => ("openai", "https://api.openai.com/v1/audio/speech"),
        ("anthropic", Operation::Chat | Operation::Messages) => {
            ("anthropic", "https://api.anthropic.com/v1/messages")
        }
        _ => return None,
    };
    Some(Route { provider, endpoint })
}

/// `req_` and 32 hex digits for OpenAI, `req_01` and 22 base58 digits for Anthropic.
pub fn valid_request_id(provider: &str, value: &str) -> bool {
    let digits = |prefix: &str, count: usize, digit: fn(u8) -> bool| {
        value
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.len() == count && rest.bytes().all(digit))
    };
    match provider {
        "openai" => digits("req_", 32, |b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "anthropic" => digits("req_01", 22, |b| {
            b.is_ascii_alphanumeric() && !matches!(b, b'0' | b'O' | b'I' | b'l')
        }),
        _ => false,
    }
}

/// The one valid ID in a reply from the provider's own endpoint. An ID that
/// shares eight characters with a credential is dropped.
fn find_request_id<'a>(
    route: &Route,
    url: &str,
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    secrets: &[Secret],
) -> Option<String> {
    if url != route.endpoint {
        return None;
    }
    let name = if route.provider == "openai" {
        "x-request-id"
    } else {
        "request-id"
    };
    let mut values = headers
        .into_iter()
        .filter(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value);
    let value = values.next()?;
    let usable = values.next().is_none()
        && valid_request_id(route.provider, value)
        && !overlaps(value, secrets);
    usable.then(|| value.to_owned())
}

/// Provider and ID for the shared `gw_types::Evidence::observe`, which counts
/// sends and replies but leaves these checks to its caller.
pub fn request_id_of<'a>(
    family: Family,
    op: Operation,
    url: &str,
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    secrets: &[Secret],
) -> Option<(&'static str, String)> {
    let route = route(family, op)?;
    find_request_id(&route, url, headers, secrets).map(|id| (route.provider, id))
}

#[derive(Default)]
struct Inner {
    attempt: Option<String>,
    route: Option<Route>,
    sends: u32,
    observed: bool,
    request_id: Option<String>,
    checkpoint: bool,
    checkpointed: bool,
}

/// Correlation for one admitted send. Create one per deployment attempt.
#[derive(Default)]
pub struct Evidence(Mutex<Inner>);

impl Evidence {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tie this evidence to a budget attempt, before the send. A second attempt
    /// drops the ID for good.
    pub fn bind(&self, attempt: &str, family: Family, op: Operation) {
        let mut inner = self.lock();
        if inner.attempt.is_some() || inner.sends > 0 {
            inner.request_id = None;
            inner.route = None;
            return;
        }
        inner.attempt = Some(attempt.into());
        inner.route = route(family, op);
    }

    /// Call before the first byte of each possible transmission, never after.
    pub fn sent(&self) {
        let mut inner = self.lock();
        inner.sends = inner.sends.saturating_add(1);
        inner.request_id = None;
    }

    pub fn sends(&self) -> u32 {
        self.lock().sends
    }

    /// Read the ID from the response to the only send. `url` is the requested
    /// URL. `secrets` are all credentials of this attempt: an ID that shares
    /// eight characters with one is dropped.
    pub fn observe<'a>(
        &self,
        url: &str,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        secrets: &[Secret],
    ) {
        let mut inner = self.lock();
        let Some(route) = &inner.route else {
            return;
        };
        if inner.sends != 1 {
            return;
        }
        if inner.observed {
            inner.request_id = None;
            return;
        }
        let id = find_request_id(route, url, headers, secrets);
        inner.observed = true;
        inner.request_id = id;
    }

    /// Provider and ID, only if exactly one send had exactly one valid ID.
    pub fn request_id(&self) -> Option<(&'static str, String)> {
        self.lock().proven()
    }

    /// The same, for the store entry of `attempt` only.
    pub fn matching(&self, attempt: &str) -> Option<(&'static str, String)> {
        let inner = self.lock();
        if inner.attempt.as_deref() != Some(attempt) {
            return None;
        }
        inner.proven()
    }

    /// Ask for the ID to be saved before a stream starts, not only at settlement.
    pub fn want_checkpoint(&self) {
        self.lock().checkpoint = true;
    }

    /// Yields the ID to save, at most once. The caller saves it with a limit of
    /// 0.1 seconds, ignores a failure and reports success with `checkpoint_saved`.
    pub fn take_checkpoint(&self) -> Option<(&'static str, String)> {
        let mut inner = self.lock();
        if !std::mem::take(&mut inner.checkpoint) {
            return None;
        }
        inner.proven()
    }

    pub fn checkpoint_saved(&self) {
        self.lock().checkpointed = true;
    }

    pub fn checkpointed(&self) -> bool {
        self.lock().checkpointed
    }

    /// True for a local 400 before the first possible send. Such a call settles
    /// as `Proof::Unsent`. A timeout, a provider status or reported usage never does.
    pub fn local_refusal(&self, error: &GatewayError) -> bool {
        self.sends() == 0
            && matches!(error.kind, ErrorKind::Request | ErrorKind::Unsupported)
            && error.status == Some(400)
            && matches!(error.proof, Proof::Unknown | Proof::Unsent)
    }
}

impl Inner {
    fn proven(&self) -> Option<(&'static str, String)> {
        match (&self.route, &self.request_id) {
            (Some(route), Some(id)) if self.sends == 1 && self.attempt.is_some() => {
                Some((route.provider, id.clone()))
            }
            _ => None,
        }
    }
}

/// `value` is ASCII and longer than eight characters.
fn overlaps(value: &str, secrets: &[Secret]) -> bool {
    let value = value.to_ascii_lowercase();
    secrets.iter().any(|secret| {
        let secret = secret.expose().to_lowercase();
        !secret.is_empty()
            && (value.contains(&secret)
                || value
                    .as_bytes()
                    .windows(8)
                    .any(|part| secret.as_bytes().windows(8).any(|other| other == part)))
    })
}
