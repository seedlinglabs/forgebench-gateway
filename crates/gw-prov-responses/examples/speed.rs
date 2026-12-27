//! Time per request and per stream event. `tests/speed.py` measures the same in Python.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use bytes::Bytes;
use gw_prov_responses::Responses;
use gw_types::{
    ApiRequest, Destination, Family, JsonText, Operation, ReplyHead, Secret, Target, Translator,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

fn body(size: usize, sdk: bool) -> String {
    let words = "The quick brown fox jumps over the lazy dog. ".repeat(44);
    let mut items = Vec::new();
    let mut total = 0;
    while total < size {
        let turn = items.len();
        let item = if turn % 2 == 0 {
            format!(r#"{{"role":"user","content":"{words}"}}"#)
        } else if sdk {
            format!(
                r#"{{"type":"message","id":"msg_{turn}","status":"completed","role":"assistant","content":[{{"type":"output_text","text":"{words}","annotations":[]}}]}}"#
            )
        } else {
            format!(r#"{{"role":"assistant","content":"{words}"}}"#)
        };
        total += item.len();
        items.push(item);
    }
    format!(r#"{{"model":"public-alias","input":[{}],"stream":true}}"#, items.join(","))
}

/// The median of many runs.
fn median(mut run: impl FnMut()) -> Duration {
    let mut times = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) || times.len() < 9 {
        let at = Instant::now();
        run();
        times.push(at.elapsed());
    }
    times.sort();
    times[times.len() / 2]
}

fn main() {
    let target = Target {
        family: Family("openai"),
        model: "gpt-5.4".into(),
        key: Secret::new("placeholder"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    };
    let translator = Responses::new(target.family, Operation::Responses).unwrap();
    let request = |text: JsonText| ApiRequest {
        op: Operation::Responses,
        alias: "public-alias".into(),
        stream: true,
        text,
        upload: None,
        headers: Vec::new(),
    };
    for (name, size) in [("1 kB", 1_000), ("66 kB", 66_000), ("1 MB", 1_000_000)] {
        for sdk in [false, true] {
            let raw = Bytes::from(body(size, sdk));
            let parse = median(|| {
                black_box(JsonText::client(raw.clone()).unwrap());
            });
            let text = JsonText::client(raw.clone()).unwrap();
            let prepare = median(|| {
                let prepared = translator.prepare(&request(text.clone()), &target).unwrap();
                black_box(prepared.out.body.parts().len());
            });
            let kind = if sdk { "SDK history" } else { "plain" };
            println!("{name} {kind}: parse {parse:.1?}, prepare {prepare:.1?}");
        }
    }
    let delta = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"sequence_number\":5,\"item_id\":\"msg_68a1f0c2e4b08191\",\"output_index\":0,\"content_index\":0,\"delta\":\" wörld\",\"logprobs\":[],\"obfuscation\":\"k3Jd92\"}\n\n";
    let prepared = translator
        .prepare(&request(JsonText::client(Bytes::from(body(1000, false))).unwrap()), &target)
        .unwrap();
    let mut stage = prepared.reply.stream(&ReplyHead { status: 200, headers: Vec::new() });
    let mut out = Vec::new();
    let event = median(|| {
        for _ in 0..1000 {
            out.clear();
            stage.feed(delta.as_bytes(), &mut out).unwrap();
            black_box(&out);
        }
    });
    println!("one text delta: {:.0?}", event / 1000);
}
