//! The feed over its real listener: what it does, what attackers try, and what goes wrong at work.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

mod common;
use common::*;
use gw_grant_feed::{Feed, Limits, Listen, Options};
use gw_types::{Secret, SystemClock};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::thread::sleep;
use std::time::{Duration, Instant};

fn code(answer: &(u16, Value)) -> (u16, &str) {
    (answer.0, answer.1["error"].as_str().unwrap_or(""))
}

#[test]
fn a_snapshot_then_changes() {
    let lab = Lab::new();
    assert!(!lab.ready.load(SeqCst), "not ready without a snapshot");
    assert_eq!(lab.status("a"), 503);
    let mut full = grant("a", "acme");
    full["expires_at"] = 99.into();
    let answer = lab.put(5, &[full, grant("b", "bolt")]);
    assert_eq!(answer.0, 200, "{answer:?}");
    assert!(lab.ready.load(SeqCst), "ready before the answer");
    let caller = lab.look("a").unwrap().unwrap();
    assert_eq!(caller.client.as_deref(), Some("acme"));
    assert_eq!(caller.expires_at, Some(99));
    assert!(caller.models.contains("m") && caller.models.len() == 1);
    assert!(caller.operations.unwrap().contains("/v1/chat/completions"));
    assert_eq!(caller.digest, sha("a"));

    let mut b = grant("b", "bolt");
    b["models"] = json!(["other"]);
    let answer = lab.patch(5, 9, json!({"add": [grant("c", "c")], "change": [b], "revoke": [hex(&sha("a")), hex(&sha("never"))]}));
    assert_eq!((answer.0, answer.1["absent"].as_u64()), (200, Some(1)), "{answer:?}");
    assert_eq!([lab.status("a"), lab.status("b"), lab.status("c")], [401, 200, 200]);
    assert!(lab.look("b").unwrap().unwrap().models.contains("other"));

    // An empty change renews the lease without the keys.
    lab.clock.pass(6_000);
    assert_eq!(lab.patch(9, 10, json!({})).0, 200);
    lab.clock.pass(6_000);
    assert_eq!(lab.status("b"), 200);
    let (status, body) = lab.send("GET", "", &json!(null));
    assert_eq!(
        (status, &body["revision"], &body["count"], &body["fresh"]),
        (200, &10.into(), &2.into(), &true.into())
    );
    let text = body.to_string();
    for secret in ["acme", "bolt", "/v1/chat", &hex(&sha("b"))[..12]] {
        assert!(!text.contains(secret), "{text}");
    }
}

#[test]
fn a_lease_ends_on_either_clock() {
    let lab = Lab::new();
    lab.put(1, &[grant("a", "a")]);
    lab.clock.pass(6_400);
    assert_eq!(lab.status("a"), 200);
    lab.clock.pass(100); // 7 seconds after issued_at, which was half a second old
    assert_eq!(lab.status("a"), 503);
    sleep(Duration::from_millis(400));
    assert!(!lab.ready.load(SeqCst));
    assert!(lab.log.lock().unwrap().iter().any(|line| line.contains("lease has ended")));

    // The chain is intact, so a change is enough.
    assert_eq!(lab.patch(1, 2, json!({})).0, 200);
    assert_eq!(lab.status("a"), 200);
    // Back an hour: the other clock ends it on time.
    lab.clock.step(-3_600_000);
    lab.clock.pass(7_000);
    assert_eq!(lab.status("a"), 503);
    // The control plane's clock is right again, or both were set back. Either way service returns.
    assert_eq!(lab.patch(2, 3, json!({})).0, 200);
    assert_eq!(lab.status("a"), 200);
    // An hour ahead: 503 at once, and it recovers.
    lab.clock.step(3_600_000);
    assert_eq!(lab.status("a"), 503);
    assert_eq!(lab.put(4, &[grant("a", "a")]).0, 200);
    assert_eq!(lab.status("a"), 200);
}

