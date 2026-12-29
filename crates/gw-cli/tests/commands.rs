//! The commands against the Python gateway, and the few things Python doesn't have.
//!
//! Needs Python with the gateway on PYTHONPATH, and `valkey-server`. GW_CASES
//! sets the cases per section and GW_SEED the sample.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::process::{Command, Output};

const BINARY: &str = env!("CARGO_BIN_EXE_forgebench-gateway");
const MODELS: &str = r#"{"b":"openai/gpt-4o-mini","a":"openai/gpt-4o"}"#;

const DEMO: &str = "Without a token 401\nBuffered reply Echo from gpt-4o-mini: Say hello.\n\
    Streamed reply Echo from gpt-4o-mini: Say hello.\n";

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn differential(section: &str) {
    let setting = |name, default: &str| std::env::var(name).unwrap_or(default.to_owned());
    let output = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/differential.py"))
        .args([BINARY, section, &setting("GW_CASES", "700"), &setting("GW_SEED", "1")])
        .output()
        .expect("python3 must be installed");
    println!("{}", text(&output.stdout));
    assert!(output.status.success(), "{}{}", text(&output.stdout), text(&output.stderr));
}

#[test]
#[ignore = "needs the Python gateway"]
fn keys_match_python() {
    differential("keys");
}

#[test]
#[ignore = "needs the Python gateway"]
fn sqlite_ledgers_match_python() {
    differential("ledger");
}

#[test]
#[ignore = "needs the Python gateway and valkey-server"]
fn valkey_ledgers_match_python() {
    differential("valkey");
}

#[test]
#[ignore = "needs the Python gateway"]
fn checks_match_python() {
    differential("check");
}

/// Only the settings given here, and what a process needs to start.
fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(BINARY);
    command.args(args).env_clear().envs(env.iter().copied());
    for name in ["PATH", "PYTHONPATH"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.output().unwrap()
}

#[test]
fn demo_needs_nothing_from_outside() {
    // The caller's own settings must not matter.
    let ours = run(&["demo"], &[("FORGEBENCH_GATEWAY_MODELS", "{"), ("OPENAI_API_KEY", "sk-real")]);
    assert_eq!(ours.status.code(), Some(0), "{}", text(&ours.stderr));
    assert_eq!(text(&ours.stdout), DEMO);
}

#[test]
#[ignore = "needs the Python gateway"]
fn demo_prints_what_python_prints() {
    let python =
        Command::new("python3").args(["-m", "forgebench_gateway.standalone_demo"]).output();
    assert_eq!(text(&python.unwrap().stdout), DEMO);
}

#[test]
#[ignore = "needs the Python gateway"]
fn compares_a_configuration_with_python() {
    let good = [
        ("FORGEBENCH_GATEWAY_MODELS", MODELS),
        ("FORGEBENCH_GATEWAY_TOKEN", "synthetic-gateway-token"),
        ("OPENAI_API_KEY", "synthetic-provider-key"),
    ];
    let same = run(&["check", "--against-python"], &good);
    assert_eq!(same.status.code(), Some(0), "{}", text(&same.stderr));
    assert_eq!(
        text(&same.stdout),
        "Gateway configuration loaded.\nPython reads this configuration the same way.\n"
    );

    // Both refuse, for the same reason.
    let both = run(&["check", "--against-python"], &good[..2]);
    assert_eq!(both.status.code(), Some(1));
    assert!(text(&both.stdout).contains("the same way"), "{}", text(&both.stderr));

    // A declared difference: this crate can't count this high.
    let huge = [good[0], good[1], good[2], ("FORGEBENCH_GATEWAY_RPM", "99999999999999999999999")];
    let other = run(&["check", "--against-python"], &huge);
    assert_eq!(other.status.code(), Some(1));
    assert!(text(&other.stderr).contains("Differs from Python: Python accepts"));

    let missing = run(&["check", "--against-python", "--python", "/nonexistent"], &good);
    assert_eq!(missing.status.code(), Some(1));
    assert!(text(&missing.stderr).contains("Not compared"));
}

#[test]
#[ignore = "needs the Python gateway and valkey-server"]
fn compares_shared_fingerprints_with_python() {
    let folder = std::env::temp_dir().join(format!("gw-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir(&folder).unwrap();
    std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let path = |name: &str| folder.join(name).to_str().unwrap().to_owned();
    let create = ["create", "--client-id", "é", "--no-models", "--all-operations", "--no-expiry"];
    let (db, out) = (path("keys.db"), path("a.key"));
    let args = [&["keys", "--db", db.as_str()][..], &create, &["--out", out.as_str()]].concat();
    assert_eq!(run(&args, &[]).status.code(), Some(0));
    let policy = format!(
        r#"{{"version":1,"key_db":"{db}","client_teams":{{"é":"t","b":"t"}},
        "client_limits":{{"é":{{"rpm":5}},"b":{{"tpm":9}}}},"team_limits":{{"t":{{"rpm":7}}}},
        "client_model_limits":{{"b":{{"a":{{"rpm":1}}}}}},
        "client_concurrency":{{"é":2,"b":1}},"team_concurrency":{{"t":3}},
        "valkey_limits_namespace":"m","valkey_concurrency_namespace":"s",
        "valkey_idempotency_namespace":"i","valkey_idempotency_max_entries":77}}"#
    );
    std::fs::write(path("policy.json"), policy).unwrap();
    // Nothing listens there. The fingerprints need no connection.
    let env = [
        ("FORGEBENCH_GATEWAY_MODELS", MODELS),
        ("OPENAI_API_KEY", "synthetic-provider-key"),
        ("FORGEBENCH_GATEWAY_POLICY", &path("policy.json")),
        ("FORGEBENCH_GATEWAY_VALKEY_URL", "redis://:synthetic-password@127.0.0.1:1"),
    ];
    let found = run(&["check", "--against-python"], &env);
    let problems = text(&found.stderr);
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(found.status.code(), Some(1));
    assert!(problems.contains("Cannot reach or sign in to Valkey"), "{problems}");
    assert!(!problems.contains("fingerprints"), "{problems}");
    assert!(!problems.contains("synthetic"), "{problems}");
}

/// A server that takes the connection and never answers.
#[test]
fn a_silent_server_is_a_failure_soon() {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("redis://:synthetic@{}", server.local_addr().unwrap());
    let env = [("FORGEBENCH_GATEWAY_VALKEY_URL", url.as_str())];
    let start = std::time::Instant::now();
    let args = ["ledger", "month", "seal", "--namespace", "n", "--month", "2020-01"];
    let output = run(&args, &env);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).starts_with("Cannot manage budget month."));
    assert!(!text(&output.stderr).contains("synthetic"));
    assert!(start.elapsed().as_secs() < 10);
}

#[test]
fn never_repeats_an_argument() {
    let secret = "sk-synthetic-secret";
    for args in [
        &["check", secret][..],
        &[secret],
        &["keys", "--db", "/x", secret],
        &["keys", "--db", secret, "list"],
        &["ledger", secret],
        &["ledger", "month", secret],
        &["ledger", "report", "--namespace", secret, "--day", "x"],
        &["ledger", "sqlite", secret],
        &["demo", secret],
        &["serve", secret],
    ] {
        let output = run(args, &[]);
        assert_ne!(output.status.code(), Some(0), "{args:?}");
        assert!(!(text(&output.stdout) + &text(&output.stderr)).contains(secret), "{args:?}");
    }
}
