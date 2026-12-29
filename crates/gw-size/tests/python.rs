//! A short differential run against the Python gateway, with overflow checks on. It needs
//! `python3` with the gateway on PYTHONPATH and says so if there is none. The long run is
//! `tests/differential.py`.

use std::path::Path;
use std::process::Command;

#[test]
fn agrees_with_python() {
    let has = Command::new("python3").args(["-c", "import forgebench_gateway, tinytag"]).output();
    if !has.is_ok_and(|out| out.status.success()) {
        eprintln!("skipped: no Python gateway here");
        return;
    }
    // Cargo builds the examples next to the tests.
    let test = std::env::current_exe().expect("own path");
    let binary = test.ancestors().nth(2).map(|dir| dir.join("examples/gwsize")).expect("target");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/differential.py");
    for group in ["text", "scan", "sizes", "caps", "routes", "audio", "media"] {
        let out = Command::new("python3")
            .arg(&script)
            .args(["1", "4", group])
            .env("GW_SIZE_BIN", &binary)
            .output()
            .expect("python3");
        let text = String::from_utf8_lossy(&out.stdout);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{group}: {text} {error}");
    }
}
