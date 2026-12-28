//! Short runs of the comparisons with Python. README.md has the longer ones.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::Path;
use std::process::Command;

/// Returns what the script printed. Whatever keeps it from running is a failure, never a skip.
fn python(arguments: &[&str]) -> String {
    // target/debug/deps/THIS and target/debug/examples/drive.
    let this = std::env::current_exe().unwrap();
    let drive = this.parent().unwrap().parent().unwrap().join("examples/drive");
    assert!(drive.exists(), "`cargo test` builds the driver. With --test, add --example drive");
    // The build image has no `cryptography` package, so its stand-in comes first. A real one is
    // used if CRYPTOGRAPHY names its folder. The gateway is found by path or by PYTHONPATH.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fernet = std::env::var_os("CRYPTOGRAPHY").map(Into::into);
    let mut paths = vec![fernet.unwrap_or_else(|| root.join("tests/py/shim"))];
    paths.push(root.join("../../../wt-rc5-apps"));
    paths.extend(std::env::split_paths(&std::env::var_os("PYTHONPATH").unwrap_or_default()));
    let done = Command::new("python3")
        .env("PYTHONPATH", std::env::join_paths(paths).unwrap())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .args(arguments)
        .env("DRIVE", drive)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    assert!(done.status.success(), "{}{}", text(&done.stdout), text(&done.stderr));
    text(&done.stdout)
}

#[test]
fn random_sequences_equal_python() {
    let seed = std::env::var("P26_SEED").unwrap_or("1".into());
    let count = std::env::var("P26_SEQUENCES").unwrap_or("300".into());
    let report = python(&["tests/py/differential.py", &seed, &count]);
    println!("{report}");
    let compared = format!("\"sequences\": {count},");
    assert!(count != "0" && report.contains(&compared), "not all were compared: {report}");
}
