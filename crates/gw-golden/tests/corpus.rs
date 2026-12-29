//! Checks on the corpus itself, and on the replayer with subjects whose answers are known.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gw_golden::case::{Accounting, Outcome, Sensitive};
use gw_golden::{
    Case, Observed, Options, Proof, Reply, Exceptions, load_all, replay, scan, source, split,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

static CASES: LazyLock<Vec<Case>> =
    LazyLock::new(|| load_all(&root().join("corpus"), "*").expect("the corpus loads"));

fn exceptions() -> Exceptions {
    Exceptions::load(&root().join("exceptions.toml")).expect("the exceptions load")
}

/// A subject that does exactly what was recorded.
fn echo(case: &Case) -> Observed {
    Observed {
        provider: Some(case.provider.iter().map(|e| e.expect.clone()).collect()),
        response: Some(case.response.clone()),
        attempts: Some(case.attempts.clone()),
    }
}

fn check(
    cases: &[Case],
    exceptions: &Exceptions,
    change: impl Fn(&Case, &mut Observed),
) -> gw_golden::Report {
    let mut subject = |case: &Case, _: &[Reply]| {
        let mut seen = echo(case);
        change(case, &mut seen);
        Ok(seen)
    };
    replay(cases, &mut subject, exceptions, &Options { random_splits: 1, clock: None })
}

#[test]
fn every_pair_has_a_buffered_and_a_streamed_case() {
    let ids: BTreeSet<&str> = CASES.iter().map(|c| c.id.as_str()).collect();
    let pairs: BTreeSet<String> = CASES
        .iter()
        .filter(|c| c.id.ends_with("/buffered/minimal"))
        .map(|c| format!("{}/{}", c.family(), c.operation()))
        .collect();
    assert_eq!(pairs.len(), 63);
    for pair in &pairs {
        let streams = ids.contains(format!("{pair}/stream/clean").as_str());
        assert!(streams || ids.contains(format!("{pair}/stream/refused").as_str()), "{pair}");
        if streams {
            for ending in [
                "cut",
                "idle",
                "error",
                "no-usage",
                "repeated-usage",
                "early-usage",
                "bad-json",
                "empty",
            ] {
                assert!(
                    ids.contains(format!("{pair}/stream/{ending}").as_str()),
                    "{pair} {ending}"
                );
            }
        }
    }
    for case in CASES.iter().filter(|c| c.id.ends_with("/buffered/minimal")) {
        assert_eq!((case.response.status, case.provider.len()), (200, 1), "{}", case.id);
    }
}

#[test]
fn the_recording_agrees_with_itself() {
    let report = check(&CASES, &Exceptions::default(), |_, _| {});
    assert!(report.passed(), "{}", report.text(3));
    assert_eq!(report.cases, CASES.len());
}

/// Any change to one byte of anything observed must be reported.
#[test]
fn one_changed_byte_is_always_found() {
    // Every seventh case keeps this fast and still reaches each provider.
    let cases: Vec<Case> = CASES.iter().step_by(7).cloned().collect();
    let flip = |bytes: &mut Vec<u8>| {
        // The last letter or digit is inside a value, never only spacing.
        match bytes.iter().rposition(u8::is_ascii_alphanumeric) {
            Some(at) => bytes[at] = if bytes[at] == b'1' { b'2' } else { b'1' },
            None => bytes.push(b'1'),
        }
    };
    let expect_all =
        |name: &str, applies: &dyn Fn(&Case) -> bool, change: &dyn Fn(&mut Observed)| {
            let cases: Vec<Case> = cases.iter().filter(|c| applies(c)).cloned().collect();
            let report = check(&cases, &Exceptions::default(), |_, seen| change(seen));
            let failed: BTreeSet<&str> = report.findings.iter().map(|f| f.case.as_str()).collect();
            let missed: Vec<&str> =
                cases.iter().map(|c| c.id.as_str()).filter(|id| !failed.contains(id)).collect();
            assert!(!cases.is_empty() && missed.is_empty(), "{name}: {missed:?}");
        };
    expect_all("request body", &|c| !c.provider.is_empty(), &|seen| {
        flip(&mut seen.provider.as_mut().unwrap()[0].body);
    });
    expect_all("request url", &|c| !c.provider.is_empty(), &|seen| {
        seen.provider.as_mut().unwrap()[0].url.push('x');
    });
    expect_all("request key", &|c| !c.provider.is_empty(), &|seen| {
        for (name, value) in &mut seen.provider.as_mut().unwrap()[0].headers {
            if value.contains("golden-key") {
                name.push('x');
            }
        }
    });
    expect_all("response body", &|_| true, &|seen| flip(&mut seen.response.as_mut().unwrap().body));
    expect_all("status", &|_| true, &|seen| seen.response.as_mut().unwrap().status += 1);
    expect_all("prompt", &|c| c.attempts.iter().any(|a| a.call.tokens.is_some()), &|seen| {
        for attempt in seen.attempts.as_mut().unwrap() {
            if let Some(tokens) = &mut attempt.call.tokens {
                tokens.prompt_tokens += 1;
            }
        }
    });
    expect_all(
        "charge",
        &|c| c.accounting == Accounting::Policy && !c.attempts.is_empty(),
        &|seen| {
            let attempt = seen.attempts.as_mut().unwrap().last_mut().unwrap();
            attempt.charged = attempt.charged.map_or(Some(0), |c| c.checked_add(1));
        },
    );
    expect_all("proof", &|c| c.attempts.iter().any(|a| a.outcome.is_some()), &|seen| {
        for attempt in seen.attempts.as_mut().unwrap() {
            if let Some(Outcome { proof, .. }) = &mut attempt.outcome {
                *proof = if *proof == Proof::Unknown { Proof::Unsent } else { Proof::Unknown };
            }
        }
    });
}

#[test]
fn exceptions_demand_their_behaviour() {
    let exceptions = exceptions();
    // Python's own behaviour breaks every exception that applies, and nothing else.
    let python = check(&CASES, &exceptions, |_, _| {});
    let ruled: BTreeSet<&str> = CASES
        .iter()
        .filter(|c| exceptions.applying(c).iter().any(|r| !r.expect.is_empty()))
        .map(|c| c.id.as_str())
        .collect();
    let failed: BTreeSet<&str> = python.findings.iter().map(|f| f.case.as_str()).collect();
    assert!(
        failed.is_subset(&ruled),
        "{:?}",
        failed.difference(&ruled).take(5).collect::<Vec<_>>()
    );
    assert_eq!(python.unused(&exceptions), Vec::<&str>::new());

    // A gateway that follows the exceptions passes.
    let native = check(&CASES, &exceptions, |case, seen| {
        for exception in exceptions.applying(case) {
            for (part, value) in &exception.expect {
                let attempts = seen.attempts.as_mut().unwrap();
                // A part of one of several attempts names it, as in `attempts[1].charged`.
                let named = part.strip_prefix("attempts[").and_then(|rest| rest.split_once("]."));
                let (at, part) =
                    named.map_or((0, part.as_str()), |(at, part)| (at.parse().unwrap(), part));
                match (part, value.as_str()) {
                    ("outcome.proof", "unsent") => {
                        attempts[at].outcome.as_mut().unwrap().proof = Proof::Unsent
                    }
                    ("outcome.proof", "unknown") => {
                        attempts[at].outcome.as_mut().unwrap().proof = Proof::Unknown
                    }
                    ("charged", "0") => attempts[at].charged = Some(0),
                    ("charged", "null") => attempts[at].charged = None,
                    ("attempts.count", "0") => attempts.clear(),
                    ("provider.count", "0") => seen.provider.as_mut().unwrap().clear(),
                    ("response.status", status) => {
                        seen.response.as_mut().unwrap().status = status.parse().unwrap()
                    }
                    other => panic!("teach this test about {other:?}"),
                }
            }
        }
    });
    assert!(native.passed(), "{}", native.text(3));
}

/// A subject that breaks only when an event arrives in pieces, which is the usual parser bug.
#[test]
fn a_subject_that_depends_on_the_splits_is_caught() {
    let of = |wanted: fn(&Case) -> bool| -> Vec<Case> {
        CASES
            .iter()
            .filter(|c| c.streams() && !c.response.body.is_empty() && wanted(c))
            .take(40)
            .cloned()
            .collect()
    };
    let mut subject = |case: &Case, replies: &[Reply]| {
        let mut seen = echo(case);
        if replies != case.replies() {
            let response = seen.response.as_mut().unwrap();
            response.status += 1;
        }
        Ok(seen)
    };
    let options = Options::default();
    let normal = of(|c| c.split_sensitive == Sensitive::No && c.id.ends_with("/stream/clean"));
    let report = replay(&normal, &mut subject, &Exceptions::default(), &options);
    assert_eq!((report.failed, report.runs), (normal.len(), normal.len() * 23));
    // Where Python varies too, the same subject passes, but only outside the recorded chunks.
    let broken = of(|c| c.split_sensitive >= Sensitive::Response);
    assert!(!broken.is_empty());
    assert!(replay(&broken, &mut subject, &Exceptions::default(), &options).passed());
    let clean: Vec<&str> = CASES
        .iter()
        .filter(|c| c.split_sensitive != Sensitive::No && c.id.ends_with("/stream/clean"))
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(clean, Vec::<&str>::new());
}

#[test]
fn splits_keep_every_byte() {
    for case in CASES.iter().filter(|c| c.streams()) {
        for reply in case.replies() {
            let Reply::Answer { chunks, .. } = reply else { continue };
            let whole = chunks.concat();
            for split in split::all(20) {
                let cut = split.chunks(&chunks);
                assert_eq!(cut.concat(), whole, "{} {split}", case.id);
                assert!(split == split::Split::Recorded || cut.iter().all(|c| !c.is_empty()));
            }
        }
    }
}

#[test]
fn nothing_looks_like_a_key() {
    for directory in ["corpus", "strict", "python"] {
        assert_eq!(scan::directory(&root().join(directory)).unwrap(), []);
    }
}

/// `python/sources.txt` names each Python package that cases were recorded from, by its digest.
/// `PYTHON_GATEWAY=DIR` checks that this one is among them.
#[test]
fn every_case_names_its_python_source() {
    let list = std::fs::read_to_string(root().join("python/sources.txt")).unwrap();
    let sources: Vec<_> = list.lines().filter_map(|line| line.split_once(' ')).collect();
    for (digest, name) in &sources {
        assert!(CASES.iter().any(|case| case.python == *digest), "no case is from {name}");
    }
    let known = |case: &&Case| sources.iter().any(|(digest, _)| *digest == case.python);
    let unknown = CASES.iter().find(|case| !known(case)).map(|case| &case.id);
    assert_eq!(unknown, None, "Add its source to python/sources.txt");
    let Some(gateway) = std::env::var_os("PYTHON_GATEWAY") else {
        eprintln!("PYTHON_GATEWAY is not set, so no source was checked against its digest");
        return;
    };
    let digest = source::digest(&Path::new(&gateway).join("forgebench_gateway")).unwrap();
    assert!(sources.iter().any(|(known, _)| *known == digest), "Python changed. Record again");
}

/// Older recordings of our own 400 on Messages lack Anthropic's envelope. The gateway may add
/// exactly that, there and nowhere else.
#[test]
fn only_the_envelope_may_be_added_to_a_bare_refusal() {
    const WRAPPED: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":""#;
    let bare = |case: &Case| {
        let path = &*case.request.path;
        case.provider.is_empty()
            && case.response.status == 400
            && case.response.body.starts_with(br#"{"error":{"message":""#)
            && case.response.body.ends_with(br#""}}"#)
            && (path == "/v1/messages" || path == "/v1/messages/count_tokens")
    };
    let cases: Vec<Case> = CASES.iter().filter(|case| bare(case)).cloned().collect();
    assert_eq!(cases.len(), 144);
    let wrapped = |case: &Case, start: &str| {
        let text = String::from_utf8(case.response.body.clone()).unwrap();
        text.replacen(r#"{"error":{"message":""#, start, 1).into_bytes()
    };
    let with = |start: &str| {
        check(&cases, &Exceptions::default(), |case, seen| {
            seen.response.as_mut().unwrap().body = wrapped(case, start);
        })
        .failed
    };
    assert_eq!(with(WRAPPED), 0);
    assert_eq!(with(&WRAPPED.replace("invalid_request_error", "api_error")), cases.len());
    assert_eq!(with(&WRAPPED.replace(r#""message":""#, r#""message":"x"#)), cases.len());
    assert_eq!(
        with(&WRAPPED.replace(r#"{"type":"error","#, r#"{"type":"error","detail":"","#)),
        cases.len()
    );
    let other: Vec<Case> = CASES
        .iter()
        .filter(|case| case.id.starts_with("anthropic/chat/") && case.response.status == 400)
        .filter(|case| case.response.body.starts_with(br#"{"error":{"message":""#))
        .cloned()
        .collect();
    let elsewhere = check(&other, &Exceptions::default(), |case, seen| {
        seen.response.as_mut().unwrap().body = wrapped(case, WRAPPED);
    });
    assert!(!other.is_empty() && elsewhere.failed == other.len());
}
