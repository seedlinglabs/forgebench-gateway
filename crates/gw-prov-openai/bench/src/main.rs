//! Time per request and per stream event, beside the prototype in `blood/rust`.
//! `bench FILE...` reads request bodies written by `bench.py`.

#[allow(dead_code, clippy::all)]
#[path = "../../../../../blood/rust/src/json.rs"]
mod prototype;

use bytes::Bytes;
use gw_prov_openai::OpenAiChat;
use gw_types::{
    ApiRequest, Destination, JsonText, Operation, ReplyHead, Secret, Target, Translator,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

/// The best of several rounds, in nanoseconds for one call.
fn time(mut work: impl FnMut()) -> f64 {
    let start = Instant::now();
    work();
    let once = start.elapsed().max(Duration::from_nanos(50));
    let count = (20_000_000 / once.as_nanos()).clamp(3, 1_000_000) as u32;
    (0..15)
        .map(|_| {
            let start = Instant::now();
            (0..count).for_each(|_| work());
            start.elapsed().as_nanos() as f64 / f64::from(count)
        })
        .fold(f64::MAX, f64::min)
}

fn request(text: JsonText) -> ApiRequest {
    let stream = text.member_value("stream").and_then(|s| s.as_bool()) == Some(true);
    ApiRequest {
        op: Operation::Chat,
        alias: "alias".into(),
        stream,
        text,
        upload: None,
        headers: vec![],
    }
}

fn target() -> Target {
    Target {
        family: gw_types::Family("openai"),
        model: "gpt-4o-mini".into(),
        key: Secret::new("k"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(1),
        replicas: vec![],
    }
}

fn main() {
    let (chat, target) = (OpenAiChat::new("openai").unwrap(), target());
    println!(
        "{:26}{:>10}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}",
        "microseconds", "bytes", "gw-types", "gw-json", "gw-size", "prepare", "tree", "prototype"
    );
    for file in std::env::args().skip(1) {
        let body = Bytes::from(std::fs::read(&file).unwrap());
        let parse = time(|| drop(black_box(JsonText::client(body.clone()).unwrap())));
        let fast = time(|| drop(black_box(gw_json::JsonText::client(body.clone()).unwrap())));
        let req = request(JsonText::client(body.clone()).unwrap());
        let plain = chat.is_plain(&req, &target.model);
        let run = |chat: OpenAiChat| {
            time(|| {
                let prepared = chat.prepare(black_box(&req), &target).unwrap();
                black_box(prepared.out.body.parts().len());
            })
        };
        let size =
            time(|| drop(black_box(gw_size::scan_request(&body, gw_size::Api::Chat).unwrap())));
        let (prepare, tree) = (run(chat), run(chat.always_parse()));
        let prototype = time(|| drop(black_box(prototype::request(black_box(&body)).unwrap())));
        let name =
            file.rsplit('/').next().unwrap().to_owned() + if plain { "" } else { " (not plain)" };
        let us = |ns: f64| format!("{:.1}", ns / 1000.0);
        println!(
            "{name:26}{:>10}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}",
            body.len(),
            us(parse),
            us(fast),
            us(size),
            us(prepare),
            us(tree),
            us(prototype)
        );
    }

    println!("\n{:26}{:>10}{:>12}{:>12}", "nanoseconds per event", "bytes", "relay", "prototype");
    let compact = r#"data: {"id":"chatcmpl-9x","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o-mini-2024-07-18","service_tier":"default","system_fingerprint":"fp_1","choices":[{"index":0,"delta":{"content":" token"},"logprobs":null,"finish_reason":null}],"usage":null,"obfuscation":"x"}"#;
    let events = [
        ("compact", compact.replace(r#","usage":null,"obfuscation":"x""#, "")),
        ("compact, usage null", compact.replace(r#","obfuscation":"x""#, "")),
        ("usage null inside", compact.to_owned()),
        ("spaced", compact.replace("\":", "\": ").replace(",\"", ", \"")),
        ("reasoning", compact.replace("\"content\"", "\"reasoning\"")),
    ];
    for (name, event) in events {
        let chunk = Bytes::from(event + "\n\n");
        let text = br#"{"model":"alias","messages":[{"role":"user","content":"a"}],"stream":true}"#;
        let req = request(JsonText::client(Bytes::from_static(text)).unwrap());
        let mut stage = chat
            .prepare(&req, &target)
            .unwrap()
            .reply
            .stream(&ReplyHead { status: 200, headers: vec![] });
        let mut out = Vec::with_capacity(4096);
        stage.feed(&chunk, &mut out).unwrap();
        let relay = time(|| {
            out.clear();
            stage.feed(black_box(&chunk), &mut out).unwrap();
            black_box(&out);
        });
        let prototype = time(|| {
            out.clear();
            let data = &chunk[6..chunk.len() - 2];
            let found = prototype::reply(black_box(data)).unwrap();
            let model = found.model.unwrap();
            out.extend_from_slice(&chunk[..6 + model.start]);
            out.extend_from_slice(b"\"alias\"");
            out.extend_from_slice(&chunk[6 + model.end..]);
            black_box(&out);
        });
        println!("{name:26}{:>10}{relay:>12.0}{prototype:>12.0}", chunk.len());
    }

    let reply = r#"{"id":"c","object":"chat.completion","created":1,"model":"gpt","choices":[{"index":0,"message":{"role":"assistant","content":"TEXT","refusal":null},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;
    println!(
        "\n{:26}{:>10}{:>12}{:>12}",
        "nanoseconds per reply", "bytes", "buffered", "prototype"
    );
    for size in [40, 1000] {
        let body =
            Bytes::from(reply.replace("TEXT", &"Some words, \\\"quoted\\\".\\n".repeat(size / 20)));
        let text = br#"{"model":"alias","messages":[{"role":"user","content":"a"}]}"#;
        let req = request(JsonText::client(Bytes::from_static(text)).unwrap());
        let head = ReplyHead { status: 200, headers: vec![] };
        let prepare = time(|| drop(black_box(chat.prepare(&req, &target).unwrap())));
        let both = time(|| {
            let reader = chat.prepare(&req, &target).unwrap().reply;
            drop(black_box(reader.buffered(&head, body.clone()).unwrap()));
        });
        let prototype = time(|| drop(black_box(prototype::reply(black_box(&body)).unwrap())));
        println!("{:26}{:>10}{:>12.0}{prototype:>12.0}", "", body.len(), both - prepare);
    }
}
