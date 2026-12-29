//! Test driver: one JSON command per line in, one JSON answer per line out. `tests/py` drives it
//! beside the Python gateway.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../tests/support/mod.rs"]
mod support;

use serde_json::{Value as Json, json};
use support::{call, open};
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    let mut served = None;
    while let Some(line) = input.next_line().await.unwrap() {
        let command: Json = serde_json::from_str(&line).unwrap();
        let answer = match command["do"].as_str().unwrap() {
            "open" => match open(&command) {
                Ok(opened) => {
                    served = Some(opened);
                    json!(true)
                }
                Err(error) => json!({"error": error}),
            },
            "call" => call(served.as_ref().unwrap(), &command).await,
            other => panic!("{other}"),
        };
        println!("{answer}");
    }
}
