//! What a provider says beside its message reaches a client only in the form that Python allows.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gw_http_client::provider_error;
use gw_types::{
    ApiRequest, Destination, Dialect, Family, JsonText, Operation, Registry, ReplyHead, Secret,
    Target, render,
};
use std::time::Duration;

const KEY: &str = "opaque-provider-test-key";

/// The headers and the body that an Anthropic client gets.
fn shown(headers: &[(&str, &str)], body: &str) -> String {
    let headers: Vec<_> = headers.iter().map(|(n, v)| ((*n).into(), (*v).into())).collect();
    let error = provider_error(503, &headers, body.as_bytes(), [KEY]);
    let shown = render(&error, Dialect::Anthropic);
    format!("{:?} {}", shown.headers, String::from_utf8_lossy(&shown.body))
}

const PLAIN: &str = r#"{"error":{"message":"no"}}"#;
const NOTHING: &str = r#"[] {"type":"error","error":{"message":"no"}}"#;

#[test]
fn retry_after() {
    for good in ["7", "0000000017", "Wed, 21 Oct 2015 07:28:00 GMT"] {
        let want =
            format!(r#"[("retry-after", "{good}")] {{"type":"error","error":{{"message":"no"}}}}"#);
        assert_eq!(shown(&[("retry-after", good)], PLAIN), want);
    }
    for bad in [KEY, "17, 23", "-1", "1.5", "12345678901", "Bearer abcdefgh1", ""] {
        assert_eq!(shown(&[("retry-after", bad)], PLAIN), NOTHING, "{bad}");
    }
    assert_eq!(shown(&[("retry-after", "17"), ("retry-after", "23")], PLAIN), NOTHING);
}

#[test]
fn request_ids_content_type_and_limits() {
    for name in [
        "request-id",
        "x-request-id",
        "content-type",
        "anthropic-ratelimit-requests-remaining",
        "x-ratelimit-remaining-tokens",
        "anthropic-organization-id",
        "set-cookie",
    ] {
        assert_eq!(shown(&[(name, KEY)], PLAIN), NOTHING, "{name}");
    }
}

#[test]
fn error_type_and_code() {
    for name in ["type", "code"] {
        let with = |value: &str| {
            shown(&[], &format!(r#"{{"error":{{"message":"no","{name}":"{value}"}}}}"#))
        };
        let want = format!(
            r#"[] {{"type":"error","error":{{"message":"no","{name}":"overloaded_error"}}}}"#
        );
        assert_eq!(with("overloaded_error"), want);
        let long = "a".repeat(65);
        let around = format!("x{KEY}x");
        for bad in [KEY, &around, "sk-abcdefgh1", "invalid/error", "1st", "a b", "", &long] {
            assert_eq!(with(bad), NOTHING, "{name} {bad}");
        }
    }
}

#[test]
fn param_and_unknown_members() {
    for name in ["param", "request_id", "details"] {
        let body = format!(r#"{{"error":{{"message":"no","{name}":"{KEY}"}},"{name}":"{KEY}"}}"#);
        assert_eq!(shown(&[], &body), NOTHING, "{name}");
    }
    assert_eq!(shown(&[], &PLAIN.replace("no", KEY)), NOTHING.replace("no", "***"));
}

/// The headers of a good reply are never copied.
#[test]
fn a_good_reply_takes_nothing_from_the_headers() {
    let mut registry = Registry::new();
    assert!(gw_prov_messages::register(&mut registry));
    let target = Target {
        family: Family("anthropic"),
        model: "claude-opus-4-8".into(),
        key: Secret::new(KEY),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    };
    let text = r#"{"model":"a","max_tokens":9,"messages":[{"role":"user","content":"Hi"}]}"#;
    let request = ApiRequest {
        op: Operation::Messages,
        alias: "a".into(),
        stream: false,
        text: JsonText::client(text.into()).unwrap(),
        upload: None,
        headers: Vec::new(),
    };
    let translator = registry.get(target.family, Operation::Messages).unwrap();
    let names = ["content-type", "request-id", "retry-after", "anthropic-ratelimit-tokens-limit"];
    let head = ReplyHead {
        status: 200,
        headers: names.map(|name| (name.to_owned(), KEY.to_owned())).into(),
    };
    let reply = translator.prepare(&request, &target).unwrap().reply;
    let reply = reply.buffered(&head, r#"{"type":"message","model":"m"}"#.into()).unwrap();
    assert_eq!(reply.mime, "application/json");
    assert!(!String::from_utf8_lossy(&reply.body).contains(KEY));
}

/// A customer's server can name itself in an error.
#[test]
fn private_names_of_a_customer() {
    let mut registry = Registry::new();
    assert!(gw_prov_messages::register(&mut registry));
    let target = Target {
        family: Family("anthropic_compatible"),
        model: "in-house-7b".into(),
        key: Secret::new(KEY),
        destination: Destination::Customer { host: "LLM.customer.example".into() },
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    };
    let secrets = registry.get(target.family, Operation::Messages).unwrap().secrets(&target);
    let body = br#"{"error":{"message":"in-house-7b at llm.customer.example refused opaque-provider-test-key"}}"#;
    let error = provider_error(401, &[], body, secrets.iter().map(Secret::expose));
    assert_eq!(error.message, "*** at *** refused ***");
}
