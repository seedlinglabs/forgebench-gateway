//! Compares the whole metrics output with prometheus_client for the same events. Python needs that package.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use common::{number, python_lines};
use gw_discovery::{Metrics, MetricsAccess, Query, Watch};
use gw_types::{Clock, Dialect, Secret};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

#[derive(Default)]
struct Fake(AtomicU64);
impl Clock for Fake {
    fn mono(&self) -> Duration {
        Duration::from_nanos(self.0.load(Ordering::SeqCst))
    }
    fn wall(&self) -> f64 {
        1_700_000_000.0 + self.mono().as_secs_f64()
    }
}

fn replay(case: &Value) {
    let clock = Arc::new(Fake::default());
    let metrics = Arc::new(Metrics::new(clock.clone()));
    let mut live: HashMap<u64, Watch> = HashMap::new();
    for event in case["events"].as_array().unwrap() {
        let kind = event[0].as_str().unwrap();
        let key = event[1].as_u64().unwrap();
        match kind {
            "at" => clock.0.store(key, Ordering::SeqCst),
            "start" => {
                let watch = metrics.watch(event[2].as_str().unwrap(), event[3].as_str().unwrap());
                live.extend(watch.map(|watch| (key, watch)));
            }
            "status" => {
                if let Some(watch) = live.get_mut(&key) {
                    watch.status(event[2].as_u64().unwrap() as u16);
                }
            }
            "body" => {
                let (size, last) = (event[2].as_u64().unwrap(), event[3].as_bool().unwrap());
                if let Some(watch) = live.get_mut(&key) {
                    watch.sent(size as usize, last);
                }
            }
            "end" => {
                let Some(mut watch) = live.remove(&key) else { continue };
                match event[2].as_str().unwrap() {
                    "return" => {}
                    "failed" => watch.failed(),
                    _ => watch.interrupted(),
                }
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(metrics.render(), case["output"].as_str().unwrap(), "{}", case["events"]);
    assert_eq!(case["type"], "text/plain; version=1.0.0; charset=utf-8");
}

fn scrape(row: &Value) {
    let access = MetricsAccess::new(&Secret::new("operator-1"));
    let headers: Vec<(String, String)> = serde_json::from_value(row["scrape"].clone()).unwrap();
    let latin = |text: &String| text.chars().map(|c| c as u8).collect::<Vec<u8>>();
    let tokens: Vec<Vec<u8>> =
        headers.iter().filter(|h| h.0 == "authorization").map(|h| latin(&h.1)).collect();
    let tokens: Vec<&[u8]> = tokens.iter().map(Vec::as_slice).collect();
    let api_key = headers.iter().any(|h| h.0 == "x-api-key");
    let query = Query::parse(row["query"].as_str());
    let answer = access.scrape(&Metrics::default(), &tokens, api_key, &query, row["body"] != "");
    let got = answer.unwrap_or_else(|refusal| refusal.render(Dialect::OpenAi));
    let mut ours: Vec<(String, String)> =
        got.headers.iter().map(|(name, value)| ((*name).into(), value.clone())).collect();
    if got.status != 200 {
        ours.push(("content-type".into(), "application/json".into()));
    }
    ours.sort();
    let mut theirs: Vec<(String, String)> = serde_json::from_value(row["headers"].clone()).unwrap();
    if row["status"] == 401 {
        // Added here: a wrong token stays wrong.
        theirs.push(("x-should-retry".into(), "false".into()));
    }
    assert_eq!(u64::from(got.status), row["status"].as_u64().unwrap(), "{row}");
    assert_eq!(std::str::from_utf8(&got.body).unwrap(), row["answer"], "{row}");
    assert_eq!(ours, theirs, "{row}");
}

#[test]
#[ignore = "needs the Python gateway"]
fn output_matches_python() {
    let (count, seed) = (number("GW_CASES", 300) * 2, number("GW_SEED", 1));
    let (mut histories, mut scrapes) = (0, 0);
    python_lines("oracle_metrics.py", &[&count.to_string(), &seed.to_string()], |row| {
        if row.get("events").is_some() {
            replay(&row);
            histories += 1;
        } else if row.get("scrape").is_some() {
            scrape(&row);
            scrapes += 1;
        }
    });
    println!("{histories} histories, {scrapes} scrapes");
}

#[test]
fn threads_share_one_set_of_counters() {
    let metrics = Arc::new(Metrics::default());
    let start = Arc::new(Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (metrics, start) = (metrics.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                for _ in 0..1000 {
                    let mut watch = metrics.watch("POST", "/v1/embeddings").unwrap();
                    watch.status(200);
                    watch.sent(5, true);
                }
            })
        })
        .collect();
    threads.into_iter().for_each(|thread| thread.join().unwrap());
    let output = metrics.render();
    let labels = r#"operation="embeddings""#;
    assert!(output.contains(&format!("active_requests{{{labels}}} 0.0\n")));
    assert!(output.contains(&format!("requests_total{{{labels},outcome=\"success\"}} 8000.0\n")));
}

#[test]
fn a_request_value_never_becomes_a_label() {
    let metrics = Arc::new(Metrics::default());
    for path in ["/v1beta/models/sk-hidden:generateContent", "/v1/sk-hidden", "/v1/files"] {
        drop(metrics.watch("POST", path));
    }
    drop(metrics.watch("sk-hidden", "/v1/embeddings"));
    let output = metrics.render();
    assert!(output.contains("gemini_generate") && !output.contains("hidden"));
}
