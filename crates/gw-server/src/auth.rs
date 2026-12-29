//! Who is asking. Decided from the headers alone, before the body is read.

use gw_policy_config::AccessPolicy;
use gw_types::{Caller, Clock, ErrorKind, GatewayError, HttpRequest, KeyStore, Secret};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::Arc;

const INVALID: &str = "Invalid gateway token";

/// How callers prove who they are.
pub(crate) enum Keys {
    Shared(Secret),
    Registry {
        store: Arc<dyn KeyStore>,
        /// Digests of provider, storage and metrics credentials.
        reserved: HashSet<[u8; 32]>,
    },
}

/// Header names that carry the credential.
#[derive(Clone, Copy)]
pub(crate) enum Accept {
    /// `authorization` or `x-api-key`
    Usual,
    /// Also `x-goog-api-key`. Any other mix was refused before.
    Google,
}

fn latin1(value: &[u8]) -> String {
    value.iter().map(|byte| char::from(*byte)).collect()
}

fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_at_checked(7)?;
    scheme.eq_ignore_ascii_case("bearer ").then_some(token)
}

fn is_api_key(name: &str, accept: Accept) -> bool {
    name.eq_ignore_ascii_case("x-api-key")
        || matches!(accept, Accept::Google) && name.eq_ignore_ascii_case("x-goog-api-key")
}

/// The first of each header, as for the shared token.
fn any_credential(req: &HttpRequest, accept: Accept) -> String {
    let first = |test: &dyn Fn(&str) -> bool| {
        req.headers.iter().find(|(name, _)| test(name)).map(|(_, value)| latin1(value))
    };
    let header = first(&|name| name.eq_ignore_ascii_case("authorization"));
    if let Some(token) = header.as_deref().and_then(bearer) {
        return token.to_owned();
    }
    first(&|name| is_api_key(name, accept)).unwrap_or_default()
}

/// The credential if exactly one header carries one.
fn only_credential(req: &HttpRequest, accept: Accept) -> String {
    let mut found = req
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization") || is_api_key(name, accept));
    let (Some((name, value)), None) = (found.next(), found.next()) else { return String::new() };
    let value = latin1(value);
    if is_api_key(name, accept) {
        return value;
    }
    bearer(&value).map(str::to_owned).unwrap_or_default()
}

fn refused() -> GatewayError {
    GatewayError::auth(INVALID)
}

impl Keys {
    /// The caller, if its credential is valid now. A committed revocation counts at once: the
    /// store is asked for every request.
    pub async fn caller(
        &self,
        req: &HttpRequest,
        accept: Accept,
        clock: &dyn Clock,
    ) -> Result<Caller, GatewayError> {
        let (store, reserved) = match self {
            Self::Shared(token) => {
                if !token.matches(&any_credential(req, accept)) {
                    return Err(refused());
                }
                return Ok(Caller {
                    client: None,
                    team: None,
                    models: Arc::default(),
                    operations: None,
                    expires_at: None,
                    digest: [0; 32],
                });
            }
            Self::Registry { store, reserved } => (store, reserved),
        };
        let supplied = only_credential(req, accept);
        if supplied.is_empty() || !supplied.bytes().all(|b| matches!(b, b'!'..=b'~')) {
            return Err(refused());
        }
        let digest: [u8; 32] = Sha256::digest(supplied.as_bytes()).into();
        if reserved.contains(&digest) {
            return Err(refused());
        }
        let found = store.lookup(&digest).await.map_err(|_| {
            GatewayError::local(ErrorKind::Auth, 503, "Gateway authentication unavailable")
        })?;
        let live = |caller: &Caller| caller.expires_at.is_none_or(|at| clock.wall() < at as f64);
        found.filter(live).ok_or_else(refused)
    }

    /// Whether the key has to be looked up again after a slow upload.
    pub fn recheck(&self) -> bool {
        matches!(self, Self::Registry { store, .. } if store.recheck_after_upload())
    }
}

/// The caller may use `path`, a route as grants name it.
pub(crate) fn granted(
    access: &AccessPolicy,
    caller: &Caller,
    path: &str,
) -> Result<(), GatewayError> {
    match access.operation_refusal(caller, path) {
        Some(reason) => Err(GatewayError::permission(reason)),
        None => Ok(()),
    }
}
