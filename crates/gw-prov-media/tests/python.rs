//! Compares every step with the Python gateway: upload, refusal, size, provider request, reply.
//!
//! `oracle.py` writes the cases when PYTHONPATH points at the Python source. MEDIA_CASES and
//! MEDIA_SEED choose how many and which. Without Python there is nothing to compare.
#![allow(clippy::unwrap_used)]

use base64::Engine;
use bytes::Bytes;
use gw_prov_media::{PAIRS, Settings, quantity, register, upload};
use gw_types::{
    ApiRequest, AuthStyle, Destination, Dialect, ErrorKind, Family, GatewayError, JsonText,
    Operation, Proof, Registry, ReplyHead, Secret, Sent, State, Target, Upload, Value, render,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::Command;
use std::time::Duration;

fn text<'a>(case: &'a Value, name: &str) -> &'a str {
    case.get(name).and_then(Value::as_str).unwrap()
}

fn number(case: &Value, name: &str) -> u64 {
    case.get(name).and_then(Value::as_u64).unwrap()
}

fn yes(case: &Value, name: &str) -> bool {
    case.get(name).and_then(Value::as_bool).unwrap()
}

fn bytes(text: &str) -> Vec<u8> {
    base64::prelude::BASE64_STANDARD.decode(text).unwrap()
}

fn list(value: &Value) -> Vec<&Value> {
    value.as_array().unwrap().iter().collect()
}

/// Same members in the same order, and numbers of the same kind and value.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => {
            let digits = |n: &str| if n == "-0" { "0".to_owned() } else { n.to_owned() };
            a.is_int() == b.is_int()
                && if a.is_int() {
                    digits(a.as_str()) == digits(b.as_str())
                } else {
                    a.as_f64().to_bits() == b.as_f64().to_bits()
                }
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.0 == b.0 && same(&a.1, &b.1))
        }
        (a, b) => a == b,
    }
}

fn same_json(ours: &[u8], theirs: &[u8]) -> bool {
    let parse = |b: &[u8]| JsonText::client(Bytes::copy_from_slice(b)).unwrap().value();
    same(&parse(ours), &parse(theirs))
}

fn auth(style: AuthStyle, key: &str) -> (String, String) {
    let (name, value) = match style {
        AuthStyle::Bearer => ("authorization", format!("Bearer {key}")),
        AuthStyle::XiApiKey => ("xi-api-key", key.to_owned()),
        AuthStyle::DeepgramToken => ("authorization", format!("Token {key}")),
        _ => panic!("no media provider uses {style:?}"),
    };
    (name.to_owned(), value)
}

enum Step {
    Same,
    /// The provider's reply is JSON for Python but not for `gw-json`. Both refused it, or not.
    OddReply(bool),
    /// Python passes on an audio type that isn't one. We send `application/octet-stream`.
    BadType,
}

fn refusal(error: &GatewayError, python: &Value) -> Result<(), String> {
    let want = list(python);
    let status = want[0].as_u64().unwrap();
    let message = want[1].as_str().unwrap();
    if u64::from(error.http_status()) == status && error.message == message {
        return Ok(());
    }
    Err(format!("Python refused with {status} {message}, we with {error}"))
}

