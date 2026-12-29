//! Compares the parser and `py_dumps` with the Python gateway.
//!
//! Needs `python3` with the gateway's dependencies and its source on `PYTHONPATH`:
//! `cargo test --test python -- --ignored`

use bytes::Bytes;
use gw_types::{JsonText, PyStyle, py_dumps};
use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};

const CASES: usize = 200_000;

/// One hex line in, one line out: `-` for a refusal, else the hex of the six texts.
const PYTHON: &str = r#"
import json, sys
from forgebench_gateway.providers.request_json import strict_json
for line in sys.stdin:
    try:
        value = strict_json(bytes.fromhex(line))
    except (ValueError, RecursionError):
        print("-")
        continue
    short = {"separators": (",", ":")}
    texts = [
        json.dumps(value, sort_keys=True, **short),
        json.dumps(value, sort_keys=True, ensure_ascii=False, **short),
        json.dumps(value, **short), json.dumps(value),
        json.dumps(value, ensure_ascii=False), json.dumps(value, ensure_ascii=False, **short),
    ]
    print("\n".join(texts).encode().hex())
"#;

const STYLES: [PyStyle; 6] = [
    PyStyle::CanonicalSorted,
    PyStyle::CanonicalSortedUnicode,
    PyStyle::Compact,
    PyStyle::Default,
    PyStyle::DefaultUnicode,
    PyStyle::CompactUnicode,
];

struct Random(u64);
impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

fn string(r: &mut Random, out: &mut String) {
    out.push('"');
    for _ in 0..r.below(5) {
        out.push_str(r.pick(&[
            "a",
            "Z",
            "~",
            "\u{7f}",
            "\u{80}",
            "é",
            "\u{2028}",
            "\u{ffff}",
            "😀",
            "/",
            "\\/",
            "\\\"",
            "\\\\",
            "\\b",
            "\\f",
            "\\n",
            "\\r",
            "\\t",
            "\\u0000",
            "\\u001F",
            "\\u00e9",
            "\\ud83d\\ude00",
            "\\uDBFF\\uDFFF",
            "\\uffff",
        ]));
    }
    out.push('"');
}

fn number(r: &mut Random, out: &mut String) {
    if r.below(2) == 0 {
        // Any finite double, so every exponent is reached.
        let value = f64::from_bits((r.below(usize::MAX) as u64) ^ ((r.below(2) as u64) << 63));
        if value.is_finite() {
            let _ =
                if r.below(2) == 0 { write!(out, "{value:e}") } else { write!(out, "{value:?}") };
            return;
        }
    }
    if r.below(8) == 0 {
        // Quarters just below 2^51 lie halfway between two shortest texts.
        let _ = write!(out, "{}{}", (1 << 50) + r.below(1 << 50), r.pick(&[".25", ".75", ".5"]));
        return;
    }
    if r.below(3) == 0 {
        out.push('-');
    }
    let bits = r.below(63);
    let _ = write!(out, "{}", r.below(1 << bits));
    if r.below(3) == 0 {
        out.push_str(&"7".repeat(r.below(40)));
    }
    if r.below(2) == 0 {
        let _ = write!(out, ".{:04}", r.below(10_000));
    }
    if r.below(3) == 0 {
        let _ = write!(out, "{}{}{}", r.pick(&["e", "E"]), r.pick(&["", "+", "-"]), r.below(330));
    }
}

fn value(r: &mut Random, depth: usize, out: &mut String) {
    match r.below(if depth > 4 { 5 } else { 9 }) {
        0 | 1 => number(r, out),
        2 | 3 => string(r, out),
        4 => out.push_str(r.pick(&["true", "false", "null"])),
        5 | 6 => {
            out.push('[');
            for i in 0..r.below(4) {
                out.push_str(if i > 0 { "," } else { "" });
                value(r, depth + 1, out);
            }
            out.push(']');
        }
        _ => {
            out.push('{');
            for i in 0..r.below(4) {
                out.push_str(if i > 0 { ", " } else { "" });
                string(r, out);
                out.push_str(r.pick(&[":", " : ", ":\n\t"]));
                value(r, depth + 1, out);
            }
            out.push('}');
        }
    }
}

