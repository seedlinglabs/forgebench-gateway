//! Runs tests/interop.py: Python and Rust against one real valkey-server. Skipped where the
//! Python gateway or valkey-server is missing, unless `INTEROP_REQUIRED` is set.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

/// `cargo test --test interop` alone does not build examples, and an old one would pass or fail
/// for the wrong reason.
fn driver() -> &'static PathBuf {
    static DRIVE: OnceLock<PathBuf> = OnceLock::new();
    DRIVE.get_or_init(|| {
        let mut build = Command::new(env!("CARGO"));
        build.current_dir(env!("CARGO_MANIFEST_DIR")).args([
            "build",
            "--quiet",
            "--example",
            "store_valkey_money_drive",
        ]);
        if !cfg!(debug_assertions) {
            build.arg("--release");
        }
        assert!(build.status().unwrap().success());
        let test = std::env::current_exe().unwrap();
        test.parent().unwrap().parent().unwrap().join("examples/store_valkey_money_drive")
    })
}

fn run(case: &str) {
    let paths = std::env::var_os("PYTHONPATH").unwrap_or_default();
    let gateway =
        std::env::split_paths(&paths).any(|path| path.join("forgebench_gateway").is_dir());
    let ready = gateway && Command::new("valkey-server").arg("--version").output().is_ok();
    if !ready {
        assert!(
            std::env::var_os("INTEROP_REQUIRED").is_none(),
            "Needs valkey-server, and the Python gateway on PYTHONPATH"
        );
        eprintln!("Skipped {case}");
        return;
    }
    // Every case uses the same port.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|poison| poison.into_inner());
    let drive = driver();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/interop.py");
    let mut command = Command::new("python3");
    command.arg("-B").arg(script).arg(drive).arg(case);
    if let Ok(seed) = std::env::var("INTEROP_SEED") {
        command.arg(seed);
    }
    assert!(command.status().unwrap().success(), "{case}");
}

macro_rules! cases {
    ($($name:ident)*) => { $(#[test] fn $name() { run(stringify!($name)); })* };
}
cases!(scripts wire urls twins mixed lost frozen rollover allowances overrun transports refusals);
