//! The private listener on which a control plane sends client grants. Only this build has it, and
//! it is off unless `FORGEBENCH_GATEWAY_GRANT_FEED` names a place.

use crate::{Env, refuse, text};
use gw_types::{ConfigError, Secret};
use std::net::SocketAddr;
use std::path::PathBuf;

/// Where client grants come from if the policy says `"key_source": "external"`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FeedConfig {
    /// `FORGEBENCH_GATEWAY_GRANT_FEED`
    pub listen: FeedListen,
    /// `FORGEBENCH_GATEWAY_GRANT_FEED_TOKEN`. Always there for an address.
    pub token: Option<Secret>,
    /// `FORGEBENCH_GATEWAY_GRANT_LEASE_S`: how long grants stay valid after the control plane has
    /// read them.
    pub lease_seconds: u64,
}

/// Where the feed listens.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum FeedListen {
    /// `unix:/absolute/path`
    Unix(PathBuf),
    /// `IP:PORT`, on loopback or with `FORGEBENCH_GATEWAY_GRANT_FEED_TLS_CERT` and `_TLS_KEY`.
    Tcp(SocketAddr, Option<(PathBuf, PathBuf)>),
}

const PLACE: &str = "FORGEBENCH_GATEWAY_GRANT_FEED";
const TOKEN: &str = "FORGEBENCH_GATEWAY_GRANT_FEED_TOKEN";
const CERT: &str = "FORGEBENCH_GATEWAY_GRANT_FEED_TLS_CERT";
const KEY: &str = "FORGEBENCH_GATEWAY_GRANT_FEED_TLS_KEY";
const LEASE: &str = "FORGEBENCH_GATEWAY_GRANT_LEASE_S";

pub(crate) fn load(env: Env<'_>) -> Result<Option<FeedConfig>, ConfigError> {
    let Some(place) = env(PLACE) else {
        return match [TOKEN, CERT, KEY, LEASE].into_iter().find(|name| env(name).is_some()) {
            Some(name) => refuse(format!("{name} needs {PLACE}")),
            None => Ok(None),
        };
    };
    let token = env(TOKEN);
    if token.as_ref().is_some_and(|t| t.len() < 32 || !text::is_visible_ascii(t)) {
        return refuse(format!("{TOKEN} must have at least 32 visible ASCII characters"));
    }
    let tls = match (env(CERT), env(KEY)) {
        (None, None) => None,
        (Some(cert), Some(key)) => Some((PathBuf::from(cert), PathBuf::from(key))),
        _ => return refuse(format!("Set both {CERT} and {KEY}")),
    };
    let listen = if let Some(path) = place.strip_prefix("unix:") {
        if !path.starts_with('/') || tls.is_some() {
            return refuse(format!("{PLACE} must be unix:/absolute/path, without TLS, or IP:PORT"));
        }
        FeedListen::Unix(path.into())
    } else {
        let Ok(address) = place.parse::<SocketAddr>() else {
            return refuse(format!("{PLACE} must be unix:/absolute/path or IP:PORT"));
        };
        if tls.is_none() && !address.ip().is_loopback() {
            return refuse(format!("{PLACE} needs TLS outside loopback"));
        }
        if token.is_none() {
            return refuse(format!("{PLACE} needs {TOKEN} on an address"));
        }
        FeedListen::Tcp(address, tls)
    };
    let digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    let lease_seconds = match env(LEASE) {
        None => 30,
        Some(text) => match text.parse() {
            Ok(seconds @ 1..=3600) if digits(&text) => seconds,
            _ => return refuse(format!("{LEASE} must be between 1 and 3600")),
        },
    };
    Ok(Some(FeedConfig { listen, token: token.as_deref().map(Secret::new), lease_seconds }))
}
