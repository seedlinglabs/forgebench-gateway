//! The settings of the grant feed.
#![allow(clippy::unwrap_used, clippy::panic, missing_docs)]

use gw_policy_config::{Config, FeedListen, KeySource, load, load_with};
use std::os::unix::fs::PermissionsExt;

const TOKEN: &str = "synthetic-feed-token-0123456789abcdef";

fn run(settings: &[(&str, &str)], source: &str, embedded: bool) -> Result<Config, String> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!("gw-feed-{}-{next}", std::process::id()));
    let _ = std::fs::create_dir(&root);
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let policy = root.join("policy.json");
    std::fs::write(&policy, r#"{"version": 1, "key_source": "external"}"#).unwrap();
    let env = |name: &str| {
        let own = settings.iter().find(|(known, _)| {
            name.strip_prefix("FORGEBENCH_GATEWAY_GRANT_").is_some_and(|short| short == *known)
        });
        match name {
            "FORGEBENCH_GATEWAY_POLICY" if source == "external" => {
                Some(policy.to_string_lossy().into_owned())
            }
            "FORGEBENCH_GATEWAY_TOKEN" if source == "token" => Some("synthetic-client".to_owned()),
            "FORGEBENCH_GATEWAY_MODELS" => Some(r#"{"a": "openai/gpt-4o-mini"}"#.to_owned()),
            "OPENAI_API_KEY" => Some("synthetic-provider-key-0123456789abcdef".to_owned()),
            _ => own.map(|(_, value)| (*value).to_owned()),
        }
    };
    let config = if embedded { load_with(&env, true) } else { load(&env) };
    let _ = std::fs::remove_dir_all(&root);
    config.map_err(|error| error.0)
}

#[test]
fn off_by_default() {
    assert!(run(&[], "token", false).unwrap().auth.feed.is_none());
    // As before, and as in Python.
    assert!(run(&[], "external", false).unwrap_err().contains("must be configured together"));
    assert!(run(&[], "external", true).unwrap().auth.feed.is_none());
}

#[test]
fn on() {
    let config = run(&[("FEED", "unix:/run/fb/feed.sock")], "external", false).unwrap();
    assert_eq!(config.auth.source, KeySource::External);
    let feed = config.auth.feed.unwrap();
    assert_eq!(feed.listen, FeedListen::Unix("/run/fb/feed.sock".into()));
    assert!(feed.token.is_none() && feed.lease_seconds == 30);
    let address = [("FEED", "127.0.0.1:9100"), ("FEED_TOKEN", TOKEN), ("LEASE_S", "7")];
    let config = run(&address, "external", false).unwrap();
    assert_eq!(config.auth.feed.unwrap().lease_seconds, 7);
    // So no grant can make a client key of it. It never shows either.
    assert!(config.auth.reserved.contains(&{
        use sha2::Digest;
        <[u8; 32]>::from(sha2::Sha256::digest(TOKEN))
    }));
}

#[test]
fn refused() {
    let (unix, local) = (("FEED", "unix:/a"), ("FEED", "127.0.0.1:9100"));
    #[allow(clippy::type_complexity)]
    let cases: [(&[(&str, &str)], &str, bool, &str); 15] = [
        (&[("FEED_TOKEN", TOKEN)], "token", false, "GRANT_FEED_TOKEN needs"),
        (&[("LEASE_S", "7")], "token", false, "GRANT_LEASE_S needs"),
        (&[unix], "token", false, "requires FORGEBENCH_GATEWAY_POLICY"),
        (&[unix], "external", true, "supplies the client keys itself"),
        (&[local], "external", false, "GRANT_FEED needs"),
        (&[local, ("FEED_TOKEN", "short")], "external", false, "at least 32"),
        (
            &[local, ("FEED_TOKEN", "synthetic feed token 0123456789abcdef")],
            "external",
            false,
            "visible",
        ),
        (
            &[local, ("FEED_TOKEN", "synthetic-provider-key-0123456789abcdef")],
            "external",
            false,
            "dedicated",
        ),
        (
            &[("FEED", "0.0.0.0:9100"), ("FEED_TOKEN", TOKEN)],
            "external",
            false,
            "TLS outside loopback",
        ),
        (&[local, ("FEED_TOKEN", TOKEN), ("FEED_TLS_CERT", "/c")], "external", false, "Set both"),
        (
            &[unix, ("FEED_TLS_CERT", "/c"), ("FEED_TLS_KEY", "/k")],
            "external",
            false,
            "without TLS",
        ),
        (&[("FEED", "feed.sock")], "external", false, "IP:PORT"),
        (&[("FEED", "")], "external", false, "IP:PORT"),
        (&[unix, ("LEASE_S", "0")], "external", false, "between 1 and 3600"),
        (&[unix, ("LEASE_S", "+7")], "external", false, "between 1 and 3600"),
    ];
    for (settings, source, embedded, text) in cases {
        let error = run(settings, source, embedded).unwrap_err();
        assert!(error.contains(text), "{settings:?}: {error}");
        assert!(!error.contains("synthetic"), "{error}");
    }
}
