//! Short runs of the comparisons with the Python gateway. They need it on PYTHONPATH, and
//! `--features oracle`.
#![cfg(feature = "oracle")]
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

fn python(script: &str, args: &[&str]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/py");
    let drive = std::env::current_exe().unwrap();
    let drive = drive.parent().and_then(Path::parent).unwrap().join("examples/batches_drive");
    assert!(drive.exists(), "cargo builds the example with the tests");
    // A stand-in for the `cryptography` package comes first. It needs only OpenSSL's library.
    let mut paths = vec![root.join("shim")];
    paths.extend(std::env::split_paths(&std::env::var_os("PYTHONPATH").unwrap_or_default()));
    let status = Command::new("python3")
        .arg(root.join(script))
        .args(args)
        .env("DRIVE", drive)
        .env("PYTHONPATH", std::env::join_paths(paths).unwrap())
        .status();
    assert!(status.unwrap().success(), "{script} {args:?}");
}

#[test]
#[ignore = "needs the Python gateway"]
fn same_answers_calls_and_rows() {
    python("routes.py", &["twin", "1", "5"]);
}
#[test]
#[ignore = "needs the Python gateway"]
fn both_languages_on_one_database() {
    python("routes.py", &["shared", "1", "5"]);
}
#[test]
#[ignore = "needs the Python gateway"]
fn same_checks() {
    python("checks.py", &["1", "15"]);
}
#[test]
#[ignore = "needs the Python gateway"]
fn three_processes_at_once() {
    python("race.py", &["1", "15"]);
}
#[test]
#[ignore = "needs the Python gateway"]
fn killed_while_submitting() {
    python("kill.py", &["230", "290", "torn"]);
}
#[test]
#[ignore = "needs the Python gateway"]
fn single_cases() {
    python("cases.py", &[]);
}
#[test]
#[ignore = "needs the Python gateway"]
fn outages() {
    python("outages.py", &[]);
}