#[test]
fn issue_times() {
    let lab = Lab::new();
    let at = |time: u64, revision: u64| {
        let body = json!({"revision": revision, "issued_at": time, "grants": [grant("a", "a")]});
        lab.send("PUT", &lab.state(), &body)
    };
    assert_eq!(code(&at(NOW + 1, 1)), (409, "future"));
    assert_eq!(code(&at(NOW - 7, 1)), (409, "too_old"));
    assert_eq!(code(&at(0, 1)), (409, "too_old"));
    assert_eq!(code(&at(u64::MAX, 1)), (409, "future"));
    assert_eq!(lab.status("a"), 503);
    assert_eq!(at(NOW, 1).0, 200);
    // A good lease survives a message that came too late.
    assert_eq!(code(&at(NOW - 7, 2)), (409, "too_old"));
    assert_eq!(lab.status("a"), 200);
    let late = json!({"base": 1, "revision": 2, "issued_at": NOW + 5, "revoke": [hex(&sha("a"))]});
    assert_eq!(code(&lab.send("PATCH", &lab.state(), &late)), (409, "future"));
    assert_eq!(lab.status("a"), 200, "refused, so nothing of it counts");
}

#[test]
fn replays_gaps_and_reordering() {
    let lab = Lab::new();
    let first = lab.state();
    let snapshot =
        json!({"revision": 5, "issued_at": NOW, "grants": [grant("a", "a"), grant("b", "b")]});
    assert_eq!(code(&lab.patch(0, 1, json!({}))), (409, "empty"));
    assert_eq!(lab.send("PUT", &first, &snapshot).0, 200);
    let second = lab.state();
    let revoke = lab.message(5, 6, json!({"revoke": [hex(&sha("a"))]}));
    assert_eq!(lab.send("PATCH", &second, &revoke).0, 200);
    let third = lab.state();

    // The answer got lost: the same bytes again are safe and say so.
    let again = lab.send("PATCH", &second, &revoke);
    assert_eq!(
        (again.0, &again.1["applied"], &again.1["revision"]),
        (200, &false.into(), &6.into())
    );
    // Everything else from the past.
    assert_eq!(code(&lab.send("PUT", &first, &snapshot)), (412, "state"));
    let other = lab.message(5, 7, json!({}));
    assert_eq!(code(&lab.send("PATCH", &second, &other)), (412, "state"));
    assert_eq!(code(&lab.send("PUT", &third, &snapshot)), (409, "revision"));
    let (gap, back) = (lab.patch(5, 9, json!({})), lab.patch(6, 6, json!({})));
    assert_eq!((code(&gap), code(&back)), ((409, "gap"), (409, "revision")));
    assert_eq!(gap.1["snapshot_needed"], true);
    assert_eq!(lab.status("a"), 401);
    // Once something came after it, not even the exact repeat.
    assert_eq!(lab.patch(6, 7, json!({})).0, 200);
    assert_eq!(code(&lab.send("PATCH", &second, &revoke)), (412, "state"));
    assert_eq!([lab.status("a"), lab.status("b")], [401, 200]);
}

/// Revision 5 is still on its way when the gateway starts again. It must not bring back a key whose
/// revocation in revision 6 was confirmed.
#[test]
fn a_restart_takes_nothing_from_before() {
    let old = Lab::new();
    let first = old.state();
    let snapshot = json!({"revision": 5, "issued_at": NOW, "grants": [grant("a", "a")]});
    assert_eq!(old.send("PUT", &first, &snapshot).0, 200);
    let (second, revoke) = (old.state(), old.message(5, 6, json!({"revoke": [hex(&sha("a"))]})));
    assert_eq!(old.send("PATCH", &second, &revoke).0, 200);
    let third = old.state();
    drop(old);
    let new = Lab::new();
    for state in [&first, &second, &third] {
        assert_eq!(code(&new.send("PUT", state, &snapshot)), (412, "state"));
    }
    assert_eq!(new.status("a"), 503);
    assert!(!new.ready.load(SeqCst));
}

