//! Runs the Python side.
#![allow(dead_code)]

use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

pub fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().map_or(default, |value| value.parse().expect("a number"))
}

/// Run a script from this folder and pass each line of its output on as JSON.
pub fn python_lines(script: &str, arguments: &[&str], mut each: impl FnMut(Value)) {
    let mut child = Command::new("python3")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests"))
        .arg(script)
        .args(arguments)
        .stdout(Stdio::piped())
        .spawn()
        .expect("python3 must be installed");
    let output = BufReader::new(child.stdout.take().expect("a pipe"));
    let mut lines = 0;
    for line in output.lines() {
        each(serde_json::from_str(&line.expect("UTF-8")).expect("JSON"));
        lines += 1;
    }
    assert!(child.wait().expect("an exit status").success(), "{script} failed");
    assert!(lines > 0, "{script} printed nothing");
}
