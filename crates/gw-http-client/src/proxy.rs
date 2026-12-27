//! Forward proxies from the environment, chosen exactly as Python's httpx chooses them.

use crate::url::{Url, split_authority};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gw_types::{ConfigError, Secret};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

/// One HTTP or HTTPS proxy.
pub(crate) struct Proxy {
    pub https: bool,
    pub host: String,
    pub port: u16,
    /// The whole `Proxy-Authorization` value.
    pub authorization: Option<Secret>,
    /// The credential in every form that a proxy could repeat in an error.
    pub secrets: Vec<Secret>,
}

impl Proxy {
    fn parse(value: &str) -> Result<Self, &'static str> {
        let (scheme, rest) = value.split_once("://").unwrap_or(("http", value));
        let https = match &*scheme.to_ascii_lowercase() {
            "http" => false,
            "https" => true,
            // Python needs a package for these that the gateway never installed.
            "socks5" | "socks5h" => return Err("SOCKS proxies are not supported"),
            _ => return Err("expected an http:// or https:// proxy"),
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let (user, authority) = match authority.rsplit_once('@') {
            Some((user, authority)) => (Some(user), authority),
            None => (None, authority),
        };
        let (host, port) = split_authority(authority).ok_or("invalid proxy host or port")?;
        let mut secrets = Vec::new();
        let authorization = user.filter(|u| !matches!(*u, "" | ":")).map(|user| {
            let (name, password) = user.split_once(':').unwrap_or((user, ""));
            let password = unquote(password);
            let encoded = STANDARD.encode(format!("{}:{password}", unquote(name)));
            let value = Secret::new(&format!("Basic {encoded}"));
            secrets = vec![Secret::new(&encoded), Secret::new(&password)];
            value
        });
        let port = port.unwrap_or(if https { 443 } else { 80 });
        Ok(Self { https, host, port, authorization, secrets })
    }
}

/// Percent-decoding. A `%` without two hex digits stays.
fn unquote(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let digit = |i: usize| tail.get(i).and_then(|b| char::from(*b).to_digit(16));
        if let (b'%', Some(high), Some(low)) = (first, digit(0), digit(1)) {
            out.push((high * 16 + low) as u8);
            rest = &tail[2..];
        } else {
            out.push(first);
            rest = tail;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

enum Host {
    Any,
    Exact(String),
    /// `*name`: the name and everything below it.
    Below(String),
    /// `*.name`: only what is below it.
    StrictlyBelow(String),
}

struct Rule {
    /// `None` matches both.
    scheme: Option<String>,
    host: Host,
    port: Option<u16>,
    proxy: Option<Arc<Proxy>>,
}

impl Rule {
    fn matches(&self, url: &Url) -> bool {
        let scheme = if url.https { "https" } else { "http" };
        let below = |name: &str| {
            url.host.strip_suffix(name).is_some_and(|h| h.len() > 1 && h.ends_with('.'))
        };
        self.scheme.as_deref().is_none_or(|s| s == scheme)
            && match &self.host {
                Host::Any => true,
                Host::Exact(name) => url.host == *name,
                Host::Below(name) => url.host == *name || below(name),
                Host::StrictlyBelow(name) => below(name),
            }
            // httpx compares with the port as written, and drops a default port when it parses.
            && self.port.is_none_or(|p| p == url.port && !url.default_port())
    }

    /// Ports first, then long hosts, then long schemes.
    fn priority(&self) -> (bool, Reverse<usize>, Reverse<usize>) {
        let host = match &self.host {
            Host::Any => 0,
            Host::Exact(name) => name.len(),
            Host::Below(name) => name.len() + 1,
            Host::StrictlyBelow(name) => name.len() + 2,
        };
        let scheme = self.scheme.as_ref().map_or(0, String::len);
        (self.port.is_none(), Reverse(host), Reverse(scheme))
    }
}

/// Which proxy, if any, each origin uses.
///
/// `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY`, in either case. The lowercase name
/// wins. A `NO_PROXY` name also covers its subdomains, and `*` turns proxies off. Address
/// ranges such as `10.0.0.0/8` are not understood, as in Python: they match one address.
#[derive(Default)]
pub struct Proxies(Vec<Rule>);

impl fmt::Debug for Proxies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxies").field("rules", &self.0.len()).finish_non_exhaustive()
    }
}

