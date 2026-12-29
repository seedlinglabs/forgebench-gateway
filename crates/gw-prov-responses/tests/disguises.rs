//! No key gets from a provider's error to the client.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gw_prov_responses::Responses;
use gw_types::{
    ApiRequest, Destination, Dialect, Family, GatewayError, JsonText, Operation, Prepared, PyStyle,
    ReplyHead, Secret, StreamStage, Target, Translator, py_dumps, render,
};
use std::time::Duration;

const KEY: &str = "sk-T3st/Key+0123456789==";
/// Another key, which only its form gives away.
const OTHER: &str = "sk-0th3r_0123456789";

/// Provider texts that hold a key in some disguise.
fn disguises() -> Vec<String> {
    let mut all = Vec::new();
    for before in [
        "",
        "Bearer ",
        "bearer\u{a0}",
        "(",
        "é",
        "中",
        "\u{301}",
        "\u{345}",
        "\u{93e}",
        "\u{5b0}",
        "\u{24b6}",
        "\u{a0}",
        "\u{200d}",
        "\n",
        "\\n",
        "\\u000a",
        "%20",
        "'",
        "\"",
    ] {
        for key in [KEY, OTHER] {
            for after in ["", "\u{345}", "é", " failed"] {
                all.push(format!("bad key {before}{key}{after}"));
            }
        }
    }
    all.extend([
        format!("x{KEY}{KEY}y"),
        format!("{OTHER} {KEY}, {OTHER}"),
        KEY.replace('/', "\\/"),
        KEY.replace('/', "\\u002f"),
        KEY.replace('/', "%2F").replace('+', "%2b").replace('=', "%3D"),
        "Bearer T3st\u{17f}0123456789".to_owned(),
        "Bearer T3st\u{212a}\u{131}\u{130}0123456789".to_owned(),
    ]);
    all
}

fn hidden(shown: &str, sent: &str) {
    for part in ["sk-", "T3st", "0th3r", "0123456789"] {
        assert!(!shown.contains(part), "{shown}\nfrom {sent}");
    }
}

/// `text` as JSON, plainly and with every character escaped.
fn quoted(text: &str) -> [String; 2] {
    let plain = py_dumps(&text.into(), PyStyle::CompactUnicode).unwrap();
    let escaped: String = text.encode_utf16().map(|unit| format!("\\u{unit:04x}")).collect();
    [plain, format!("\"{escaped}\"")]
}

/// What a client can see of an error, and what a log can.
fn seen(error: &GatewayError) -> String {
    let shown = render(error, Dialect::OpenAi);
    format!("{} {:?} {error:?}", String::from_utf8_lossy(&shown.body), shown.headers)
}

/// Every form an `error` can have.
fn errors(text: &str) -> Vec<String> {
    let forms = quoted(text).map(|text| {
        [
            format!(r#"{{"type":"overloaded_error","code":429,"message":{text}}}"#),
            format!(r#"{{"code":{text},"type":{text},"message":[{text}]}}"#),
            format!(r#"{{"detail":{{"a":[{text}]}}}}"#),
            format!(r#"{{"message":"bad","details":{{{text}:1}}}}"#),
            format!(r#"{{{text}:{{{text}:[]}}}}"#),
            format!("[{text}]"),
            text,
        ]
    });
    forms.concat()
}

/// The stream's output and its error, whole and in single bytes.
fn streamed(start: impl Fn() -> Box<dyn StreamStage>, wire: &[u8]) -> String {
    let mut all = String::new();
    for size in [wire.len(), 1] {
        let (mut stage, mut out) = (start(), Vec::new());
        let fed = wire.chunks(size).try_for_each(|chunk| stage.feed(chunk, &mut out));
        if let Err(error) = fed.and_then(|()| stage.finish(&mut out).map(drop)) {
            stage.failure(&error, &mut out);
            all.push_str(&seen(&error));
        }
        all.push_str(&String::from_utf8_lossy(&out));
    }
    all
}

fn prepare(family: &'static str, stream: bool) -> Prepared {
    let text = format!(
        r#"{{"model":"public-alias","store":false,"input":"Hi","max_output_tokens":9,"stream":{stream}}}"#
    );
    let request = ApiRequest {
        op: Operation::Responses,
        alias: "public-alias".into(),
        stream,
        text: JsonText::client(text.into()).unwrap(),
        upload: None,
        headers: Vec::new(),
    };
    let target = Target {
        family: Family(family),
        model: "gpt-5.4".into(),
        key: Secret::new(KEY),
        destination: match family {
            "azure" => {
                Destination::Azure { resource: "east-1".into(), api_version: Some("v1".into()) }
            }
            "openai_compatible_responses" => {
                Destination::Customer { host: "llm.customer.example".into() }
            }
            _ => Destination::Fixed,
        },
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    };
    let translator = Responses::new(target.family, Operation::Responses).unwrap();
    translator.prepare(&request, &target).unwrap()
}

#[test]
fn no_disguise_gets_a_key_to_the_client() {
    for family in ["openai", "azure", "openai_compatible_responses"] {
        let mime = |mime: &str| ReplyHead {
            status: 200,
            headers: vec![("content-type".into(), mime.into())],
        };
        let start = || prepare(family, true).reply.stream(&mime("text/event-stream"));
        for text in disguises() {
            for error in errors(&text) {
                let failed = format!(
                    r#"{{"id":"r","object":"response","status":"failed","output":[],"error":{error}}}"#
                );
                let reply = prepare(family, false).reply;
                let shown = match reply.buffered(&mime("application/json"), failed.clone().into()) {
                    Ok(reply) => String::from_utf8(reply.body.to_vec()).unwrap(),
                    Err(error) => seen(&error),
                };
                hidden(&shown, &failed);
                for (kind, data) in [
                    ("error", format!(r#"{{"type":"error","error":{error}}}"#)),
                    (
                        "response.failed",
                        format!(r#"{{"type":"response.failed","response":{failed}}}"#),
                    ),
                ] {
                    let wire = format!("event: {kind}\ndata: {data}\n\n");
                    let shown = streamed(start, wire.as_bytes());
                    assert!(!shown.is_empty());
                    hidden(&shown, &data);
                }
            }
        }
    }
}
