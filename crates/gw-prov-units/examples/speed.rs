//! Time per call, parsing included. `tests/speed.py` measures the same calls in Python and
//! writes the inputs: `python3 tests/speed.py DIR && cargo run --release --example speed DIR`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use bytes::Bytes;
use gw_prov_units::{Metering, Units};
use gw_types::{
    ApiRequest, Destination, Family, JsonText, Operation, ReplyHead, Secret, Target, Translator,
};
use std::time::{Duration, Instant};

fn main() {
    let dir = std::env::args().nth(1).unwrap();
    for (name, family, op) in [
        ("openai", "openai", Operation::Embeddings),
        ("azure", "azure", Operation::Embeddings),
        ("azure-base64", "azure", Operation::Embeddings),
        ("gemini-base64", "gemini", Operation::Embeddings),
        ("jina-rerank", "jina_ai", Operation::Rerank),
    ] {
        for size in ["66k", "1m"] {
            let read =
                |kind| Bytes::from(std::fs::read(format!("{dir}/{name}-{size}-{kind}")).unwrap());
            let (request, reply) = (read("request"), read("reply"));
            let target = Target {
                family: Family(family),
                model: if family == "gemini" { "gemini-embedding-001" } else { "model" }.into(),
                key: Secret::new("key"),
                destination: Destination::Azure { resource: "golden".into(), api_version: None },
                timeout: Duration::from_secs(1),
                replicas: vec![],
            };
            let translator = Units::new(Family(family), op, Metering::On).unwrap();
            let (mut sending, mut answering) = (Vec::new(), Vec::new());
            for _ in 0..200 {
                let start = Instant::now();
                let ask = ApiRequest {
                    op,
                    alias: "alias".into(),
                    stream: false,
                    text: JsonText::client(request.clone()).unwrap(),
                    upload: None,
                    headers: vec![],
                };
                let prepared = translator.prepare(&ask, &target).unwrap();
                std::hint::black_box(prepared.out.body.parts());
                sending.push(start.elapsed());
                let start = Instant::now();
                let head = ReplyHead { status: 200, headers: vec![] };
                std::hint::black_box(prepared.reply.buffered(&head, reply.clone()).unwrap());
                answering.push(start.elapsed());
            }
            sending.sort();
            answering.sort();
            println!(
                "{name:14} {size:>4} request {:>8.1} us ({} B)  reply {:>8.1} us ({} B)",
                sending[100].as_secs_f64() * 1e6,
                request.len(),
                answering[100].as_secs_f64() * 1e6,
                reply.len(),
            );
        }
    }
}
