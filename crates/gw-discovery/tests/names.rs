//! Compares the mode and the Chat parameters of model names with Python.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use common::{number, python_lines};
use gw_discovery::{non_chat_mode, supported_params};
use serde_json::json;

#[test]
#[ignore = "needs the Python gateway"]
fn names_match_python() {
    let (count, seed) = (number("GW_CASES", 300) * 20, number("GW_SEED", 1));
    let (mut total, mut modes, mut chats) = (0, 0, 0);
    python_lines("oracle_names.py", &[&count.to_string(), &seed.to_string()], |row| {
        let (family, model) = (row[0].as_str().unwrap(), row[1].as_str().unwrap());
        let (mode, params) = (non_chat_mode(family, model), supported_params(family, model));
        assert_eq!(json!([family, model, mode, params]), row);
        total += 1;
        modes += u32::from(mode.is_some());
        chats += u32::from(params.is_some());
    });
    println!("{total} names, {modes} with a mode, {chats} with Chat parameters");
}

#[test]
#[ignore = "needs the Python gateway"]
fn table_is_current() {
    let output = std::process::Command::new("python3").arg("tests/tables.py").output().unwrap();
    assert!(output.status.success());
    let ours = std::fs::read("src/chat_params_table.rs").unwrap();
    assert!(output.stdout == ours, "Run tests/tables.py > src/chat_params_table.rs");
}