impl Proxies {
    /// Read the variables. An error names the setting and never its value.
    pub fn from_env(vars: impl IntoIterator<Item = (String, String)>) -> Result<Self, ConfigError> {
        let (mut any, mut lower, mut cgi) = (BTreeMap::new(), BTreeMap::new(), false);
        for (name, value) in vars {
            cgi |= name == "REQUEST_METHOD";
            let Some((start, end)) =
                name.len().checked_sub(6).and_then(|at| name.split_at_checked(at))
            else {
                continue;
            };
            if end.eq_ignore_ascii_case("_proxy") {
                let kind = start.to_ascii_lowercase();
                if end == "_proxy" {
                    lower.insert(kind.clone(), value.clone());
                }
                if !value.is_empty() {
                    any.insert(kind, value);
                }
            }
        }
        if cgi {
            any.remove("http"); // A web server can set HTTP_PROXY from a client's Proxy header.
        }
        any.extend(lower);

        // Later settings for the same key replace earlier ones, but keep their place.
        let mut mounts: Vec<(String, Option<Arc<Proxy>>)> = Vec::new();
        for kind in ["http", "https", "all"] {
            if let Some(value) = any.get(kind).filter(|v| !v.is_empty()) {
                let setting = format!("{}_PROXY", kind.to_ascii_uppercase());
                let proxy =
                    Proxy::parse(value).map_err(|why| ConfigError(format!("{setting}: {why}")))?;
                mounts.push((format!("{kind}://"), Some(Arc::new(proxy))));
            }
        }
        for host in any.get("no").map_or("", String::as_str).split(',').map(str::trim) {
            let key = match host {
                "" => continue,
                "*" => return Ok(Self::default()),
                _ if host.contains("://") => host.to_owned(),
                _ if host.split('/').next().is_some_and(|h| h.parse::<Ipv4Addr>().is_ok()) => {
                    format!("all://{host}")
                }
                _ if host.split('/').next().is_some_and(|h| h.parse::<Ipv6Addr>().is_ok()) => {
                    format!("all://[{host}]")
                }
                _ if host.eq_ignore_ascii_case("localhost") => format!("all://{host}"),
                _ => format!("all://*{host}"),
            };
            match mounts.iter_mut().find(|(k, _)| *k == key) {
                Some(mount) => mount.1 = None,
                None => mounts.push((key, None)),
            }
        }
        let mut rules = Vec::with_capacity(mounts.len());
        for (key, proxy) in mounts {
            rules.push(
                rule(&key, proxy).ok_or_else(|| ConfigError("NO_PROXY: invalid entry".into()))?,
            );
        }
        rules.sort_by_key(Rule::priority);
        Ok(Self(rules))
    }

    pub(crate) fn for_url(&self, url: &Url) -> Option<&Arc<Proxy>> {
        self.0.iter().find(|rule| rule.matches(url))?.proxy.as_ref()
    }

    /// `scheme://host:port` of the proxy this URL would use. For diagnostics and tests.
    pub fn describe(&self, url: &str) -> Option<String> {
        let proxy = self.for_url(&Url::parse(url).ok()?)?;
        let scheme = if proxy.https { "https" } else { "http" };
        Some(format!("{scheme}://{}:{}", proxy.host, proxy.port))
    }
}

fn rule(key: &str, proxy: Option<Arc<Proxy>>) -> Option<Rule> {
    let (scheme, rest) = key.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let (host, port) = if authority.starts_with('[') {
        // An IPv6 range, "[::1/64]", is refused here. In Python it breaks every request.
        split_authority(authority)?
    } else {
        let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
        if !host.is_ascii() || host.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return None;
        }
        let port = if port.is_empty() { None } else { Some(port.parse().ok()?) };
        (host.to_ascii_lowercase(), port)
    };
    let default = match &*scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    let host = match &*host {
        "" | "*" => Host::Any,
        name => {
            if let Some(name) = name.strip_prefix("*.") {
                Host::StrictlyBelow(name.into())
            } else if let Some(name) = name.strip_prefix('*') {
                Host::Below(name.into())
            } else {
                Host::Exact(name.into())
            }
        }
    };
    let scheme = (scheme != "all").then_some(scheme);
    Some(Rule { scheme, host, port: port.filter(|p| Some(*p) != default), proxy })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxies(vars: &[(&str, &str)]) -> Result<Proxies, ConfigError> {
        Proxies::from_env(vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())))
    }

    #[test]
    fn python_rules() {
        let p = proxies(&[
            ("HTTPS_PROXY", "http://upper:1"),
            ("https_proxy", "http://lower:2"),
            ("ALL_PROXY", "all:3"),
            ("NO_PROXY", "example.com, .strict.com,10.0.0.0/8,localhost,ported.com:8443"),
        ])
        .unwrap();
        let at = |url: &str| p.describe(url);
        assert_eq!(at("https://api.openai.com/").as_deref(), Some("http://lower:2"));
        assert_eq!(at("http://api.openai.com/").as_deref(), Some("http://all:3"));
        assert_eq!(at("https://example.com/"), None);
        assert_eq!(at("https://a.example.com/"), None);
        assert!(at("https://notexample.com/").is_some());
        assert_eq!(at("https://a.strict.com/"), None);
        assert!(at("https://strict.com/").is_some());
        assert_eq!(at("https://10.0.0.0/"), None);
        assert!(at("https://10.1.2.3/").is_some());
        assert_eq!(at("https://ported.com:8443/"), None);
        assert!(at("https://ported.com/").is_some());
        assert!(proxies(&[("ALL_PROXY", "p:1"), ("no_proxy", "a, *")]).unwrap().0.is_empty());
        assert!(proxies(&[("HTTP_PROXY", "p:1"), ("REQUEST_METHOD", "GET")]).unwrap().0.is_empty());
    }

    #[test]
    fn credentials_are_decoded_and_never_shown() {
        let p = proxies(&[("ALL_PROXY", "http://us%40er:p%3Ass@proxy:3128")]).unwrap();
        let proxy = p.for_url(&Url::parse("https://x/").unwrap()).unwrap();
        let want = format!("Basic {}", STANDARD.encode("us@er:p:ss"));
        assert_eq!(proxy.authorization.as_ref().unwrap().expose(), want);
        for bad in ["socks5://secret:1", "ftp://secret", "http://secret:x", "http://sec ret"] {
            let error = proxies(&[("HTTPS_PROXY", bad)]).unwrap_err().0;
            assert!(error.contains("HTTPS_PROXY") && !error.contains("sec"), "{error}");
        }
    }
}
