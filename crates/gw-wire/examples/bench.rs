//! Nanoseconds per event: `cargo run --release --example bench`.

use bytes::Bytes;
use gw_types::{Family, Operation};
use gw_wire::aws::EventStreamDecoder;
use gw_wire::contract::ReplyContract;
use gw_wire::observe::{Ending, UsageObserver};
use gw_wire::sse::SseEvents;
use std::hint::black_box;
use std::time::Instant;

const EVENTS: usize = 2_000;

/// Median of 15 runs, each long enough to time.
fn time(name: &str, events: usize, mut run: impl FnMut()) {
    let mut took: Vec<f64> = (0..15)
        .map(|_| {
            let (start, mut rounds) = (Instant::now(), 0u32);
            while start.elapsed().as_millis() < 20 {
                run();
                rounds += 1;
            }
            start.elapsed().as_nanos() as f64 / f64::from(rounds) / events as f64
        })
        .collect();
    took.sort_by(f64::total_cmp);
    println!("{:>8.1} ns/event  {name}", took[7]);
}

fn main() {
    let word = |i: usize| ["Hello", " there", ", how", " caf\\u00e9"][i % 4];
    let chat = |i: usize| {
        format!(
            "data: {{\"id\":\"chatcmpl-AbCdEf0123456789\",\"object\":\"chat.completion.chunk\",\
             \"created\":1797336000,\"model\":\"gpt-4o-mini-2024-07-18\",\
             \"system_fingerprint\":\"fp_0123456789\",\"choices\":[{{\"index\":0,\"delta\":\
             {{\"content\":\"{}\"}},\"logprobs\":null,\"finish_reason\":null}}],\"usage\":null}}\n\n",
            word(i)
        )
    };
    let messages = |i: usize| {
        format!(
            "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\
             \"delta\":{{\"type\":\"text_delta\",\"text\":\"{}\"}}}}\n\n",
            word(i)
        )
    };
    let responses = |i: usize| {
        format!(
            "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\
             \"sequence_number\":{i},\"item_id\":\"msg_0123456789abcdef\",\"output_index\":0,\
             \"content_index\":0,\"delta\":\"{}\",\"logprobs\":[]}}\n\n",
            word(i)
        )
    };
    let streams: [(&str, Operation, Family, Vec<String>); 3] = [
        ("chat", Operation::Chat, Family("openai"), (0..EVENTS).map(chat).collect()),
        ("messages", Operation::Messages, Family("anthropic"), (0..EVENTS).map(messages).collect()),
        ("responses", Operation::Responses, Family("openai"), (0..EVENTS).map(responses).collect()),
    ];
    for (name, op, family, events) in &streams {
        let whole = events.concat();
        println!("{name}: {} bytes per event", whole.len() / EVENTS);
        let single: Vec<&[u8]> = events.iter().map(String::as_bytes).collect();
        let blocks: Vec<&[u8]> = whole.as_bytes().chunks(16 * 1024).collect();
        for (cut, chunks) in [("one event per chunk", &single), ("16 KiB chunks", &blocks)] {
            time(&format!("framing, {cut}"), EVENTS, || {
                let mut sse = SseEvents::new();
                for chunk in chunks {
                    sse.feed(chunk, |frame| _ = black_box(frame)).unwrap();
                }
            });
            time(&format!("usage observer with framing, {cut}"), EVENTS, || {
                let mut observer = UsageObserver::new(*op, *family).unwrap();
                for chunk in chunks {
                    observer.feed(chunk).unwrap();
                }
                black_box(observer.end(Ending::Cancelled));
            });
            if *name == "chat" {
                let mut out = Vec::new();
                time(&format!("reply contract after release, {cut}"), EVENTS, || {
                    let mut contract = ReplyContract::new(false);
                    for chunk in chunks {
                        out.clear();
                        contract.feed(chunk, &mut out);
                    }
                    black_box(&out);
                });
            }
        }
    }

    println!("events that are read in full");
    let report = "data: {\"id\":\"c\",\"choices\":[],\"usage\":{\"prompt_tokens\":1200,\
        \"completion_tokens\":340,\"total_tokens\":1540,\"prompt_tokens_details\":\
        {\"cached_tokens\":1024},\"completion_tokens_details\":{\"reasoning_tokens\":0}}}\n\n";
    let text = "The quick brown fox jumps over the lazy dog. ".repeat(1500);
    let last = format!(
        "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\
         \"id\":\"r\",\"status\":\"completed\",\"error\":null,\"incomplete_details\":null,\
         \"output\":[{{\"type\":\"message\",\"content\":[{{\"type\":\"output_text\",\
         \"text\":\"{text}\"}}]}}],\"usage\":{{\"input_tokens\":9,\"output_tokens\":4,\
         \"total_tokens\":13}}}}}}\n\n"
    );
    for (name, op, event) in [
        ("final chat usage", Operation::Chat, report),
        ("response.completed of 68 KB", Operation::Responses, &last),
    ] {
        time(name, 1, || {
            let mut observer = UsageObserver::new(op, Family("openai")).unwrap();
            observer.feed(event.as_bytes()).unwrap();
            black_box(observer.end(Ending::Cancelled));
        });
    }
    time("first content through the contract", 1, || {
        let (mut contract, mut out) = (ReplyContract::new(false), Vec::new());
        contract.feed(streams[0].3[0].as_bytes(), &mut out);
        black_box(out);
    });

    let message =
        aws(b"{\"contentBlockIndex\":0,\"delta\":{\"text\":\" there\"},\"p\":\"abcdefghijkl\"}");
    println!("aws: {} bytes per event", message.len());
    time("aws decoding with both checksums", EVENTS, || {
        let mut decoder = EventStreamDecoder::new(Vec::new());
        for _ in 0..EVENTS {
            decoder.feed(&message, |event| _ = black_box(event)).unwrap();
        }
    });
}

fn aws(payload: &[u8]) -> Bytes {
    let mut headers = Vec::new();
    for (name, value) in [
        (":event-type", "contentBlockDelta"),
        (":content-type", "application/json"),
        (":message-type", "event"),
    ] {
        headers.push(name.len() as u8);
        headers.extend(name.bytes());
        headers.push(7);
        headers.extend((value.len() as u16).to_be_bytes());
        headers.extend(value.bytes());
    }
    let total = (16 + headers.len() + payload.len()) as u32;
    let mut out = [total.to_be_bytes(), (headers.len() as u32).to_be_bytes()].concat();
    out.extend(crc32fast::hash(&out).to_be_bytes());
    out.extend(headers);
    out.extend(payload);
    out.extend(crc32fast::hash(&out).to_be_bytes());
    out.into()
}
