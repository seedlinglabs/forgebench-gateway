//! Time per request and per stream event, on the inputs that `tests/bench.py write DIR` makes.

use bytes::Bytes;
use gw_types::{
    ApiRequest, Destination, Family, JsonText, Operation, Registry, ReplyHead, Secret, Target,
};
use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

/// The fastest of many runs, in microseconds.
fn timed(mut call: impl FnMut()) -> f64 {
    let (start, mut best) = (Instant::now(), Duration::MAX);
    while start.elapsed() < Duration::from_millis(500) {
        let one = Instant::now();
        call();
        best = best.min(one.elapsed());
    }
    best.as_secs_f64() * 1e6
}

fn main() {
    let folder = std::env::args().nth(1).expect("a folder");
    let read = |name: String| Bytes::from(std::fs::read(Path::new(&folder).join(name)).unwrap());
    let mut table = Registry::new();
    assert!(gw_prov_cloud::register(&mut table));
    for (family, model, destination) in [
        ("bedrock", "us.anthropic.claude", Destination::Bedrock { region: "us-east-1".into() }),
        ("azure", "gpt-prod", Destination::Azure { resource: "res".into(), api_version: None }),
        ("azureai", "model", Destination::AzureAi { resource: "res".into() }),
        ("cohere", "command-a", Destination::Fixed),
    ] {
        let target = Target {
            family: Family(family),
            model: model.into(),
            key: Secret::new("key"),
            destination,
            timeout: Duration::from_secs(300),
            replicas: Vec::new(),
        };
        let translator = table.get(target.family, Operation::Chat).unwrap();
        let request = |raw: &Bytes| ApiRequest {
            op: Operation::Chat,
            alias: "public-alias".into(),
            stream: false,
            text: JsonText::client(raw.clone()).unwrap(),
            upload: None,
            headers: Vec::new(),
        };
        for size in ["1k", "66k", "1m"] {
            let raw = read(format!("{family}-{size}.json"));
            let req = request(&raw);
            let parse = timed(|| drop(black_box(JsonText::client(raw.clone()))));
            let prepare = timed(|| drop(black_box(translator.prepare(&req, &target).unwrap())));
            let scan = timed(|| drop(black_box(gw_size::scan_request(&raw, gw_size::Api::Chat))));
            println!(
                "{family} {size}: parse {parse:.1} us, scan_request {scan:.1} us, \
                 prepare {prepare:.1} us"
            );
        }
        let prepared = translator.prepare(&request(&read(format!("{family}-1k.json"))), &target);
        let head = ReplyHead { status: 200, headers: Vec::new() };
        let mut stage = prepared.unwrap().reply.stream(&head);
        let mut out = Vec::new();
        stage.feed(&read(format!("{family}-first.bin")), &mut out).unwrap();
        let event = read(format!("{family}-event.bin"));
        let event = timed(|| {
            for _ in 0..1000 {
                out.clear();
                stage.feed(&event, &mut out).unwrap();
                black_box(&out);
            }
        });
        println!("{family} event: {:.2} us", event / 1000.0);
    }
}