#[test]
fn two_publishers() {
    let lab = Lab::new();
    lab.put(1, &[grant("a", "a")]);
    let (slow, fast) = (lab.state(), lab.state());
    // Both read. One revokes. The other has an older view, but a higher number.
    assert_eq!(
        lab.send("PATCH", &fast, &lab.message(1, 2, json!({"revoke": [hex(&sha("a"))]}))).0,
        200
    );
    let stale = json!({"revision": 1_000, "issued_at": NOW, "grants": [grant("a", "a")]});
    assert_eq!(code(&lab.send("PUT", &slow, &stale)), (412, "state"));
    assert_eq!(code(&lab.send("PATCH", &slow, &lab.message(1, 1_000, json!({})))), (412, "state"));
    assert_eq!(lab.status("a"), 401);

    // The same during an upload that began in time.
    let state = lab.state();
    let body =
        json!({"revision": 9, "issued_at": NOW, "grants": [grant("a", "a"), grant("b", "b")]})
            .to_string();
    let raw = request("PUT", &state, &body);
    let mut upload = lab.connect();
    upload.write_all(&raw[..raw.len() - 20]).unwrap();
    sleep(Duration::from_millis(100));
    assert_eq!(
        lab.patch(2, 3, json!({"add": [grant("c", "c")]})).0,
        200,
        "a change waits for no snapshot"
    );
    assert_eq!(code(&ask(&mut upload, &raw[raw.len() - 20..])), (412, "state"));
    assert_eq!([lab.status("a"), lab.status("b"), lab.status("c")], [401, 401, 200]);
}

