//! Replays the golden corpus. It covers every stage that a translator is responsible for. Cases
//! that Python ends elsewhere are listed, not compared.

mod common;

use common::{elsewhere, run};
use gw_golden::case::End;
use gw_golden::{Options, Rulings};
use gw_types::{Destination, Family, Secret, Target};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// Cases that differ, and why that is not the translator's doing.
const KNOWN: [(&str, &str); 3] = [
    (
        "bedrock/chat/stream/bad-checksum",
        "Python drops the events before the damage if they came in the same read",
    ),
    ("azure/chat/history/specific-fields", "signed Gemini history is converted by the pipeline"),
    ("azure/chat/checked-stream/two-choices", "the check for tool allowlists comes first"),
];

#[test]
fn golden_corpus() {
    let root = Path::new("../gw-golden");
    let rulings = Rulings::load(&root.join("rulings.toml")).unwrap();
    let now = i64::try_from(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
    )
    .unwrap();
    let options = Options { clock: Some(now..=now + 600), ..Options::default() };
    let mut failed = false;
    for family in ["bedrock", "azure", "azureai", "cohere"] {
        let cases = gw_golden::load_all(&root.join("corpus"), &format!("{family}/chat/*")).unwrap();
        assert!(cases.len() > 300, "{family}: {} cases", cases.len());
        let mut others = BTreeMap::<&str, usize>::new();
        for message in cases.iter().filter_map(elsewhere) {
            *others.entry(message).or_default() += 1;
        }
        let report = gw_golden::replay(&cases, &mut run, &rulings, &options);
        println!("== {family}\n{}Decided elsewhere: {others:?}\n", report.text(4));
        let known = |id: &str| KNOWN.iter().any(|(pattern, _)| gw_golden::glob(pattern, id));
        failed |= report.findings.iter().any(|finding| !known(&finding.case));
    }
    assert!(!failed);
}

#[test]
fn a_cut_reply_is_no_answer() {
    // The helper's own rule, so that the corpus test can't pass by accident.
    let request = common::request(br#"{"model":"a","messages":[{"role":"user","content":"x"}]}"#);
    let target = Target {
        family: Family("cohere"),
        model: "m".into(),
        key: Secret::new("k"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(1),
        replicas: Vec::new(),
    };
    let table = common::registry();
    let translator = table.get(Family("cohere"), gw_types::Operation::Chat).unwrap();
    let prepared = translator.prepare(&request.unwrap(), &target).unwrap();
    assert_eq!(common::buffered(prepared, &[], End::Cut).status, 502);
}
