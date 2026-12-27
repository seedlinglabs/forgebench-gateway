//! Short runs of the tests against the Python gateway. README.md has the long ones.
//! They need the `fb-rust` image, `run.sh` and `--features oracle`.
#![cfg(feature = "oracle")]
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

fn python(script: &str, args: &[&str]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/py");
    let drive = std::env::current_exe().unwrap();
    let drive = drive.parent().and_then(Path::parent).unwrap().join("examples/drive");
    assert!(drive.exists(), "cargo builds the example with the tests");
    let status =
        Command::new("python3").arg(root.join(script)).args(args).env("DRIVE", drive).status();
    assert!(status.unwrap().success(), "{script} {args:?}");
}

#[test]
fn same_answers_calls_and_rows() {
    python("routes.py", &["twin", "1", "5"]);
}
#[test]
fn both_languages_on_one_database() {
    python("routes.py", &["shared", "1", "5"]);
}
#[test]
fn same_checks() {
    python("checks.py", &["1", "15"]);
}
#[test]
fn three_processes_at_once() {
    python("race.py", &["1", "15"]);
}
#[test]
fn killed_while_submitting() {
    python("kill.py", &["230", "290", "torn"]);
}
#[test]
fn single_cases() {
    python("cases.py", &[]);
}
#[test]
fn second_reader() {
    python("rev_p26.py", &[]);
}