fn mutate(r: &mut Random, bytes: &mut Vec<u8>) {
    let alphabet = b"{}[]\",:\\u0de-+.1 tnfaNI\n\x00\xc3\xa9\xed\xff";
    for _ in 0..1 + r.below(2) {
        if bytes.is_empty() {
            return;
        }
        let at = r.below(bytes.len());
        match r.below(3) {
            0 => bytes[at] = alphabet[r.below(alphabet.len())],
            1 => bytes.insert(at, alphabet[r.below(alphabet.len())]),
            _ => drop(bytes.remove(at)),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

#[test]
#[ignore = "needs the Python gateway"]
fn parser_and_output_agree_with_python() {
    let mut r = Random(0x9e37_79b9_7f4a_7c15);
    let cases: Vec<Vec<u8>> = (0..CASES)
        .map(|i| {
            let mut text = String::new();
            value(&mut r, 0, &mut text);
            let mut bytes = text.into_bytes();
            if i % 2 == 1 {
                mutate(&mut r, &mut bytes);
            }
            bytes
        })
        .collect();

    let mut python = Command::new("python3")
        .args(["-c", PYTHON])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("python3");
    let mut input = python.stdin.take().expect("stdin");
    let lines: String = cases.iter().map(|case| hex(case) + "\n").collect();
    let writer = std::thread::spawn(move || input.write_all(lines.as_bytes()));
    let output = python.wait_with_output().expect("python output");
    writer.join().expect("writer").expect("write");
    assert!(output.status.success());

    let answers = String::from_utf8(output.stdout).expect("hex");
    assert_eq!(answers.lines().count(), CASES);
    let mut accepted = 0;
    for (case, want) in cases.iter().zip(answers.lines()) {
        let got = JsonText::client(Bytes::copy_from_slice(case)).map_or("-".to_owned(), |text| {
            accepted += 1;
            let value = text.value();
            hex(STYLES.map(|style| py_dumps(&value, style).expect("dump")).join("\n").as_bytes())
        });
        assert_eq!(got, want, "{:?}", String::from_utf8_lossy(case));
    }
    println!("{CASES} texts, {accepted} accepted by both");
    assert!(accepted > CASES / 2 && accepted < CASES);
}

/// One line per error: dialect, kind, status, code, type and Retry-After.
const RENDER: &str = r#"
import json
from types import SimpleNamespace
from forgebench_gateway import gemini_formats
from forgebench_gateway.gateway_core.errors import GatewayError, LimitExceeded, NativeHTTPError, UnusableReply
from forgebench_gateway.standalone_http import refusal_body
from forgebench_gateway.standalone_response import ToolRefusal, error_response

def request(messages):
    path = "/v1/messages" if messages else "/v1/chat/completions"
    return SimpleNamespace(scope={"type": "http", "path": path, "route": SimpleNamespace(path=path)}, headers={})

def show(body, status, headers=()):
    print(json.dumps([status, body, {k: v for k, v in dict(headers).items() if k in ("retry-after", "x-should-retry")}]))

def local(status, code=None):
    for messages in (False, True):
        show(refusal_body(request(messages), status, "Text", code=code) | {"detail": "Text"}, status)
    show(gemini_formats.error_body(status, "Text"), status)

def raised(error):
    for messages in (False, True):
        reply = error_response(request(messages), error)
        show(json.loads(reply.body), reply.status_code, reply.headers)

for status in (400, 401, 403, 404, 413, 422, 500, 503):
    local(status, "invalid_api_key" if status == 401 else None)
raised(GatewayError(400, "Text"))
raised(LimitExceeded("Text", code="budget_exceeded"))
raised(GatewayError(403, "Text"))
raised(GatewayError(503, "Text"))
raised(NativeHTTPError(429, "Text", headers={"retry-after": "7"}, fields={"code": "c", "type": "t"}))
raised(NativeHTTPError(500, "Text", headers={}, fields={}))
raised(GatewayError(None, "Text"))
raised(UnusableReply("Text"))
for messages in (False, True):
    reply = ToolRefusal(messages=messages)
    show(json.loads(reply.body), reply.status_code, reply.headers)
"#;

#[test]
#[ignore = "needs the Python gateway"]
fn error_bodies_agree_with_python() {
    use gw_types::{Dialect, ErrorKind, GatewayError, TOOL_RESPONSE_BLOCKED, render};
    const BOTH: &[Dialect] = &[Dialect::OpenAi, Dialect::Anthropic];
    const ALL: &[Dialect] = &[Dialect::OpenAi, Dialect::Anthropic, Dialect::Google];

    let mut cases = Vec::new();
    for status in [400, 401, 403, 404, 413, 422, 500, 503] {
        let mut error = GatewayError::local(ErrorKind::Request, status, "Text");
        error.code = (status == 401).then(|| "invalid_api_key".into());
        cases.push((error, ALL));
    }
    cases.push((GatewayError::unsupported("Text"), BOTH));
    cases.push((GatewayError::limit("budget_exceeded", "Text"), BOTH));
    cases.push((GatewayError::local(ErrorKind::Limit, 403, "Text"), BOTH));
    cases.push((GatewayError::unavailable("Text"), BOTH));
    let mut full = GatewayError::provider(429, "Text");
    full.code = Some("c".into());
    full.provider_type = Some("t".into());
    full.retry_after = Some("7".into());
    cases.push((full, BOTH));
    cases.push((GatewayError::provider(500, "Text"), BOTH));
    cases.push((GatewayError::transport("Text"), BOTH));
    cases.push((GatewayError::reply_rejected("Text"), BOTH));
    let mut blocked = GatewayError::reply_rejected("Tool response not permitted");
    blocked.code = Some(TOOL_RESPONSE_BLOCKED.into());
    cases.push((blocked, BOTH));

    let output = Command::new("python3").args(["-c", RENDER]).output().expect("python3");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let answers = String::from_utf8(output.stdout).expect("text");
    let mut answers = answers.lines();
    let mut count = 0;
    for (error, dialects) in &cases {
        for dialect in *dialects {
            let got = render(error, *dialect);
            let headers: serde_json::Map<String, serde_json::Value> =
                got.headers.iter().map(|(k, v)| ((*k).to_owned(), v.as_str().into())).collect();
            let body: serde_json::Value = serde_json::from_slice(&got.body).expect("JSON");
            let mut want: serde_json::Value =
                serde_json::from_str(answers.next().expect("a line per case")).expect("JSON");
            // On Messages, Python fills in the types that a failed call doesn't name. We don't.
            let failed = matches!(
                error.kind,
                ErrorKind::Provider | ErrorKind::Transport | ErrorKind::ReplyRejected
            );
            if failed && *dialect == Dialect::Anthropic {
                for (place, ours) in [("/1", &body), ("/1/error", &body["error"])] {
                    let filled = want.pointer_mut(place).and_then(|place| place.as_object_mut());
                    if ours.get("type").is_none() {
                        filled.expect("an object").remove("type");
                    }
                }
            }
            assert_eq!(
                serde_json::json!([got.status, body, headers]),
                want,
                "{error:?} {dialect:?}"
            );
            count += 1;
        }
    }
    assert_eq!(answers.next(), None);
    println!("{count} error bodies equal");
}