fn check(case: &Value, table: &Registry, op: Operation) -> Result<Step, String> {
    let python = case.get("python").unwrap();
    let pad = vec![b'x'; usize::try_from(number(case, "pad")).unwrap()];
    let mut raw = bytes(text(case, "body"));
    if !pad.is_empty() {
        let at = raw.windows(5).position(|w| w == b"@PAD@").unwrap();
        raw.splice(at..at + 5, pad.iter().copied());
    }
    let raw = Bytes::from(raw);
    let kind = text(case, "content_type").as_bytes();
    let form: Option<Result<Upload, GatewayError>> = match op {
        Operation::ImageEdits => Some(upload::images(kind, &raw)),
        Operation::Transcriptions | Operation::Translations => {
            let limit = usize::try_from(number(case, "max_bytes")).unwrap();
            Some(upload::audio(kind, &raw, limit))
        }
        _ => None,
    };
    // What the pipeline does between the upload and the translator.
    let read = || -> Result<ApiRequest, GatewayError> {
        let model = || GatewayError::request("Expected a model");
        let (parsed, form, alias) = match form {
            Some(form) => {
                let form = form?;
                let alias = upload::alias(&form).ok_or_else(model)?.to_owned();
                (JsonText::client(Bytes::from_static(b"{}")).unwrap(), Some(form), alias)
            }
            None => {
                let parsed = JsonText::client(raw.clone())
                    .map_err(|_| GatewayError::request("Expected JSON"))?;
                let alias = parsed.member_value("model").ok_or_else(model)?;
                let alias = alias.as_str().ok_or_else(model)?.to_owned();
                (parsed, None, alias)
            }
        };
        Ok(ApiRequest {
            op,
            alias: alias.into(),
            stream: false,
            text: parsed,
            upload: form,
            headers: Vec::new(),
        })
    };
    let request = match (read(), python.get("upload")) {
        (Ok(request), None) => request,
        (Err(error), Some(want)) => {
            assert_eq!((error.kind, error.proof), (ErrorKind::Request, Proof::Unsent));
            return refusal(&error, want).map(|()| Step::Same);
        }
        (Err(error), None) => return Err(format!("only we refused the upload: {error}")),
        (Ok(_), Some(want)) => return Err(format!("only Python refused the upload: {want:?}")),
    };

    let family = PAIRS.iter().find(|(f, _)| *f == text(case, "family")).unwrap().0;
    let target = Target {
        family: Family(family),
        model: text(case, "model").to_owned(),
        key: Secret::new(text(case, "key")),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(5),
        replicas: Vec::new(),
    };
    let limit = number(case, "max_seconds");
    let units = quantity(&request, limit);
    if let Some(want) = python.get("units") {
        let units = units.as_ref().map_err(|e| format!("Python sized it, we said {e}"))?;
        let got = format!("{:?} {}", units.kind, units.exact);
        let want: Vec<_> = list(want).iter().map(|v| v.as_str().unwrap()).collect();
        let name = match want[0] {
            "images" => "Images",
            "characters" => "Characters",
            "audio_seconds" => "AudioSeconds",
            other => other,
        };
        // Counts above 64 bits are refused right after.
        if got != format!("{name} {}", want[1]) && units.count != u64::MAX {
            return Err(format!("sizes differ: {got}, Python {want:?}"));
        }
    }
    let prepared = table.get(Family(family), op).unwrap().prepare(&request, &target);
    let sent = python.get("sent");
    let prepared = match (prepared, sent) {
        (Ok(prepared), Some(_)) => prepared,
        (Err(error), None) => {
            assert_eq!(
                (error.kind, error.sent, error.proof),
                (ErrorKind::Unsupported, Sent::No, Proof::Unsent)
            );
            assert!(error.message.is_ascii(), "a message quotes the client: {error}");
            return refusal(&error, python.get("error").unwrap()).map(|()| Step::Same);
        }
        (Err(error), Some(_)) => return Err(format!("only we refused: {error}")),
        (Ok(_), None) => return Err(format!("only Python refused: {:?}", python.get("error"))),
    };
    let sent = sent.unwrap();
    if prepared.out.url != text(sent, "url") {
        return Err(format!("URL {} for {}", prepared.out.url, text(sent, "url")));
    }
    let mut headers: BTreeMap<String, String> =
        prepared.out.headers.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect();
    let mut body = prepared.out.body.to_bytes().to_vec();
    if let Some(boundary) = headers.get("content-type").unwrap().split("boundary=").nth(1) {
        let boundary = boundary.to_owned();
        body = replace(&body, boundary.as_bytes(), b"BOUNDARY");
        headers.insert("content-type".into(), "multipart/form-data; boundary=BOUNDARY".into());
    }
    headers.extend([auth(prepared.out.auth, target.key.expose())]);
    let want: BTreeMap<String, String> = sent
        .get("headers")
        .and_then(Value::as_object)
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect();
    if headers != want {
        return Err(format!("headers {headers:?} for {want:?}"));
    }
    let mut want = bytes(text(sent, "body"));
    if !pad.is_empty() {
        want = replace(&want, b"@PAD@", &pad);
    }
    let json = headers.get("content-type").is_some_and(|m| m == "application/json");
    if !(body == want || json && same_json(&body, &want)) {
        return Err("provider bodies differ".into());
    }
    if yes(case, "metered") {
        let units = units.unwrap();
        assert_eq!(prepared.call.units, Some((units.kind, units.count)));
    }

    let provider = list(case.get("provider").unwrap());
    let head = ReplyHead {
        status: u16::try_from(provider[0].as_u64().unwrap()).unwrap(),
        headers: list(provider[1])
            .into_iter()
            .map(|pair| {
                let pair = list(pair);
                (pair[0].as_str().unwrap().to_owned(), pair[1].as_str().unwrap().to_owned())
            })
            .collect(),
    };
    let reply = prepared.reply.buffered(&head, bytes(provider[2].as_str().unwrap()).into());
    let good = python.get("reply");
    if yes(case, "odd_reply") && op != Operation::Speech {
        let error = reply.err().ok_or("we took a reply that isn't strict JSON")?;
        assert_eq!((error.http_status(), error.proof), (502, Proof::Unknown));
        return Ok(Step::OddReply(good.is_none()));
    }
    match (reply, good) {
        (Ok(reply), Some(want)) => {
            let want = list(want);
            let body = bytes(want[2].as_str().unwrap());
            let mime = want[1].as_str().unwrap();
            let same_body = reply.body == body
                || reply.mime == "application/json"
                    && op != Operation::Speech
                    && same_json(&reply.body, &body);
            let name = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
            let bad_type = op == Operation::Speech
                && mime
                    .strip_prefix("audio/")
                    .is_some_and(|s| s.is_empty() || !s.chars().all(name))
                && reply.mime == "application/octet-stream";
            let same_type = reply.mime == mime || bad_type;
            if Some(u64::from(reply.status)) != want[0].as_u64() || !same_type || !same_body {
                return Err(format!(
                    "replies differ: {} {} {}\n   Python: {} {mime} {}",
                    reply.status,
                    reply.mime,
                    String::from_utf8_lossy(&reply.body),
                    head.status,
                    String::from_utf8_lossy(&body)
                ));
            }
            assert_eq!(reply.outcome.state, State::Complete);
            if let Some(outcome) = python.get("outcome") {
                let exact = list(outcome)[2].as_str().map(str::to_owned);
                let ours = match reply.outcome.proof {
                    Proof::FinalUnits(n) => Some(n.to_string()),
                    _ => None,
                };
                if ours != exact {
                    return Err(format!("proof {ours:?} for {exact:?}"));
                }
            }
            Ok(if bad_type { Step::BadType } else { Step::Same })
        }
        (Err(error), None) => {
            assert_eq!((error.sent, error.proof), (Sent::Maybe, Proof::Unknown));
            let want = python.get("error").unwrap();
            refusal(&error, want)?;
            let retry = !render(&error, Dialect::OpenAi).headers.is_empty();
            if retry == list(want)[2].as_object().unwrap().is_empty() {
                return Err(format!("headers of the error differ: {want:?}"));
            }
            Ok(Step::Same)
        }
        (Ok(reply), None) => Err(format!(
            "only Python refused the reply: {:?}\n   {}",
            python.get("error"),
            String::from_utf8_lossy(&reply.body)
        )),
        (Err(error), Some(_)) => Err(format!("only we refused the reply: {error}")),
    }
}

