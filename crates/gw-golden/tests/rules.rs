//! The comparison rules on small examples.
#![allow(clippy::unwrap_used)]

use gw_golden::case::{Response, Sent};
use gw_golden::json::{Value, parse, same_number};
use gw_golden::{Case, Comparison, Difference, Split, glob, scan, sse};

fn case() -> Case {
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus");
    gw_golden::load(&corpus, &corpus.join("openai/chat/buffered/minimal.json")).unwrap()
}

fn sent(body: &str) -> Sent {
    Sent { method: "POST".into(), url: "u".into(), headers: vec![], body: body.into() }
}

fn requests(a: &str, b: &str) -> Vec<Difference> {
    let mut c = Comparison::new(&case(), None);
    c.sent("p", &sent(a), &sent(b));
    c.finish()
}

fn responses(a: &str, b: &str, mime: &str) -> Vec<Difference> {
    let response = |body: &str| Response {
        status: 200,
        headers: vec![("content-type".into(), mime.into())],
        body: body.into(),
        clean: true,
    };
    let mut c = Comparison::new(&case(), None);
    c.response(&response(a), &response(b));
    c.finish()
}

#[test]
fn request_bodies_allow_spacing_and_escapes_only() {
    assert!(
        requests(r#"{"a":"é","b":[1,2.50]}"#, r#"{ "a" : "\u00e9", "b":[1, 2.5] }"#).is_empty()
    );
    assert_eq!(requests(r#"{"a":1,"b":2}"#, r#"{"b":2,"a":1}"#)[0].part, "p.body.member-order");
    assert_eq!(requests(r#"{"a":1}"#, r#"{"a":1.0}"#)[0].part, "p.body.a");
    assert_eq!(requests(r#"{"a":1}"#, r#"{"a":1,"a":1}"#).len(), 1);
    assert_eq!(requests(r#"{"a":{"b":[1]}}"#, r#"{"a":{"b":[2]}}"#)[0].part, "p.body.a.b[0]");
}

#[test]
fn numbers_compare_as_python_reads_them() {
    for (a, b, same) in [
        ("1", "1", true),
        ("0", "-0", true),
        ("0.0", "-0.0", false),
        ("1e2", "100.0", true),
        ("1", "1.0", false),
        ("123456789012345678901234567890", "123456789012345678901234567891", false),
        ("0.1", "0.10000000000000001", true),
    ] {
        assert_eq!(same_number(a, b), same, "{a} {b}");
    }
}

#[test]
fn responses_ignore_member_order_but_not_events() {
    assert!(responses(r#"{"a":1,"b":2}"#, r#"{"b":2,"a":1}"#, "application/json").is_empty());
    let mime = "text/event-stream";
    assert!(
        responses(
            "event: x\ndata: {\"a\":1}\n\n",
            ": hi\n\nevent:x\r\ndata:{ \"a\": 1 }\r\n\r\n",
            mime
        )
        .is_empty()
    );
    assert_eq!(
        responses("event: x\ndata: 1\n\n", "event: y\ndata: 1\n\n", mime)[0].part,
        "response.events[0].event"
    );
    assert_eq!(
        responses("data: 1\n\n", "data: 1\n\ndata: 2\n\n", mime)[0].part,
        "response.events.length"
    );
    assert_eq!(responses("data: 1\n\n", "data: 1\n\ndata: 2", mime)[0].part, "response.tail");
}

#[test]
fn generated_identifiers_match_by_shape_and_stay_the_same() {
    let hex = |c: char| c.to_string().repeat(32);
    let body = |a: &str, b: &str| format!(r#"[{{"id":"chatcmpl-{a}"}},{{"id":"chatcmpl-{b}"}}]"#);
    let expected = body("<gen:1:hex32>", "<gen:1:hex32>");
    let json = "application/json";
    assert!(responses(&expected, &body(&hex('a'), &hex('a')), json).is_empty());
    assert_eq!(responses(&expected, &body(&hex('a'), &hex('b')), json).len(), 1);
    assert_eq!(responses(&expected, &body(&hex('A'), &hex('A')), json).len(), 2);
    assert_eq!(responses(&expected, &body("abc", "abc"), json).len(), 2);
    let now = case().now;
    assert!(
        responses(&format!(r#"{{"created":{now}}}"#), &format!(r#"{{"created":{now}}}"#), json)
            .is_empty()
    );
    assert_eq!(responses(&format!(r#"{{"created":{now}}}"#), r#"{"created":5}"#, json).len(), 1);
}

#[test]
fn multipart_boundaries_do_not_matter_and_parts_do() {
    let form = |boundary: &str, value: &str| Sent {
        headers: vec![("content-type".into(), format!("multipart/form-data; boundary={boundary}"))],
        ..sent(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n{value}\r\n--{boundary}--\r\n"
        ))
    };
    let compare = |a: &Sent, b: &Sent| {
        let mut c = Comparison::new(&case(), None);
        c.sent("p", a, b);
        c.finish()
    };
    assert!(compare(&form("x", "1"), &form("yy", "1")).is_empty());
    assert_eq!(compare(&form("x", "1"), &form("yy", "2"))[0].part, "p.body.parts[0]");
}

#[test]
fn json_reader_refuses_what_is_not_json() {
    for bad in [
        "",
        "{",
        "[1,]",
        "{\"a\"}",
        "01",
        "1.",
        "+1",
        "\"\\x\"",
        "\"\n\"",
        "nul",
        "1 2",
        "{\"a\":1,}",
        "\"\\u12\"",
        "-",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
    assert_eq!(parse(r#""\ud83c\udf0d""#).unwrap(), Value::String("\u{1f30d}".into()));
    assert_ne!(parse(r#""\ud800""#).unwrap(), parse(r#""\ud801""#).unwrap());
    let deep = "[".repeat(100_000);
    assert!(parse(&deep).is_err());
}

#[test]
fn events_follow_the_standard() {
    let (events, tail) = sse::events(
        b"\xef\xbb\xbfid: 1\r\nevent: a\r\ndata: x\r\ndata:  y\r\r\nretry: 5\n\ndata: z",
    );
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].name.as_str(), events[0].data.as_str()), ("a", "x\n y"));
    assert_eq!(tail, b"data: z");
}

#[test]
fn random_splits_repeat() {
    let chunks = vec![(0..=255).collect::<Vec<u8>>()];
    assert_eq!(Split::Random(3).chunks(&chunks), Split::Random(3).chunks(&chunks));
    assert_ne!(Split::Random(3).chunks(&chunks), Split::Random(4).chunks(&chunks));
    assert_eq!(Split::SingleBytes.chunks(&chunks).len(), 256);
}

#[test]
fn globs_and_key_shapes() {
    assert!(glob("*/error/connect*", "azure/chat/error/connect-stream"));
    assert!(!glob("*/error/connect", "azure/chat/error/connect-stream"));
    assert!(glob("*", "a/b"));
    // Built at run time, so that this file passes its own scan.
    let key = format!("{}-{}", "sk", "abcdefghij0123456789ABCD");
    assert_eq!(scan::text(&format!("Bearer {key}")).len(), 1);
    assert_eq!(scan::text(&format!("ta{key}")).len(), 0);
    assert_eq!(scan::text("golden-key-openai").len(), 0);
}