#[test]
fn bad_messages_change_nothing() {
    let lab = Lab::new();
    lab.put(1, &[grant("a", "a")]);
    let before = lab.state();
    let with = |field: &str, value: Value| {
        let mut grant = grant("x", "x");
        grant[field] = value;
        grant
    };
    let mut without = grant("x", "x");
    without.as_object_mut().unwrap().remove("operations");
    let secret = "sk-this-is-a-raw-key";
    let grants = [
        without,
        with("operations", json!(null)),
        with("operations", json!(["v1/chat"])),
        with("operations", json!(["/"])),
        with("operations", json!("/v1/chat")),
        with("models", json!([""])),
        with("models", json!([1])),
        with("models", json!(["m".repeat(2000)])),
        with("client_id", json!(" \u{1c}")),
        with("client_id", json!(null)),
        with("expires_at", json!(1.5)),
        with("expires_at", json!("1")),
        with("expires_at", json!(true)),
        with("digest", json!(secret)),
        with("digest", json!("0".repeat(63))),
        with("digest", json!("+1".repeat(32))),
        with("digest", json!("é".repeat(32))),
        with("monthly_budget", json!(5)),
        with("key", json!(secret)),
    ];
    for bad in &grants {
        for (method, body) in [
            ("PUT", json!({"revision": 2, "issued_at": NOW, "grants": [grant("a", "a"), bad]})),
            (
                "PATCH",
                json!({"base": 1, "revision": 2, "issued_at": NOW, "revoke": [hex(&sha("a"))], "add": [bad]}),
            ),
        ] {
            let answer = lab.send(method, &before, &body);
            assert_eq!(code(&answer), (400, "invalid"), "{method} {bad}");
            assert!(!answer.1.to_string().contains("sk-"), "{answer:?}");
        }
    }
    let good = grant("b", "b");
    for body in [
        json!({"revision": 2, "issued_at": NOW, "grants": [good, good]}),
        json!({"revision": 2, "issued_at": NOW}),
        json!({"revision": 2, "grants": []}),
        json!({"revision": -2, "issued_at": NOW, "grants": []}),
        json!({"revision": 2.0, "issued_at": NOW, "grants": []}),
        json!({"revision": u64::MAX, "issued_at": NOW, "grants": []}),
        json!({"revision": 2, "issued_at": NOW, "grants": [], "prices": {}}),
        json!([]),
    ] {
        assert_eq!(code(&lab.send("PUT", &before, &body)), (400, "invalid"), "{body}");
    }
    let raw = format!(r#"{{"revision":2,"issued_at":{NOW},"grants":[]"#);
    for text in [
        raw.clone(),
        format!("{raw}}}x"),
        format!("{raw},\"grants\":[]}}"),
        format!("{raw},\"revision\":3}}"),
        "[".repeat(100_000),
        String::new(),
    ] {
        let answer = ask(&mut lab.connect(), &request("PUT", &before, &text));
        assert_eq!(code(&answer), (400, "invalid"), "{text:.60}");
    }
    let (a, b) = (hex(&sha("a")), hex(&sha("b")));
    for (lists, expected) in [
        (json!({"revoke": [a, a]}), (400, "invalid")),
        (json!({"revoke": [a], "change": [grant("a", "a")]}), (400, "invalid")),
        (json!({"revoke": [b], "add": [good]}), (400, "invalid")),
        (json!({"revoke": [a], "add": [good, good]}), (400, "invalid")),
        (json!({"revoke": [a], "add": [grant("a", "a")]}), (409, "mismatch")),
        (json!({"revoke": [a], "change": [good]}), (409, "mismatch")),
        (json!({"revoked": [a]}), (400, "invalid")),
        (json!({"revoke": a}), (400, "invalid")),
    ] {
        assert_eq!(code(&lab.patch(1, 2, lists.clone())), expected, "{lists}");
    }
    assert_eq!((lab.state(), lab.grants.status().count), (before, 1));
    assert_eq!([lab.status("a"), lab.status("b"), lab.status("x")], [200, 401, 401]);
}

/// Every prefix of a message, with the connection closed there.
#[test]
fn truncated_anywhere() {
    let lab = Lab::new();
    lab.put(1, &[grant("a", "a")]);
    let state = lab.state();
    let put =
        json!({"revision": 2, "issued_at": NOW, "grants": [grant("x", "x")]}).to_string() + "  ";
    let patch = lab.message(1, 2, json!({"revoke": [hex(&sha("a"))]})).to_string() + "  ";
    for raw in [request("PUT", &state, &put), request("PATCH", &state, &patch)] {
        for end in 0..raw.len() {
            let mut stream = lab.connect();
            let _ = stream.write_all(&raw[..end]);
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            if let Some(answer) = answer(&mut stream) {
                assert_eq!(answer.0, 400, "{end}");
            }
        }
    }
    assert_eq!((lab.state(), lab.status("a"), lab.status("x")), (state, 200, 401));
}

#[test]
fn slow_and_huge_messages() {
    let limits = Limits { snapshot: 5_000, change: 1_000, grants: 3, ..quick() };
    let lab = Lab::with(limits, None, Hands::new());
    lab.put(1, &[grant("a", "a")]);
    let state = lab.state();
    let many = |n: usize| (0..n).map(|i| grant(&i.to_string(), "x")).collect::<Vec<_>>();
    assert_eq!(code(&lab.put(2, &many(4))), (400, "invalid"));
    assert_eq!(code(&lab.patch(1, 2, json!({"add": many(3)}))), (400, "invalid"));
    assert_eq!(code(&lab.put(2, &many(40))), (413, "too_large"));
    assert_eq!(code(&lab.patch(1, 2, json!({"add": many(30)}))), (413, "too_large"));
    for (length, expected) in [
        ("99999999999999999999999", 411),
        ("-1", 411),
        ("1, 1", 411),
        ("+5", 411),
        ("4999999999", 413),
    ] {
        let head = format!(
            "PUT /v1/grants HTTP/1.1\r\nif-match: {state}\r\ncontent-length: {length}\r\n\r\n"
        );
        assert_eq!(ask(&mut lab.connect(), head.as_bytes()).0, expected, "{length}");
    }
    let chunked = format!(
        "PUT /v1/grants HTTP/1.1\r\nif-match: {state}\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n"
    );
    assert_eq!(ask(&mut lab.connect(), chunked.as_bytes()).0, 411);
    let long = format!("GET /v1/grants HTTP/1.1\r\nx: {}\r\n\r\n", "y".repeat(9_000));
    assert_eq!(ask(&mut lab.connect(), long.as_bytes()).0, 431);

    // Two that stall take both places. A change still gets in, and the places come back.
    let raw = request("PUT", &state, &"x".repeat(4_000));
    let mut stalled: Vec<_> = (0..2).map(|_| lab.connect()).collect();
    stalled.iter_mut().for_each(|stream| stream.write_all(&raw[..200]).unwrap());
    sleep(Duration::from_millis(100));
    assert_eq!(code(&lab.put(2, &many(1))), (503, "busy"));
    assert_eq!(lab.patch(1, 2, json!({"revoke": [hex(&sha("a"))]})).0, 200);
    for stream in &mut stalled {
        assert_eq!(answer(stream).unwrap().0, 408);
    }
    // One byte now and then doesn't hold a place for ever.
    let raw = request("PUT", &lab.state(), &" ".repeat(4_000));
    let mut drip = lab.connect();
    let begun = Instant::now();
    drip.write_all(&raw[..200]).unwrap();
    while begun.elapsed() < Duration::from_secs(4) && drip.write_all(b" ").is_ok() {
        sleep(Duration::from_millis(100));
    }
    assert!(begun.elapsed() < Duration::from_secs(4), "it held on");
    assert_eq!(lab.put(3, &many(3)).0, 200);
}

#[test]
fn only_with_the_right_token() {
    let lab = Lab::with(quick(), Some(TOKEN), Hands::new());
    let state = lab.state();
    let body = json!({"revision": 1, "issued_at": NOW, "grants": [grant("a", "a")]}).to_string();
    let good = String::from_utf8(request("PUT", &state, &body)).unwrap();
    let bearer = format!("authorization: Bearer {TOKEN}\r\n");
    for change in [
        String::new(),
        "authorization: Bearer a\r\n".to_owned(),
        "authorization: Bearer \r\n".to_owned(),
        format!("authorization: Bearer {}\r\n", &TOKEN[..TOKEN.len() - 1]),
        format!("authorization: Bearer {TOKEN}x\r\n"),
        bearer.replace("abcdef", "abcdeg"),
        bearer.replace("Bearer", "Basic"),
        format!("{bearer}{bearer}"),
        format!("x-api-key: {TOKEN}\r\n"),
    ] {
        let (status, answer) = ask(&mut lab.connect(), good.replace(&bearer, &change).as_bytes());
        assert_eq!((status, answer), (401, json!({"error": "token"})), "{change}");
    }
    assert_eq!(lab.status("a"), 503);
    assert!(lab.log.lock().unwrap().iter().all(|line| !line.contains(&TOKEN[..12])));
    assert_eq!(ask(&mut lab.connect(), good.as_bytes()).0, 200);
}

/// Hundreds of silent connections must not keep the control plane out until the lease ends.
#[test]
fn a_crowd_at_the_door() {
    let lab =
        Lab::with(Limits { head: Duration::from_secs(60), ..quick() }, Some(TOKEN), Hands::new());
    let crowd: Vec<_> = (0..300).map(|_| lab.connect()).collect();
    let begun = Instant::now();
    assert_eq!(lab.put(1, &[grant("a", "a")]).0, 200);
    assert!(begun.elapsed() < Duration::from_secs(1), "{:?}", begun.elapsed());
    // And they must not pile up either.
    let closed = |mut stream: &std::os::unix::net::UnixStream| {
        stream.set_nonblocking(true).unwrap();
        stream.read(&mut [0]).is_ok_and(|n| n == 0)
    };
    let gone = crowd.iter().filter(|stream| closed(stream)).count();
    assert!(gone >= 230, "{gone}");
}

/// Whoever has shown the token keeps the place, also during a long upload.
#[test]
fn a_crowd_does_not_end_an_upload() {
    let limits = Limits { head: Duration::from_secs(60), idle: Duration::from_secs(5), ..quick() };
    let lab =
        Lab::with(Limits { total: Duration::from_secs(9), ..limits }, Some(TOKEN), Hands::new());
    let body = json!({"revision": 1, "issued_at": NOW, "grants": [grant("a", "a")]}).to_string();
    let raw = request("PUT", &lab.state(), &body);
    let mut upload = lab.connect();
    upload.write_all(&raw[..raw.len() - 9]).unwrap();
    sleep(Duration::from_millis(200));
    let _crowd: Vec<_> = (0..200).map(|_| lab.connect()).collect();
    sleep(Duration::from_millis(200));
    assert_eq!(ask(&mut upload, &raw[raw.len() - 9..]).0, 200);
}

/// The steady clock counts from `issued_at` too, and not from when the message came.
#[test]
fn an_old_message_gets_only_the_rest_of_its_lease() {
    let lab = Lab::new();
    let body = json!({"revision": 1, "issued_at": NOW - 5, "grants": [grant("a", "a")]});
    assert_eq!(lab.send("PUT", &lab.state(), &body).0, 200);
    lab.clock.step(-3_600_000);
    lab.clock.pass(1_400);
    assert_eq!(lab.status("a"), 200);
    lab.clock.pass(200);
    assert_eq!(lab.status("a"), 503);
}

#[test]
fn a_repeat_ends_with_the_next_snapshot() {
    let lab = Lab::new();
    lab.put(1, &[grant("a", "a")]);
    let (state, revoke) = (lab.state(), lab.message(1, 2, json!({"revoke": [hex(&sha("a"))]})));
    assert_eq!(lab.send("PATCH", &state, &revoke).0, 200);
    assert_eq!(lab.put(3, &[grant("a", "a")]).0, 200);
    // A 200 would say that the key is revoked, and it is not.
    assert_eq!(code(&lab.send("PATCH", &state, &revoke)), (412, "state"));
}

#[test]
fn a_silent_upload_ends_early() {
    let lab = Lab::with(Limits { total: Duration::from_secs(20), ..quick() }, None, Hands::new());
    let raw = request("PUT", &lab.state(), &" ".repeat(400));
    let (mut upload, begun) = (lab.connect(), Instant::now());
    assert_eq!(ask(&mut upload, &raw[..raw.len() - 9]).0, 408);
    assert!(begun.elapsed() < Duration::from_secs(5));
}

#[test]
fn where_it_listens() {
    let open = |listen: Listen, token: Option<&str>, lease: u64| {
        let options = Options {
            listen,
            token: token.map(Secret::new),
            lease_seconds: lease,
            limits: quick(),
        };
        Feed::open(options, Arc::new(SystemClock::new()), Arc::new(|_| ()))
    };
    let tcp = |address: &str| Listen::Tcp(address.parse().unwrap(), None);
    for (listen, token, lease, text) in [
        (tcp("127.0.0.1:0"), None, 7, "needs a token"),
        (tcp("127.0.0.1:0"), Some("short"), 7, "32 visible"),
        (tcp("0.0.0.0:0"), Some(TOKEN), 7, "TLS outside"),
        (tcp("[::]:0"), Some(TOKEN), 7, "TLS outside"),
        (tcp("127.0.0.1:0"), Some(TOKEN), 0, "lease"),
        (Listen::Unix("feed.sock".into()), None, 7, "absolute"),
    ] {
        assert!(open(listen, token, lease).err().unwrap().contains(text), "{text}");
    }
    let root = root();
    let path = root.join("feed.sock");
    let unix = || open(Listen::Unix(path.clone()), None, 7);
    let feed = unix().ok().unwrap();
    assert_eq!(std::fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(unix().err().unwrap().contains("Another process"));
    drop(feed);
    assert!(!path.exists());
    // Somebody has put another socket there meanwhile. It stays.
    let feed = unix().ok().unwrap();
    std::fs::rename(&path, root.join("old.sock")).unwrap();
    let _other = std::os::unix::net::UnixListener::bind(&path).unwrap();
    drop(feed);
    assert!(path.exists());
    std::fs::remove_file(&path).unwrap();
    // Killed: the file stays, but nobody listens.
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    // Another process has found that too and is about to put its own socket there.
    let other = std::fs::File::open(root.join("feed.sock.lock")).unwrap();
    other.lock().unwrap();
    assert!(unix().err().unwrap().contains("Another process"));
    assert!(path.exists());
    drop(other);
    assert!(unix().is_ok());
    std::fs::write(&path, "data").unwrap();
    assert!(unix().err().unwrap().contains("not a socket"));
    std::fs::remove_file(&path).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
    assert!(unix().err().unwrap().contains("private directory"));

    // Private itself, but others may rename it. With the sticky bit, as in /tmp, they may not.
    let inner = root.join("inner");
    std::fs::create_dir(&inner).unwrap();
    std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
    for (mode, safe) in [(0o777, false), (0o770, false), (0o1777, true), (0o755, true)] {
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
        let opened = open(Listen::Unix(inner.join("feed.sock")), None, 7);
        assert_eq!(opened.is_ok(), safe, "{mode:o}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn over_tls() {
    let root = root();
    let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let (cert, key) = (root.join("cert.pem"), root.join("key.pem"));
    std::fs::write(&cert, made.cert.pem()).unwrap();
    std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
    let tls = gw_http_server::tls::load(&cert, Some(&key)).unwrap();
    let options = Options {
        listen: Listen::Tcp("0.0.0.0:0".parse().unwrap(), Some(tls)),
        token: Some(Secret::new(TOKEN)),
        lease_seconds: 7,
        limits: quick(),
    };
    let feed = Feed::open(options, Arc::new(SystemClock::new()), Arc::new(|_| ())).unwrap();
    let grants = feed.grants();
    let running = feed.start(Arc::new(|_| ())).unwrap();
    let port = running.address().unwrap().port();
    // Plain HTTP gets nowhere.
    let mut plain = TcpStream::connect(("127.0.0.1", port)).unwrap();
    plain.write_all(&request("GET", "", "")).unwrap();
    let mut out = Vec::new();
    let _ = plain.read_to_end(&mut out);
    assert!(!out.starts_with(b"HTTP"));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let body = json!({"revision": 1, "issued_at": now, "grants": [grant("a", "a")]});
    let done = std::process::Command::new("curl")
        .args([
            "-sS",
            "--cacert",
            cert.to_str().unwrap(),
            "-X",
            "PUT",
            "-H",
            &format!("authorization: Bearer {TOKEN}"),
        ])
        .args([
            "-H",
            "expect: 100-continue",
            "-H",
            &format!("if-match: \"{}\"", grants.status().state),
        ])
        .args(["-d", &body.to_string(), &format!("https://localhost:{port}/v1/grants")])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&done.stdout);
    assert!(text.contains("\"applied\":true"), "{text} {}", String::from_utf8_lossy(&done.stderr));
    assert!(look(&grants, &sha("a")).unwrap().is_some());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Lookups on two threads all the time. One that began after a confirmed revocation must not find
/// the key.
#[test]
fn no_lookup_passes_after_the_answer() {
    let lab = Lab::with(quick(), None, Hands::new());
    let keys: Vec<String> = (0..20).map(|i| format!("k{i}")).collect();
    // Both halves of a pair come and go in one message.
    let all: Vec<_> = keys.iter().map(|key| grant(key, "x")).collect();
    assert_eq!(lab.put(1, &all).0, 200);
    // Odd while a revocation is confirmed.
    let turns = (0..20).map(|_| AtomicU64::new(0)).collect::<Vec<_>>();
    let (stop, looks) = (AtomicBool::new(false), AtomicU64::new(0));
    let digests: Vec<_> = keys.iter().map(|key| sha(key)).collect();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while !stop.load(SeqCst) {
                    for (digest, gone) in digests.iter().zip(&turns) {
                        let turn = gone.load(SeqCst);
                        let found = look(&lab.grants, digest).unwrap().is_some();
                        assert!(
                            !(turn % 2 == 1 && found && gone.load(SeqCst) == turn),
                            "it passed"
                        );
                        looks.fetch_add(1, SeqCst);
                    }
                }
            });
        }
        let mut revision = 1;
        for round in 0..150 {
            let at = round % 20;
            let revoke = json!({"revoke": [hex(&digests[at])]});
            let answer = match round % 3 {
                0 => {
                    let rest: Vec<_> =
                        (0..20).filter(|i| *i != at).map(|i| all[i].clone()).collect();
                    lab.put(revision + 1, &rest)
                }
                _ => lab.patch(revision, revision + 1, revoke),
            };
            assert_eq!(answer.0, 200, "{answer:?}");
            turns[at].fetch_add(1, SeqCst);
            sleep(Duration::from_micros(300));
            turns[at].fetch_add(1, SeqCst);
            assert_eq!(lab.patch(revision + 1, revision + 2, json!({"add": [all[at]]})).0, 200);
            revision += 2;
        }
        stop.store(true, SeqCst);
    });
    assert!(looks.load(SeqCst) > 100_000);
}

