//! The Valkey address, read the way Python's urllib and redis-py read it.

use crate::text;
use gw_types::Secret;
use gw_types::text::is_space;
use std::net::Ipv6Addr;
use std::path::PathBuf;

/// How to reach the shared Valkey primary.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ValkeyConfig {
    /// Where it listens.
    pub address: ValkeyAddress,
    /// User name, if the address has one.
    pub username: Option<Secret>,
    /// Password, if the address has one.
    pub password: Option<Secret>,
    /// Database number. A larger one than `u64` holds becomes `u64::MAX`, which no server has.
    pub database: u64,
}

/// Where Valkey listens.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ValkeyAddress {
    /// `redis://` or, with TLS, `rediss://`.
    Tcp {
        /// Name or address, without brackets.
        host: String,
        /// 6379 unless given.
        port: u16,
        /// True for `rediss://`.
        tls: bool,
    },
    /// `unix://`
    Unix {
        /// Socket file.
        path: PathBuf,
    },
}

/// `None` means that Python refuses the address too.
pub(crate) fn parse(url: &str) -> Option<ValkeyConfig> {
    if url.chars().any(|c| is_space(c) || c < ' ') {
        return None;
    }
    let (scheme, rest) = url.split_once(':')?;
    let known = scheme.starts_with(|c: char| c.is_ascii_alphabetic());
    let scheme = scheme.to_ascii_lowercase();
    let (netloc, rest) = match rest.strip_prefix("//") {
        Some(rest) => rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len())),
        None => ("", rest),
    };
    check_netloc(netloc)?;
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    if !known || !query.is_empty() || !fragment.is_empty() {
        return None;
    }
    if scheme == "unix" {
        if !netloc.is_empty() || !path.starts_with('/') {
            return None;
        }
        let address = ValkeyAddress::Unix { path: unquote(path).into() };
        return Some(ValkeyConfig { address, username: None, password: None, database: 0 });
    }
    let tls = match scheme.as_str() {
        "redis" => false,
        "rediss" => true,
        _ => return None,
    };

    let (user, host) = netloc.rsplit_once('@').unwrap_or(("", netloc));
    let (host, port) = match host.split_once('[') {
        Some((_, bracketed)) => {
            let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            (host, after.split_once(':').map_or("", |(_, port)| port))
        }
        None => host.split_once(':').unwrap_or((host, "")),
    };
    if host.is_empty() {
        return None;
    }
    let port = if port.is_empty() {
        6379
    } else if port.bytes().all(|b| b.is_ascii_digit()) {
        let digits = port.trim_start_matches('0');
        digits.parse::<u16>().ok()?
    } else {
        return None;
    };
    let database = path.strip_prefix('/').unwrap_or(path);
    if !database.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // redis-py ignores a number that Python can't convert. No server has this many databases.
    let database = if database.is_empty() || database.len() > 4300 {
        0
    } else {
        database.parse().unwrap_or(u64::MAX)
    };
    // Only the part before a zone is folded to lower case.
    let host = match host.split_once('%') {
        Some((name, zone)) => format!("{}%{zone}", name.to_lowercase()),
        None => host.to_lowercase(),
    };
    let (username, password) = user.split_once(':').unwrap_or((user, ""));
    let secret = |text: &str| (!text.is_empty()).then(|| Secret::new(&unquote(text)));
    Some(ValkeyConfig {
        address: ValkeyAddress::Tcp { host: unquote(&host), port, tls },
        username: secret(username),
        password: secret(password),
        database,
    })
}

/// The checks in `urlsplit` that raise `ValueError`.
fn check_netloc(netloc: &str) -> Option<()> {
    if netloc.contains('[') != netloc.contains(']') || netloc.chars().any(text::hides_delimiter) {
        return None;
    }
    if !netloc.contains('[') {
        return Some(());
    }
    let host = netloc.rsplit_once('@').map_or(netloc, |(_, host)| host);
    let host = match host.split_once('[') {
        Some((before, bracketed)) => {
            let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !before.is_empty() || !(after.is_empty() || after.starts_with(':')) {
                return None;
            }
            host
        }
        None => host.split_once(':').map_or(host, |(host, _)| host),
    };
    if let Some(future) = host.strip_prefix('v') {
        let (version, address) = future.split_once('.')?;
        let valid = !version.is_empty() && version.bytes().all(|b| b.is_ascii_hexdigit());
        return (valid && !address.is_empty()).then_some(());
    }
    let (address, zone) = host.split_once('%').unwrap_or((host, "zone"));
    (!zone.is_empty() && !zone.contains('%')).then_some(())?;
    address.parse::<Ipv6Addr>().ok().map(|_| ())
}

/// `urllib.parse.unquote`: invalid escapes stay, invalid UTF-8 is replaced.
fn unquote(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, after)) = rest.split_first() {
        let hex = |b: &u8| char::from(*b).to_digit(16).and_then(|d| u8::try_from(d).ok());
        if first == b'%'
            && let [high, low, tail @ ..] = after
            && let (Some(high), Some(low)) = (hex(high), hex(low))
        {
            out.push(high * 16 + low);
            rest = tail;
        } else {
            out.push(first);
            rest = after;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
