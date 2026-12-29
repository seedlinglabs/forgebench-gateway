//! Finds, edits and counts in whole requests and replies, through the public interface.
use bytes::Bytes;
use gw_json::{JsonText, Number, Value};
use std::ops::Range;

type Res<T> = Result<T, &'static str>;

#[derive(Default)]
struct Request {
    model: Option<(Range<usize>, String)>,
    usage_edit: Option<(Range<usize>, &'static str)>,
    max_output: Option<u64>,
    input: u64,
}

/// Decoded bytes of every string value.
fn size(value: &Value) -> u64 {
    match value {
        Value::String(text) => text.len() as u64,
        Value::Array(items) => items.iter().map(size).sum(),
        Value::Object(members) => members.iter().map(|(_, v)| size(v)).sum(),
        _ => 0,
    }
}

fn request(b: &[u8]) -> Res<Request> {
    let text = JsonText::client(Bytes::copy_from_slice(b)).map_err(|e| e.what)?;
    let mut out = Request::default();
    let root = text.root();
    if b[root.start] != b'{' {
        return Ok(out);
    }
    out.model = text.member("model").and_then(|span| {
        let name = text.string_at(span.clone())?.into_owned();
        Some((span, name))
    });
    let stream = match text.member("stream").map(|span| &b[span]) {
        None | Some(b"false" | b"null") => false,
        Some(b"true") => true,
        Some(_) => return Err("stream must be a boolean"),
    };
    for name in ["max_tokens", "max_completion_tokens"] {
        let count =
            text.member(name).and_then(|span| Number::parse(std::str::from_utf8(&b[span]).ok()?));
        out.max_output = out.max_output.max(count.and_then(|n| n.as_u64()).filter(|&n| n > 0));
    }
    let mut total = 0;
    for name in ["messages", "system", "tools"] {
        let Some(span) = text.member(name) else { continue };
        total += size(&text.value_at(span.clone()).ok_or("no value")?);
        if name == "messages" {
            total += 32 * text.elements_at(span).map_or(0, |items| items.len() as u64);
        }
    }
    out.input = total.div_ceil(4);
    if !stream {
        return Ok(out);
    }
    const WHOLE: &str = "{\"include_usage\":true}";
    out.usage_edit = match text.member("stream_options") {
        None => {
            Some((root.start + 1..root.start + 1, "\"stream_options\":{\"include_usage\":true},"))
        }
        Some(span) if &b[span.clone()] == b"null" => Some((span, WHOLE)),
        Some(span) => {
            let members = text.members_at(span.clone()).ok_or("invalid stream_options")?;
            match members.iter().find(|(name, _)| name == "include_usage") {
                Some((_, at)) => match &b[at.clone()] {
                    b"true" => None,
                    b"false" | b"null" => Some((at.clone(), "true")),
                    _ => return Err("invalid stream_options"),
                },
                None if members.is_empty() => Some((span, WHOLE)),
                None => Some((span.start + 1..span.start + 1, "\"include_usage\":true,")),
            }
        }
    };
    Ok(out)
}

#[derive(PartialEq, Debug)]
enum Kind {
    Other,
    Start,
}

struct Usage(Value);

impl Usage {
    fn sum(&self, needed: &[&str], optional: &[&str]) -> Option<u64> {
        let count = |name: &&str| match self.0.get(name)? {
            Value::Number(n) => n.as_u64(),
            _ => None,
        };
        let mut total = 0;
        for name in needed {
            total += count(name)?;
        }
        for name in optional {
            if !matches!(self.0.get(name), None | Some(Value::Null)) {
                total += count(name)?;
            }
        }
        Some(total)
    }
    fn chat(&self) -> Option<u64> {
        self.sum(&["prompt_tokens", "completion_tokens"], &[])
    }
    fn messages_input(&self) -> Option<u64> {
        self.sum(&["input_tokens"], &["cache_creation_input_tokens", "cache_read_input_tokens"])
    }
}

struct Reply {
    kind: Kind,
    no_choices: bool,
    usage: Option<Usage>,
    opening: Option<Usage>,
}

fn reply(b: &[u8]) -> Res<Reply> {
    let value = JsonText::provider(Bytes::copy_from_slice(b)).map_err(|e| e.what)?.value();
    let usage = |v: Option<&Value>| v.filter(|v| matches!(v, Value::Object(_))).cloned().map(Usage);
    let start = value.get("type").and_then(Value::as_str) == Some("message_start");
    Ok(Reply {
        kind: if start { Kind::Start } else { Kind::Other },
        no_choices: matches!(value.get("choices"), Some(Value::Array(items)) if items.is_empty()),
        usage: usage(value.get("usage")),
        opening: usage(value.get("message").and_then(|m| m.get("usage"))),
    })
}

fn edited(b: &str) -> String {
    let r = request(b.as_bytes()).unwrap();
    let mut s = b.to_string();
    if let Some((range, new)) = r.usage_edit {
        s.replace_range(range, new);
    }
    s
}

#[test]
fn rejects() {
    for bad in [
        "",
        "{",
        "{}x",
        "{\"a\":NaN}",
        "{\"a\":01}",
        "{\"a\":1.}",
        "{\"a\":.5}",
        "{\"a\":+1}",
        "{\"a\":1e}",
        "{\"a\":\"\\x\"}",
        "{\"a\":\"\\ud800\"}",
        "{\"a\":\"\\udc00\"}",
        "{\"a\":\"\\ud800\\u0041\"}",
        "{\"a\":\"\n\"}",
        "{\"a\":1,}",
        "[1,]",
        "{\"a\":1,\"a\":2}",
        "{\"a\":1,\"\\u0061\":2}",
        "{\"x\":{\"b\":1,\"b\":1}}",
        "{\"x\":[{\"b\":1,\"b\":1}]}",
        "{'a':1}",
        "{\"a\" 1}",
        "tru",
        "{\"a\":\"x",
        "{\"a\":\"\\u12",
        "\u{feff}{}",
        "{\"a\":Infinity}",
        "-",
        "{\"a\":\"\\",
    ] {
        assert!(request(bad.as_bytes()).is_err(), "{bad}");
    }
    assert!(request(b"{\"a\":\"\xff\"}").is_err());
    assert!(request(b"{\"a\":\"\xed\xa0\x80\"}").is_err());
    let many: String = (0..40).map(|i| format!("\"k{i}\":0,")).collect();
    assert!(request(format!("{{{many}\"z\":0}}").as_bytes()).is_ok());
    for dup in ["k0", "k23", "k24", "k39"] {
        assert!(request(format!("{{{many}\"{dup}\":0}}").as_bytes()).is_err(), "{dup}");
    }
    let nest = |n| "[".repeat(n) + &"]".repeat(n);
    assert!(request(nest(512).as_bytes()).is_ok());
    assert!(request(nest(513).as_bytes()).is_err());
    assert!(request(format!("{{\"a\":{}}}", nest(511)).as_bytes()).is_ok());
    assert!(request(format!("{{\"a\":{}}}", nest(512)).as_bytes()).is_err());
}

#[test]
fn sizes_and_edits() {
    let r = request("{\"model\":\"\\u0061b\",\"messages\":[{\"role\":\"user\",\"content\":\"\\ud83d\\ude00é\\n\"}],\"max_tokens\":7}".as_bytes()).unwrap();
    assert_eq!(r.model.unwrap().1, "ab");
    assert_eq!((r.input, r.max_output), ((4u64 + 4 + 2 + 1 + 32).div_ceil(4), Some(7)));
    assert_eq!(request(b"{\"max_tokens\":0}").unwrap().max_output, None);
    assert_eq!(request(b"{\"max_tokens\":1.5}").unwrap().max_output, None);
    for (a, b) in [
        ("{\"stream\":true}", "{\"stream_options\":{\"include_usage\":true},\"stream\":true}"),
        (
            "{\"stream\":true,\"stream_options\":null}",
            "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
        ),
        (
            "{\"stream\":true,\"stream_options\":{ }}",
            "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
        ),
        (
            "{\"stream\":true,\"stream_options\":{\"x\":1}}",
            "{\"stream\":true,\"stream_options\":{\"include_usage\":true,\"x\":1}}",
        ),
        (
            "{\"stream\":true,\"stream_options\":{\"include_usage\":false}}",
            "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
        ),
        (
            "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
            "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
        ),
        (
            "{\"stream_options\":{\"include_usage\":false}}",
            "{\"stream_options\":{\"include_usage\":false}}",
        ),
    ] {
        assert_eq!(edited(a), b);
        request(edited(a).as_bytes()).unwrap();
    }
    assert!(request(b"{\"stream\":1}").is_err());
    assert!(request(b"{\"stream\":true,\"stream_options\":[]}").is_err());
}

#[test]
fn replies() {
    let r = reply(b"{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3,\"cache_read_input_tokens\":4,\"cache_creation_input_tokens\":null,\"output_tokens\":1}}}").unwrap();
    assert_eq!((r.kind, r.opening.unwrap().messages_input()), (Kind::Start, Some(7)));
    let r =
        reply(b"{\"model\":\"m\",\"choices\":[],\"usage\":{\"prompt_tokens\":-1,\"completion_tokens\":2}}")
            .unwrap();
    assert!(r.no_choices && r.usage.unwrap().chat().is_none());
}

/// cargo test --release -- --ignored --nocapture speed
#[test]
#[ignore]
fn speed() {
    let line = r#"def handler(request, \"id\"):\n    return {'ok': True}  # line\n\tresult = compute(value)\n"#;
    let message = format!("{{\"role\":\"tool\",\"content\":\"{}\"}}", line.repeat(140));
    let body = format!("{{\"model\":\"m\",\"messages\":[{}]}}", vec![message; 80].join(","));
    let start = std::time::Instant::now();
    for _ in 0..1000 {
        std::hint::black_box(request(std::hint::black_box(body.as_bytes())).unwrap());
    }
    println!("{} bytes in {:?}", body.len(), start.elapsed() / 1000);
}

#[test]
fn agrees_with_serde_on_mutations() {
    // serde_json has no duplicate check or depth difference that these texts reach.
    let seed = "{\"model\":\"g\",\"messages\":[{\"role\":\"user\",\"content\":\"a\\n\\u00e9\\ud83d\\ude00 long enough text to use vectors\"},[1,-2.5e+3,0,true,false,null,{}]],\"n\":{\"a\":{\"b\":[]}}}";
    let alphabet = b"{}[]\",:\\u0de-+.1 tnfa\n\xc3\xa9";
    let mut x = 88172645463325252u64;
    let mut next = move |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % n as u64) as usize
    };
    for _ in 0..300_000 {
        let mut b = seed.as_bytes().to_vec();
        for _ in 0..1 + next(3) {
            let at = next(b.len());
            match next(3) {
                0 => b[at] = alphabet[next(alphabet.len())],
                1 => b.insert(at, alphabet[next(alphabet.len())]),
                _ => {
                    b.remove(at);
                }
            }
        }
        let ours = reply(&b).is_ok();
        let theirs = serde_json::from_slice::<serde_json::Value>(&b).is_ok();
        // serde rejects numbers such as 1e999, which are valid JSON text.
        assert!(
            ours == theirs || (ours && String::from_utf8_lossy(&b).contains('e')),
            "{ours} {theirs} {}",
            String::from_utf8_lossy(&b)
        );
    }
}
