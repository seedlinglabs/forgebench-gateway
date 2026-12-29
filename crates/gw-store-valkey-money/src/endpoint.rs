//! Where the primary is and how to sign in. Accepts the URLs that `valkey_policy.primary` accepts.
use std::fmt;

use gw_types::Secret;

pub const URL_FIELD: &str = "FORGEBENCH_GATEWAY_VALKEY_URL";
const BUDGET_FIELD: &str = "FORGEBENCH_GATEWAY_BUDGET_URL";

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Address {
    Tcp { host: String, port: u16, tls: bool },
    Unix(String),
}

#[derive(Clone, Debug)]
pub struct Endpoint {
    pub address: Address,
    pub username: Option<String>,
    pub password: Option<Secret>,
    pub database: u64,
}

/// Names the setting, never its value.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EndpointError(pub String);
impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for EndpointError {}

impl Endpoint {
    /// Read the setting as `valkey_policy.primary` does. `budget_only` allows the older name.
    pub fn from_env(
        get: &dyn Fn(&str) -> Option<String>,
        budget_only: bool,
    ) -> Result<Self, EndpointError> {
        let (mut field, mut url) = (URL_FIELD, get(URL_FIELD));
        if let Some(older) = get(BUDGET_FIELD) {
            if !budget_only || url.is_some() {
                return Err(EndpointError(format!("Set only {URL_FIELD} for shared stores")));
            }
            (field, url) = (BUDGET_FIELD, Some(older));
        }
        Self::parse(&url.unwrap_or_default())
            .ok_or_else(|| EndpointError(format!("Invalid {field}")))
    }

    /// `redis://`, `rediss://` with optional credentials, port and database, or `unix:///path`.
    pub fn parse(url: &str) -> Option<Self> {
        if url.chars().any(|c| gw_types::text::is_space(c) || c < ' ') {
            return None;
        }
        let (scheme, rest) = url.split_once(':')?;
        let scheme = scheme.to_ascii_lowercase();
        // An empty query or fragment is harmless, so only its content is refused.
        let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        if !fragment.is_empty() || !query.is_empty() {
            return None;
        }
        let (netloc, path) = match rest.strip_prefix("//") {
            Some(rest) => rest.split_at(rest.find('/').unwrap_or(rest.len())),
            None => ("", rest),
        };
        if scheme == "unix" {
            return (netloc.is_empty() && path.starts_with('/')).then(|| Self {
                address: Address::Unix(unquote(path)),
                username: None,
                password: None,
                database: 0,
            });
        }
        if scheme != "redis" && scheme != "rediss" {
            return None;
        }
        let (user, host) =
            netloc.rsplit_once('@').map_or((None, netloc), |(user, host)| (Some(user), host));
        if !host.starts_with('[') && netloc.contains(['[', ']']) {
            return None;
        }
        let (host, port) = match host.strip_prefix('[') {
            Some(rest) => {
                let (host, port) = rest.split_once(']')?;
                let address = host.split_once('%').map_or(host, |(address, _)| address);
                address.parse::<std::net::Ipv6Addr>().ok()?;
                if !port.is_empty() && !port.starts_with(':') {
                    return None;
                }
                (host, port.strip_prefix(':').unwrap_or(""))
            }
            None => host.split_once(':').unwrap_or((host, "")),
        };
        if host.is_empty() || !host.is_ascii() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = if port.is_empty() {
            6379
        } else {
            port.parse::<u16>().ok().filter(|port| *port != 0)?
        };
        let digits = path.strip_prefix('/').unwrap_or(path);
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let database = if digits.is_empty() { 0 } else { digits.parse().ok()? };
        let (username, password) = user.map_or((None, None), |user| match user.split_once(':') {
            Some((name, password)) => (Some(name), Some(password)),
            None => (Some(user), None),
        });
        // As urlparse: only the part before the first "%" becomes lowercase.
        let host = match host.split_once('%') {
            Some((name, zone)) => format!("{}%{zone}", name.to_ascii_lowercase()),
            None => host.to_ascii_lowercase(),
        };
        let given = |text: Option<&str>| text.filter(|text| !text.is_empty()).map(unquote);
        Some(Self {
            address: Address::Tcp { host: unquote(&host), port, tls: scheme == "rediss" },
            username: given(username),
            password: given(password).map(|text| Secret::new(&text)),
            database,
        })
    }
}

/// Python's `urllib.parse.unquote`: bad escapes stay, bad UTF-8 is replaced.
fn unquote(text: &str) -> String {
    let b = text.as_bytes();
    let hex = |at: usize| b.get(at).and_then(|c| (*c as char).to_digit(16));
    let (mut out, mut at) = (Vec::with_capacity(b.len()), 0);
    while at < b.len() {
        match (b[at], hex(at + 1), hex(at + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                at += 3;
            }
            (byte, ..) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The names `valkey_policy.validate_namespace` accepts.
pub fn validate_namespace(value: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let b = value.as_bytes();
    (1..=128).contains(&b.len())
        && word(b[0])
        && b.iter().all(|b| word(*b) || matches!(b, b':' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_and_debug_hide_the_url() {
        let env = |field: &str| (field == URL_FIELD).then(|| "redis://u:hunter2@h/x".to_string());
        assert_eq!(
            Endpoint::from_env(&env, true).unwrap_err().0,
            "Invalid FORGEBENCH_GATEWAY_VALKEY_URL"
        );
        let shown = format!("{:?}", Endpoint::parse("rediss://u:hunter2@h:1/3").unwrap());
        assert!(!shown.contains("hunter2"), "{shown}");
        let both = |_: &str| Some("redis://h".to_string());
        assert!(Endpoint::from_env(&both, true).is_err());
        let older = |field: &str| (field == BUDGET_FIELD).then(|| "redis://h".to_string());
        assert!(
            Endpoint::from_env(&older, true).is_ok() && Endpoint::from_env(&older, false).is_err()
        );
    }
}
