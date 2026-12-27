//! No key gets from a provider's error to the client.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gw_prov_openai::OpenAiChat;
use gw_types::{
    ApiRequest, Destination, Dialect, Family, GatewayError, JsonText, Operation, Prepared, PyStyle,
    ReplyHead, Secret, StreamStage, Target, Translator, py_dumps, render,
};
use std::time::Duration;

const HEAD: ReplyHead = ReplyHead { status: 200, headers: Vec::new() };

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
            format!(r#"{{"detail":{{{text}:[{text}]}}}}"#),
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

/// The error of a lost connection.
fn lost(mut stage: Box<dyn StreamStage>, text: &str) -> String {
    let mut out = Vec::new();
    stage.failure(&GatewayError::transport(text), &mut out);
    String::from_utf8(out).unwrap()
}

fn prepare(stream: bool) -> Prepared {
    let text = format!(
        r#"{{"model":"public-alias","messages":[{{"role":"user","content":"Hi"}}],"stream":{stream}}}"#
    );
    let request = ApiRequest {
        op: Operation::Chat,
        alias: "public-alias".into(),
        stream,
        text: JsonText::client(text.into()).unwrap(),
        upload: None,
        headers: Vec::new(),
    };
    let target = Target {
        family: Family("openai"),
        model: "gpt-4o-mini".into(),
        key: Secret::new(KEY),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    };
    OpenAiChat::new("openai").unwrap().prepare(&request, &target).unwrap()
}

#[test]
fn no_disguise_gets_a_key_to_the_client() {
    let good = r#"data: {"id":"c","model":"gpt-4o-mini","choices":[{"index":0,"delta":{"content":"Hi"}}]}"#;
    let start = || prepare(true).reply.stream(&HEAD);
    for text in disguises() {
        for error in errors(&text) {
            let body = format!(r#"{{"error":{error}}}"#);
            let result = prepare(false).reply.buffered(&HEAD, body.clone().into());
            hidden(&seen(&result.unwrap_err()), &body);
            // With choices, the error goes on inside the reply. A repeated name takes another path.
            for more in ["", r#","a":1,"a":2"#] {
                let body = format!(r#"{{"choices":[{{"message":{{}}}}],"error":{error}{more}}}"#);
                let reply = prepare(false).reply.buffered(&HEAD, body.clone().into()).unwrap();
                let shown = String::from_utf8(reply.body.to_vec()).unwrap();
                let value = JsonText::client(shown.into()).unwrap().value();
                assert!(value.get("error").is_some());
                hidden(&py_dumps(&value, PyStyle::CompactUnicode).unwrap(), &body);
            }
            // The name may hold an escape, and the event may look like an ordinary one.
            let name = body.replacen("error", "\\u0065rr\\u006Fr", 1);
            let late = name.replacen('{', r#"{"model":"gpt-4o-mini","choices":[],"#, 1);
            for (before, body) in
                [("", &body), (good, &body), ("", &name), (good, &name), (good, &late)]
            {
                let wire = format!("{before}\n\ndata: {body}\n\n");
                let shown = streamed(start, wire.as_bytes());
                assert!(shown.contains("error"), "{shown}");
                hidden(&shown, body);
            }
        }
        // Not JSON, or JSON but no object.
        let line = text.replace('\n', " ");
        for data in [line.clone(), format!("{{'error': '{line}'}}"), quoted(&line)[0].clone()] {
            for before in ["", good] {
                let wire = format!("{before}\n\nevent: error\ndata: {data}\n\n");
                hidden(&streamed(start, wire.as_bytes()), &wire);
            }
        }
        hidden(&lost(start(), &text), &text);
    }
}
