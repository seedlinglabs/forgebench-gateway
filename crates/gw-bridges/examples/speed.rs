//! Time per request and per stream event: `cargo run --release --example speed`.
//! `tests/speed.py` measures the same bodies in Python.

use gw_bridges::google::{Method, google_to_chat};
use gw_bridges::{Client, messages_to_chat, require_preserved};
use gw_types::{ApiRequest, Body, JsonText, Operation, Splice};
use std::hint::black_box;
use std::time::{Duration, Instant};

/// The best of many runs, in microseconds.
fn best(mut run: impl FnMut()) -> f64 {
    let (start, mut best) = (Instant::now(), Duration::MAX);
    while start.elapsed() < Duration::from_millis(1500) {
        let one = Instant::now();
        run();
        best = best.min(one.elapsed());
    }
    best.as_secs_f64() * 1e6
}

fn main() {
    let line = "The quick brown fox said \\\"hello\\\" and left. Zażółć gęślą jaźń.\\n";
    for size in [66_000, 1_000_000] {
        let text = line.repeat(size / 20 / line.len() + 1);
        let turns = |user: &str, model: &str, open: &str, close: &str| {
            let turn = |role: &str| format!("{{\"role\":\"{role}\",{open}\"{text}\"{close}}}");
            let mut all = vec![turn(user)];
            for _ in 0..9 {
                all.extend([turn(model), turn(user)]);
            }
            all.join(",")
        };
        let messages =
            turns("user", "assistant", "\"content\":[{\"type\":\"text\",\"text\":", "}]");
        let messages = format!("{{\"model\":\"a\",\"max_tokens\":9,\"messages\":[{messages}]}}");
        let google = turns("user", "model", "\"parts\":[{\"text\":", "}]");
        let google = format!("{{\"contents\":[{google}]}}");
        let request = ApiRequest {
            op: Operation::Messages,
            alias: "a".into(),
            stream: false,
            text: JsonText::client(messages.into()).unwrap(),
            upload: None,
            headers: Vec::new(),
        };
        let chat = messages_to_chat(&request).unwrap();
        let model = chat.text.member("model").unwrap();
        let mut splice = Splice::new(chat.text.bytes().clone());
        splice.replace(model, "\"b\"".into());
        let sent = Body::Owned(splice.to_bytes());
        let spliced = Body::Spliced(splice);
        let google = JsonText::client(google.into()).unwrap();
        println!("{} bytes", request.text.bytes().len());
        println!(
            "  messages_to_chat  {:9.1} us",
            best(|| drop(black_box(messages_to_chat(&request))))
        );
        println!(
            "  require_preserved {:9.1} us, {:.1} us for a rebuilt body",
            best(|| drop(black_box(require_preserved(&chat.text, &spliced)))),
            best(|| drop(black_box(require_preserved(&chat.text, &sent))))
        );
        println!(
            "  strict parse      {:9.1} us, done by the server before",
            best(|| drop(black_box(JsonText::client(request.text.bytes().clone()))))
        );
        println!(
            "  google_to_chat    {:9.1} us",
            best(|| drop(black_box(google_to_chat(Method::Generate, "a", None, &google))))
        );
    }
    let event = concat!(
        r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"a","#,
        r#""choices":[{"index":0,"delta":{"content":" token"},"finish_reason":null}]}"#,
        "\n\n"
    );
    for (name, client) in [("messages", Client::Messages(None)), ("google", Client::Google)] {
        let time = best(|| {
            let mut stream = client.converter("a");
            for _ in 0..1000 {
                let mut out = String::new();
                stream.feed(event.as_bytes(), &mut out).unwrap();
                black_box(out);
            }
        });
        println!("{name} stream event {:.3} us", time / 1000.0);
    }
}