fn replace(text: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    for hit in memchr::memmem::find_iter(text, from) {
        out.extend_from_slice(&text[at..hit]);
        out.extend_from_slice(to);
        at = hit + from.len();
    }
    out.extend_from_slice(&text[at..]);
    out
}

#[test]
fn like_python() {
    if std::env::var_os("PYTHONPATH").is_none() {
        println!("PYTHONPATH is not set: nothing compared");
        return;
    }
    let env = |name: &str, default: &str| {
        std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_owned())
    };
    let file = std::env::temp_dir().join(format!("gw-media-{}.jsonl", std::process::id()));
    let status = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/oracle.py"))
        .arg(&file)
        .args([env("MEDIA_SEED", "1"), env("MEDIA_CASES", "2000")])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let (mut total, mut sent, mut odd, mut wrong) = (0, 0, [0, 0], Vec::new());
    let mut types = 0;
    for line in BufReader::new(std::fs::File::open(&file).unwrap()).lines() {
        let case = JsonText::client(line.unwrap().into()).unwrap().value();
        let settings = Settings {
            max_audio_seconds: number(&case, "max_seconds"),
            metered: yes(&case, "metered"),
        };
        let mut table = Registry::new();
        assert!(register(&mut table, settings));
        let op = match text(&case, "op") {
            "image_generations" => Operation::ImageGenerations,
            "image_edits" => Operation::ImageEdits,
            "speech" => Operation::Speech,
            "translations" => Operation::Translations,
            _ => Operation::Transcriptions,
        };
        total += 1;
        sent += usize::from(case.get("python").unwrap().get("sent").is_some());
        match check(&case, &table, op) {
            Ok(Step::Same) => {}
            Ok(Step::BadType) => types += 1,
            Ok(Step::OddReply(both)) => odd[usize::from(both)] += 1,
            Err(what) => {
                let body = String::from_utf8_lossy(&bytes(text(&case, "body")))
                    .chars()
                    .take(700)
                    .collect::<String>();
                wrong.push(format!("{} {op:?}: {what}\n   {body:?}", text(&case, "family")));
            }
        }
    }
    std::fs::remove_file(&file).unwrap();
    println!(
        "{total} cases, {sent} sent to a provider, {} differ. Replies outside strict JSON: {} \
         refused by both, {} only by us. Audio types that aren't one: {types}",
        wrong.len(),
        odd[1],
        odd[0]
    );
    for what in wrong.iter().take(12) {
        println!("- {what}");
    }
    assert!(wrong.is_empty());
}
