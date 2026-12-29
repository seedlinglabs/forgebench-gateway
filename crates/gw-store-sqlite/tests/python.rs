//! Short runs of the comparisons with the Python gateway. They need it on PYTHONPATH.

use std::path::Path;
use std::process::Command;

fn python(script: &str, args: &[&str]) {
    python_with(script, args, &[]);
}
fn python_with(script: &str, args: &[&str], env: &[(&str, &str)]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/py");
    let drive = std::env::current_exe().unwrap();
    let drive = drive.parent().and_then(Path::parent).unwrap().join("examples/store_sqlite_drive");
    assert!(drive.exists(), "cargo builds the example with the tests");
    let status = Command::new("python3")
        .arg(root.join(script))
        .args(args)
        .env("DRIVE", drive)
        .envs(env.iter().copied())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .status()
        .unwrap();
    assert!(status.success(), "{script} {args:?}");
}

#[test]
#[ignore = "needs the Python gateway"]
fn same_answers_and_rows() {
    python("differential.py", &["1", "8"]);
}
#[test]
#[ignore = "needs the Python gateway"]
fn one_ledger_at_once() {
    let root = std::env::temp_dir().join(format!("gw-sqlite-mixed-{}", std::process::id()));
    python("mixed.py", &[root.to_str().unwrap(), "8"]);
    let _ = std::fs::remove_dir_all(root);
}
/// Three writers per language and 100 ms for every sync. No native settlement may be lost.
#[test]
#[ignore = "needs the Python gateway"]
fn a_slow_disk() {
    let root = std::env::temp_dir().join(format!("gw-sqlite-slow-{}", std::process::id()));
    let env = [("SLOW_SYNC_MS", "100"), ("WRITERS", "3")];
    python_with("mixed.py", &[root.to_str().unwrap(), "20"], &env);
    let _ = std::fs::remove_dir_all(root);
}
#[test]
#[ignore = "needs the Python gateway"]
fn killed_at_every_step() {
    python("kill.py", &["ledger", "PERSIST", "torn"]);
    python("kill.py", &["keys", "PERSIST", "torn"]);
}
#[test]
#[ignore = "needs the Python gateway"]
fn killed_while_batching() {
    python("crash.py", &["8"]);
}
#[test]
#[ignore = "needs the Python gateway"]
fn revoked_at_the_next_lookup() {
    for mode in ["DELETE", "WAL"] {
        python("revoke.py", &[mode, "300", "1", "3"]);
    }
}
#[test]
#[ignore = "needs the Python gateway"]
fn power_lost_after_an_answer() {
    python("power.py", &[]);
}
