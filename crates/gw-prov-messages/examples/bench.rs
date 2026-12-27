//! Time per request and per stream event. `tests/py/bench.py` does the same with Python.
#![allow(clippy::unwrap_used, missing_docs)]

use bytes::Bytes;
use gw_prov_messages as p16;
use gw_types::{
    ApiRequest, Destination, Family, JsonText, Operation, Registry, ReplyHead, Secret, Target,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

/// Best of many, in microseconds.
fn best(mut run: impl FnMut()) -> f64 {
    let (mut best, start) = (f64::MAX, Instant::now());
    while start.elapsed() < Duration::from_millis(1500) {
        let one = Instant::now();
        run();
        best = best.min(one.elapsed().as_secs_f64());
    }
    best * 1e6
}

fn main() {
    let mut registry = Registry::new();
    assert!(p16::register(&mut registry));
    let head = ReplyHead { status: 200, headers: vec![] };
    let folder = std::env::args().nth(1).unwrap();
    let read = |name: &str| Bytes::from(std::fs::read(format!("{folder}/{name}")).unwrap());
    let offered = || ["lookup".to_owned()].into();
    for family in ["anthropic", "anthropic_compatible"] {
        let native = family == "anthropic";
        let target = Target {
            family: Family(family),
            model: "claude-sonnet-4-5".into(),
            key: Secret::new("sk-customer-key"),
            destination: if native {
                Destination::Fixed
            } else {
                Destination::Customer { host: "claude.example.test".into() }
            },
            timeout: Duration::from_secs(5),
            replicas: vec![],
        };
        let translator = registry.get(target.family, Operation::Messages).unwrap();
        let request = |body: &Bytes| ApiRequest {
            op: Operation::Messages,
            alias: "public".into(),
            stream: true,
            text: JsonText::client(body.clone()).unwrap(),
            upload: None,
            headers: vec![],
        };
        for size in ["66k", "1m", "1m-image"] {
            if size == "1m-image" && !native {
                continue;
            }
            let body = read(&format!("{}-{size}.json", if native { "agent" } else { "text" }));
            let parse = best(|| drop(black_box(JsonText::client(body.clone()).unwrap())));
            let req = request(&body);
            let prepare = best(|| drop(black_box(translator.prepare(&req, &target).unwrap())));
            println!(
                "{family} request {size} ({} bytes): prepare {prepare:.0} us, and {parse:.0} us in the gw-types parser",
                body.len()
            );
            if native {
                let check = best(|| drop(black_box(p16::request_tools(&req.text, &offered()))));
                println!("{family} request {size}: tool check {check:.0} us");
            }
        }
        let events = read("events.sse");
        let chunks: Vec<&[u8]> = events.split_inclusive(|b| *b == b'\n').collect();
        let chunks: Vec<Vec<u8>> = chunks.chunks(3).map(|c| c.concat()).collect();
        let req = request(&read("text-66k.json"));
        for checked in [false, true] {
            if checked && !native {
                continue;
            }
            let time = best(|| {
                let mut stage = translator.prepare(&req, &target).unwrap().reply.stream(&head);
                if checked {
                    stage = p16::check_messages_stream(stage, offered());
                }
                let start = Instant::now();
                let mut out = Vec::with_capacity(1024);
                for chunk in &chunks {
                    out.clear();
                    stage.feed(chunk, &mut out).unwrap();
                    black_box(&out);
                }
                SPENT.with(|s| s.set(s.get().min(start.elapsed())));
            });
            let spent = SPENT.with(|s| s.replace(Duration::MAX)).as_secs_f64() * 1e9;
            let _ = time;
            println!("{family} event, checked {checked}: {:.0} ns", spent / chunks.len() as f64);
        }
    }
}

thread_local!(static SPENT: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::MAX) });
