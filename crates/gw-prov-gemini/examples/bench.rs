//! Time per request and per stream event. `bench.py` times Python on the same inputs.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gw_prov_gemini::{Chat, Host};
use gw_types::{
    ApiRequest, Destination, Family, JsonText, Operation, ReplyHead, Secret, Target, Translator,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

fn time(name: &str, per: usize, mut work: impl FnMut()) {
    let mut best = Duration::MAX;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        let once = Instant::now();
        work();
        best = best.min(once.elapsed());
    }
    println!("{name:28} {:10.2} us", best.as_secs_f64() * 1e6 / per as f64);
}

fn main() {
    let folder = std::env::args().nth(1).expect("the folder bench.py wrote");
    let read = |name: &str| std::fs::read(format!("{folder}/{name}")).unwrap();
    let chat = Chat::new(Host::Developer);
    let target = Target {
        family: Family("gemini"),
        model: "gemini-2.5-flash".into(),
        key: Secret::new("test-key"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(300),
        replicas: vec![],
    };
    let request = |text: JsonText| ApiRequest {
        op: Operation::Chat,
        alias: "public-alias".into(),
        stream: false,
        text,
        upload: None,
        headers: vec![],
    };
    for name in ["chat-66k", "chat-1m", "tools-66k", "tools-1m"] {
        let body = bytes::Bytes::from(read(name));
        let text = JsonText::client(body.clone()).unwrap();
        time(&format!("{name} prepare"), 1, || {
            black_box(chat.prepare(&request(text.clone()), &target).unwrap());
        });
        time(&format!("{name} with parsing"), 1, || {
            let text = JsonText::client(body.clone()).unwrap();
            black_box(chat.prepare(&request(text), &target).unwrap());
        });
    }
    let hello =
        br#"{"model":"public-alias","messages":[{"role":"user","content":"Hi"}],"stream":true}"#;
    let hello = JsonText::client(hello.to_vec().into()).unwrap();
    let reply = || chat.prepare(&request(hello.clone()), &target).unwrap().reply;
    let head = ReplyHead { status: 200, headers: vec![] };
    let raw = read("stream");
    let events: Vec<&[u8]> = raw.split_inclusive(|b| *b == b'\n').collect();
    let events: Vec<Vec<u8>> = events.chunks(2).map(<[_]>::concat).collect();
    let mut out = Vec::new();
    time("stream event", events.len(), || {
        let mut stage = reply().stream(&head);
        for event in &events {
            out.clear();
            stage.feed(event, &mut out).unwrap();
        }
        black_box(stage.finish(&mut out).unwrap());
    });
    for name in ["reply-2k", "reply-66k"] {
        let raw = bytes::Bytes::from(read(name));
        time(name, 1, || {
            black_box(reply().buffered(&head, raw.clone()).unwrap());
        });
    }
}