/// Each message rewrites both keys. Whoever has seen one key of a message must not see the other
/// from before it.
#[test]
fn a_message_is_never_half_there() {
    let lab = Lab::new();
    let keys = ["x", "y"].map(sha);
    assert!(keys[0][..2] != keys[1][..2], "in different parts");
    let both = |n: u64| ["x", "y"].map(|key| grant(key, &n.to_string()));
    assert_eq!(lab.put(1, &both(1)).0, 200);
    let stop = AtomicBool::new(false);
    let seen = |digest| {
        let caller = look(&lab.grants, digest).unwrap().unwrap();
        caller.client.unwrap().parse::<u64>().unwrap()
    };
    std::thread::scope(|scope| {
        for (first, second) in [(0, 1), (1, 0)] {
            let (keys, stop, seen) = (&keys, &stop, &seen);
            scope.spawn(move || {
                while !stop.load(SeqCst) {
                    let one = seen(&keys[first]);
                    let other = seen(&keys[second]);
                    assert!(other >= one, "{one} then {other}");
                }
            });
        }
        for n in 2..1500 {
            let answer = match n % 5 {
                0 => lab.put(n, &both(n)),
                _ => lab.patch(n - 1, n, json!({"change": both(n)})),
            };
            assert_eq!(answer.0, 200, "{answer:?}");
        }
        stop.store(true, SeqCst);
    });
}
