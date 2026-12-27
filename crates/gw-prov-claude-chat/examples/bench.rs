//! Time of one request at two sizes and of one stream event. tools/bench.py runs Python on the
//! same input. The numbers are only indicative on a shared machine.

use gw_prov_claude_chat::{AnthropicChat, VertexChat};
use gw_types as t;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};
use t::Translator;

/// Every message is different, because Python remembers the size of repeated texts.
fn body(size: usize) -> String {
    let line = "The quick brown fox — \\\"jumps\\\" over the lazy dog.\\n".repeat(40);
    let mut out = String::from("{\"model\":\"m\",\"stream\":true,\"messages\":[");
    let mut n = 0;
    while out.len() < size {
        n += 1;
        let text = format!("{n} {line}");
        out += &format!(
            "{{\"role\":\"user\",\"content\":\"{text}\"}},{{\"role\":\"assistant\",\"content\":\"{text}\"}},"
        );
    }
    out + "{\"role\":\"user\",\"content\":\"Go on\"}]}"
}

fn best(mut run: impl FnMut()) -> f64 {
    let mut best = f64::MAX;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        let from = Instant::now();
        run();
        best = best.min(from.elapsed().as_secs_f64() * 1e6);
    }
    best
}

fn main() {
    let clock = Arc::new(t::SystemClock::new());
    let anthropic = AnthropicChat::new(clock.clone());
    let vertex = VertexChat::new(clock, None);
    let open = "meta/llama-3.3-70b-instruct-maas";
    let all: [(&str, &str, &dyn Translator); 3] = [
        ("anthropic", "claude-sonnet-4-5", &anthropic),
        ("vertex", "claude-sonnet-4-6", &vertex),
        ("vertex", open, &vertex),
    ];
    for (family, model, translator) in all {
        let destination = if family == "vertex" {
            t::Destination::Vertex { project: "my-project".into(), location: "us-central1".into() }
        } else {
            t::Destination::Fixed
        };
        let target = t::Target {
            family: t::Family(if family == "vertex" { "vertex" } else { "anthropic" }),
            model: model.into(),
            key: t::Secret::new("key"),
            destination,
            timeout: Duration::from_secs(1),
            replicas: Vec::new(),
        };
        let request = |size| t::ApiRequest {
            op: t::Operation::Chat,
            alias: "m".into(),
            stream: true,
            text: t::JsonText::client(body(size).into()).unwrap(),
            upload: None,
            headers: Vec::new(),
        };
        for size in [66_000, 1_000_000] {
            let req = request(size);
            let time = best(|| drop(black_box(translator.prepare(&req, &target).unwrap())));
            println!("{model} request {size}: {time:.1} us");
            let text = req.text.bytes();
            let time = best(|| drop(black_box(gw_size::scan_request(text, gw_size::Api::Chat))));
            println!("  of which sizing: {time:.1} us");
        }
        let req = request(100);
        let event: &[u8] = if model == open {
            b"data: {\"id\":\"x\",\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" word\"},\"finish_reason\":null}]}\n\n"
        } else {
            b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" word\"}}\n\n"
        };
        let start: &[u8] = if model == open {
            b""
        } else {
            b"data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1}}}\n\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n"
        };
        let time = best(|| {
            let reply = translator.prepare(&req, &target).unwrap().reply;
            let head = t::ReplyHead { status: 200, headers: Vec::new() };
            let (mut stage, mut out) = (reply.stream(&head), Vec::with_capacity(4096));
            stage.feed(start, &mut out).unwrap();
            for _ in 0..10_000 {
                out.clear();
                stage.feed(event, &mut out).unwrap();
            }
            black_box(out);
        });
        println!("{model} event: {:.3} us", time / 10_000.0);
    }
}
