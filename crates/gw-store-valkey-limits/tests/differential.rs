//! Runs tests/differential.py, one test per section. It needs Python with the gateway's
//! dependencies and `valkey-server`.
use std::{env, path::PathBuf, process::Command, sync::Mutex};

/// One at a time: each section runs its own server and several processes.
static TURN: Mutex<()> = Mutex::new(());

fn section(name: &str) {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut driver = env::current_exe().expect("test path");
    driver.pop();
    driver.pop();
    driver.push("examples/store_valkey_limits_driver");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/differential.py");
    let status =
        Command::new("python3").arg(script).arg(driver).arg(name).status().expect("python3");
    assert!(status.success(), "{name} differs from Python");
}

#[test]
fn scripts_and_text() {
    section("text");
}
#[test]
fn configurations() {
    section("config");
}
#[test]
fn minute_schedules() {
    section("minutes");
}
#[test]
fn slot_schedules() {
    section("slots");
}
#[test]
fn replay_schedules() {
    section("replay");
}
#[test]
fn memory_schedules() {
    section("memory");
}
#[test]
fn mixed_load() {
    section("load");
}
#[test]
fn crashes() {
    section("crash");
}
