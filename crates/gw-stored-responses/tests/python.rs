//! Short runs of the comparisons with Python. README.md has the longer ones.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::process::Command;

fn python(arguments: &[&str]) {
    // Cargo builds examples before tests: target/debug/deps/THIS, target/debug/examples/drive.
    let this = std::env::current_exe().unwrap();
    let drive = this.parent().unwrap().parent().unwrap().join("examples/drive");
    let done = Command::new("python3")
        .args(arguments)
        .env("DRIVE", drive)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    assert!(done.status.success(), "{}{}", text(&done.stdout), text(&done.stderr));
    println!("{}", text(&done.stdout));
}

#[test]
fn random_sequences_equal_python() {
    let seed = std::env::var("P26_SEED").unwrap_or("1".into());
    let count = std::env::var("P26_SEQUENCES").unwrap_or("300".into());
    python(&["tests/py/differential.py", &seed, &count]);
}
