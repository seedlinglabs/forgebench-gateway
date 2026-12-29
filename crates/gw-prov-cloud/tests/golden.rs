//! Replays the golden corpus. It covers every stage that a translator is responsible for. Cases
//! that Python ends elsewhere are listed, not compared.

mod common;

use common::{elsewhere, run, unscripted};
use gw_golden::case::{End, Sensitive};
use gw_golden::{Case, Options, Exceptions};
use gw_types::{Destination, Family, Secret, Target};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Marked `split_sensitive` in the corpus: Python drops the events before the damage because they
/// came in the same read. Here they are delivered at every cut.
const DEPENDS_ON_THE_CUT: [&str; 1] = ["bedrock/chat/stream/bad-checksum"];

/// The corpus. `GW_GOLDEN` can name another copy with the same layout.
fn root() -> PathBuf {
    std::env::var_os("GW_GOLDEN")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden"), PathBuf::from)
}

#[test]
fn golden_corpus() {
    let root = root();
    let exceptions = Exceptions::load(&root.join("exceptions.toml")).unwrap().without_runner();
    let now = i64::try_from(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
    )
    .unwrap();
    let options = Options { clock: Some(now..=now + 600), ..Options::default() };
    let mut failed = false;
    for family in ["bedrock", "azure", "azureai", "cohere"] {
        let cases = gw_golden::load_all(&root.join("corpus"), &format!("{family}/chat/*")).unwrap();
        let full = std::env::var_os("GW_GOLDEN").is_none();
        assert!(!full || cases.len() > 300, "{family}: {} cases", cases.len());
        let bare = cases.iter().filter(|case| unscripted(case)).count();
        let mut others = BTreeMap::<&str, usize>::new();
        for message in cases.iter().filter_map(elsewhere) {
            *others.entry(message).or_default() += 1;
        }
        let report = gw_golden::replay(&cases, &mut run, &exceptions, &options);
        println!("== {family}\n{}Decided elsewhere: {others:?}", report.text(4));
        println!("Recorded without a reply, only the admission is compared: {bare}\n");
        let depends = |id: &str| {
            let marked = |case: &&Case| case.id == id && case.split_sensitive != Sensitive::No;
            DEPENDS_ON_THE_CUT.contains(&id) && cases.iter().any(|case| marked(&case))
        };
        failed |= report.findings.iter().any(|finding| !depends(&finding.case));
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
