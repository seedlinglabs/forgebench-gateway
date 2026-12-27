//! The differential test against the Python gateway.
use std::process::Command;

#[test]
#[ignore = "needs python3 with the gateway on PYTHONPATH"]
fn agrees_with_python() {
    // Cargo builds examples next to the test binaries' directory.
    let exe = std::env::current_exe().unwrap();
    let oracle = exe.parent().and_then(|p| p.parent()).unwrap().join("examples/oracle");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/oracle.py");
    let floats = Command::new("python3").arg(script).arg(&oracle).arg("floats").status().unwrap();
    assert!(floats.success());
    let done = Command::new("python3").arg(script).arg(oracle).args(["0", "20000"]).status().unwrap();
    assert!(done.success());
}
