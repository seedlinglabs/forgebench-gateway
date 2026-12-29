//! Runs one call per input line and prints what happened, for tools/differential.py.
//!
//! A stream is read as given, whole, in single bytes and at random cuts. The results must agree.

use gw_prov_claude_chat::{AnthropicChat, VertexChat};
use gw_types as t;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

struct Fixed;
impl t::Clock for Fixed {
    fn mono(&self) -> Duration {
        Duration::ZERO
    }
    fn wall(&self) -> f64 {
        1_700_000_000.5
    }
}

fn bytes(hex: &Value) -> Vec<u8> {
    let hex = hex.as_str().unwrap().as_bytes();
    hex.chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect()
}

fn error(e: &t::GatewayError) -> Value {
    json!({
        "status": e.status, "message": e.message,
        "rejected": e.kind == t::ErrorKind::ReplyRejected, "proof": proof(&e.proof),
    })
}

fn proof(p: &t::Proof) -> Value {
    match p {
        t::Proof::Final(u) => json!([u.prompt, u.completion]),
        t::Proof::Unsent => json!("unsent"),
        _ => json!("unknown"),
    }
}

fn read(reply: Box<dyn t::ReplyReader>, head: &t::ReplyHead, chunks: &[&[u8]]) -> Value {
    let (mut stage, mut out) = (reply.stream(head), Vec::new());
    let mut result = chunks.iter().try_for_each(|chunk| stage.feed(chunk, &mut out)).err();
    let mut end = Value::Null;
    if result.is_none() {
        match stage.finish(&mut out) {
            Ok(o) => end = json!([format!("{:?}", o.state).to_lowercase(), proof(&o.proof)]),
            Err(e) => result = Some(e),
        }
    }
    json!({ "out": String::from_utf8(out).unwrap(), "end": end, "error": result.as_ref().map(error) })
}

fn main() {
    let vertex = VertexChat::new(Arc::new(Fixed), None);
    let anthropic = AnthropicChat::new(Arc::new(Fixed));
    let mut seed = 1u64;
    let stdout = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let text = |name: &str| case[name].as_str().unwrap().to_owned();
        let on_vertex = case["family"] == "vertex";
        if case["options"] == true {
            use t::Translator;
            let model = text("model");
            let all = if on_vertex {
                vertex.chat_options(&model)
            } else {
                anthropic.chat_options(&model)
            };
            writeln!(stdout.lock(), "{}", json!(all)).unwrap();
            continue;
        }
        let answer = (|| {
            let body = match t::JsonText::client(text("body").into()) {
                Ok(body) => body,
                Err(e) => return json!({ "unparsed": e.to_string() }),
            };
            let req = t::ApiRequest {
                op: t::Operation::Chat,
                alias: body
                    .member_value("model")
                    .and_then(|m| Some(m.as_str()?.into()))
                    .unwrap_or("".into()),
                stream: body.member_value("stream").and_then(|s| s.as_bool()).unwrap_or(false),
                text: body,
                upload: None,
                headers: Vec::new(),
            };
            let target = t::Target {
                family: t::Family(if on_vertex { "vertex" } else { "anthropic" }),
                model: text("model"),
                key: t::Secret::new(&text("key")),
                destination: if on_vertex {
                    t::Destination::Vertex { project: text("project"), location: text("location") }
                } else {
                    t::Destination::Fixed
                },
                timeout: Duration::from_secs(9),
                replicas: Vec::new(),
            };
            let prepare = || {
                if on_vertex {
                    vertex.prepare(&req, &target)
                } else {
                    anthropic.prepare(&req, &target)
                }
            };
            use t::Translator;
            let prepared = match prepare() {
                Ok(p) => p,
                Err(e) => return json!({ "refused": error(&e) }),
            };
            let c = &prepared.call;
            let head = t::ReplyHead { status: 200, headers: Vec::new() };
            let reply = if req.stream {
                let chunks: Vec<Vec<u8>> =
                    case["chunks"].as_array().unwrap().iter().map(bytes).collect();
                let whole = chunks.concat();
                let first =
                    read(prepared.reply, &head, &chunks.iter().map(|c| &**c).collect::<Vec<_>>());
                let mut cuts: Vec<Vec<&[u8]>> = vec![vec![&whole], whole.chunks(1).collect()];
                for _ in 0..3 {
                    let mut rest = &*whole;
                    let mut parts = Vec::new();
                    while !rest.is_empty() {
                        seed = seed
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1_442_695_040_888_963_407);
                        let (a, b) =
                            rest.split_at((1 + (seed >> 33) as usize % 90).min(rest.len()));
                        parts.push(a);
                        rest = b;
                    }
                    cuts.push(parts);
                }
                for cut in cuts {
                    let again = read(prepare().unwrap().reply, &head, &cut);
                    assert_eq!(first, again, "a cut changed the result of {case}");
                }
                first
            } else {
                match prepared.reply.buffered(&head, bytes(&case["reply"]).into()) {
                    Ok(r) => json!({
                        "body": String::from_utf8(r.body.to_vec()).unwrap(),
                        "end": [format!("{:?}", r.outcome.state).to_lowercase(), proof(&r.outcome.proof)],
                    }),
                    Err(e) => json!({ "error": error(&e) }),
                }
            };
            json!({
                "url": prepared.out.url,
                "headers": prepared.out.headers.iter().map(|(n, v)| json!([n, v])).collect::<Vec<_>>(),
                "sent": String::from_utf8(prepared.out.body.to_bytes().to_vec()).unwrap(),
                "call": [
                    c.prompt_tokens, c.completion_tokens, c.bound.text, c.bound.unbounded,
                    c.bound.has_media, c.bound.cache_writes, c.requested_output, c.stream,
                ],
                "reply": reply,
            })
        })();
        writeln!(stdout.lock(), "{answer}").unwrap();
    }
}
