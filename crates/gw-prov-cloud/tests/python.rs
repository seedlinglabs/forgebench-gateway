//! Compares with the Python gateway on generated input. It needs the `fb-rust` image, botocore
//! and the Python sources: see README.md.
//!
//! `P20_COUNT` is the number of cases of each kind, `P20_SEED` the first seed.

mod common;

use gw_golden::{Options, Rulings};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|text| text.parse().ok()).unwrap_or(default)
}

fn oracle(args: &[&str]) -> Vec<String> {
    let mut child = Command::new("python")
        .arg("tests/oracle.py")
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines().map(Result::unwrap).collect();
    assert!(child.wait().unwrap().success());
    lines
}

fn compare(kind: &str) {
    let (seed, count) = (setting("P20_SEED", 1), setting("P20_COUNT", 10_000));
    let lines = oracle(&[kind, &seed.to_string(), &count.to_string()]);
    let (mut cases, mut crashed) = (Vec::new(), 0);
    for line in &lines {
        let case =
            gw_golden::case::parse(Path::new("."), line).unwrap_or_else(|e| panic!("{e}: {line}"));
        if !line.contains("\"note\": \"crash") {
            cases.push(case);
            continue;
        }
        // Python would answer 500. Here it is a refusal, before or after the send.
        crashed += 1;
        let seen = common::run(&case, &case.replies()).unwrap();
        let status = seen.response.unwrap().status;
        assert!(status == 400 || status == 502, "{status}: {line}");
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let now = i64::try_from(now.as_secs()).unwrap();
    let options = Options { clock: Some(now..=now + 3600), random_splits: 2 };
    let rulings = Rulings::load(Path::new("../gw-golden/rulings.toml")).unwrap().without_runner();
    let mut report = gw_golden::replay(&cases, &mut common::run, &rulings, &options);
    // An error text with an unpaired surrogate shows U+FFFD instead of an escape.
    let all = report.findings.len();
    report.findings.retain(|finding| {
        let d = &finding.difference;
        !(d.part.ends_with(".error.message") && d.actual.contains('\u{fffd}'))
    });
    let surrogates = all - report.findings.len();
    let answered = cases.iter().filter(|case| case.response.status == 200).count();
    println!(
        "== {kind}, seed {seed}\n{}Answered: {answered}. Python crashed: {crashed}. Surrogates in errors: {surrogates}.",
        report.text(6)
    );
    let mut shown: Vec<_> = report.findings.iter().collect();
    shown.dedup_by_key(|finding| &finding.case);
    for finding in shown.into_iter().take(3) {
        let line = lines.iter().find(|line| line.contains(&format!("\"{}\"", finding.case)));
        println!("{}", line.map_or("", |line| line.as_str()));
    }
    assert!(report.passed());
}

#[test]
#[ignore = "needs Python"]
fn requests() {
    compare("requests");
}

#[test]
#[ignore = "needs Python"]
fn replies() {
    compare("replies");
}

#[test]
#[ignore = "needs Python"]
fn streams() {
    compare("streams");
}

#[test]
#[ignore = "needs Python"]
fn options() {
    let expected: serde_json::Value = serde_json::from_str(&oracle(&["options"])[0]).unwrap();
    let table = common::registry();
    for (family, model) in [("bedrock", "a"), ("azure", "a"), ("azureai", "a"), ("cohere", "a")] {
        let translator = table.get(gw_types::Family(family), gw_types::Operation::Chat).unwrap();
        assert_eq!(expected[family], serde_json::json!(translator.chat_options(model)), "{family}");
    }
}

/// Patterns recorded for the Blood port of the same checks.
#[test]
#[ignore = "needs ../blood/translate"]
fn patterns() {
    let file = "../../../blood/translate/fixtures/regex.jsonl";
    let text = std::fs::read_to_string(file).unwrap();
    let mut count = 0;
    for line in text.lines() {
        let case: serde_json::Value = serde_json::from_str(line).unwrap();
        let expected = case["expect"].as_str().unwrap();
        let got = gw_prov_cloud::check_pattern(case["pattern"].as_str().unwrap());
        assert!(expected == got || expected.starts_with("crash"), "{line}: {got}");
        count += 1;
    }
    println!("{count} patterns");
}
