//! Attacks on tool rules, pools and prices that the comparison with Python does not name.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gw_policy_rules::{types::*, *};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

fn json(text: &str) -> Value {
    fn from(v: serde_json::Value) -> Value {
        match v {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(b),
            serde_json::Value::Number(n) => Value::Number(Number::new(&n.to_string()).unwrap()),
            serde_json::Value::String(s) => Value::String(s),
            serde_json::Value::Array(a) => Value::Array(a.into_iter().map(from).collect()),
            serde_json::Value::Object(o) => {
                Value::Object(o.into_iter().map(|(k, v)| (k, from(v))).collect())
            }
        }
    }
    from(serde_json::from_str(text).unwrap())
}

const LOOKALIKES: [&str; 12] = [
    "Read",
    "READ",
    " read",
    "read ",
    "read\\n",
    "read\\u0000",
    "re\\u200bad",
    "\\uff52ead",
    "r\\u0435ad",
    "\\u001fread",
    "read\\u0301",
    "",
];

#[test]
fn lookalike_tools_never_pass() {
    let allowed = BTreeSet::from(["read".to_string()]);
    let call = |name: &str| {
        format!(
            r#"{{"id":"c","type":"function","function":{{"name":"{name}","arguments":"{{}}"}}}}"#
        )
    };
    let offer = r#"{"type":"function","function":{"name":"read"}}"#;
    let ok = |body: &str| request_tools(&json(body), &allowed).is_ok();
    // An escaped spelling is the same name, once decoded.
    assert!(ok(
        r#"{"tools":[{"type":"function","function":{"name":"\u0072ead"}}]}"#
    ));
    for bad in LOOKALIKES.into_iter().chain(["shell"]) {
        let bodies = [
            format!(r#"{{"tools":[{offer},{{"type":"function","function":{{"name":"{bad}"}}}}]}}"#),
            format!(
                r#"{{"tools":[{offer}],"messages":[{{"role":"assistant","tool_calls":[{}]}}]}}"#,
                call(bad)
            ),
            format!(
                r#"{{"tools":[{offer}],"tool_choice":{{"type":"function","function":{{"name":"{bad}"}}}}}}"#
            ),
            format!(
                r#"{{"tools":[{offer}],"messages":[{{"role":"assistant","tool_calls":[{}]}},{{"role":"tool","tool_call_id":"c","name":"{bad}"}}]}}"#,
                call("read")
            ),
            format!(
                r#"{{"tools":[{offer}],"messages":[{{"role":"assistant","function_call":{{"name":"{bad}"}}}}]}}"#
            ),
        ];
        for body in bodies {
            assert!(!ok(&body), "{body}");
        }
        let reply = format!(
            r#"{{"choices":[{{"message":{{"role":"assistant"}}}},{{"finish_reason":"stop","message":{{"role":"assistant","tool_calls":[{}]}}}}]}}"#,
            call(bad)
        );
        assert!(
            check_response_tools(&json(&reply), &allowed).is_err(),
            "{reply}"
        );
        let rule = format!(r#"{{"m":["{bad}"]}}"#);
        if bad != "shell" && bad != "Read" && bad != "READ" {
            assert!(
                compile_tool_allowlists(Some(&json(&rule)), ["m"]).is_err(),
                "{rule}"
            );
        }
    }
    for body in [
        format!(r#"{{"tools":[{offer}],"functions":[]}}"#),
        format!(r#"{{"tools":[{offer}],"function_call":null}}"#),
        format!(
            r#"{{"tools":[{offer}],"tool_choice":{{"type":"allowed_tools","allowed_tools":{{"tools":[]}}}}}}"#
        ),
        r#"{"tools":[{"type":"custom","custom":{"name":"read"}}]}"#.into(),
        r#"{"tools":null}"#.into(),
        r#"{"tools":[{"type":"Function","function":{"name":"read"}}]}"#.into(),
    ] {
        assert!(!ok(&body), "{body}");
    }
}

fn call(op: Operation, family: &'static str, model: &str) -> Call {
    Call {
        op,
        alias: "alias".into(),
        family: Family(family),
        upstream_model: model.into(),
        stream: false,
        prompt_tokens: 10,
        completion_tokens: 10,
        bound: PromptBound::default(),
        requested_output: Some(10),
        full_input: None,
        units: Some((UnitKind::Tokens, 10)),
    }
}

#[test]
fn a_missing_or_foreign_price_is_never_free() {
    let mut book = PriceBook::default();
    let flat = TextPrice::Flat(TextRates {
        input_per_token: 3,
        output_per_token: 5,
        reserve_max_output: false,
    });
    book.text.insert(("openai".into(), "m".into()), flat);
    book.embeddings
        .insert(("openai".into(), "e".into()), EmbeddingPrice(2));
    book.speech
        .insert(("openai".into(), "s".into()), SpeechPrice(2));
    use Operation::*;
    let all = [
        Chat,
        Messages,
        CountTokens,
        Responses,
        InputTokens,
        Compact,
        Embeddings,
        Rerank,
        Moderations,
        Ocr,
        Speech,
        Transcriptions,
        Translations,
        ImageGenerations,
        ImageEdits,
    ];
    for op in all {
        for (family, model) in [
            ("azure", "m"),
            ("openai", "M"),
            ("openai", "m "),
            ("openai", "alias"),
            ("m", "openai"),
            ("openai", "e"),
            ("openai", "s"),
            ("openai", "m"),
        ] {
            let call = call(op, family, model);
            let priced = matches!(
                (op, family, model),
                (Chat | Messages | Responses | Compact, "openai", "m")
                    | (Embeddings, "openai", "e")
            );
            assert_eq!(
                book.estimate(&call).is_ok(),
                priced,
                "{op:?} {family} {model}"
            );
            let proof = Proof::Final(TokenUsage {
                prompt: 7,
                ..TokenUsage::default()
            });
            let paid = book.charge(
                &call,
                &Outcome {
                    state: State::Complete,
                    status: Some(200),
                    proof,
                },
            );
            assert!(
                paid != Charge::Exact(Units::ZERO),
                "{op:?} {family} {model}"
            );
        }
    }
}

#[test]
fn every_small_usage_charges_like_a_token_by_token_bill() {
    let rates = MessagesRates {
        normal: 100,
        read: 10,
        short: 125,
        long: 200,
        output: 500,
    };
    let cached = CachedRates {
        normal: 100,
        read: 10,
        output: 500,
    };
    let messages = call(Operation::Messages, "anthropic", "m");
    let chat = call(Operation::Chat, "openai", "m");
    let mut exact = 0;
    for n in 0..5u32.pow(6) {
        let d = |i: u32| u128::from(n / 5u32.pow(i) % 5);
        let (prompt, completion, read, short, long, writes) = (d(0), d(1), d(2), d(3), d(4), d(5));
        let usage = json(&format!(
            r#"{{"prompt_tokens":{prompt},"completion_tokens":{completion},"cache_read_input_tokens":{read},"cache_creation_input_tokens":{writes},"prompt_tokens_details":{{"cached_tokens":{read}}},"completion_tokens_details":{{"reasoning_tokens":{long}}}}}"#
        ));
        let split = json(&format!(
            r#"{{"cache_creation":{{"ephemeral_5m_input_tokens":{short},"ephemeral_1h_input_tokens":{long}}}}}"#
        ));
        let seen = TextOutcome {
            usage: Some(&usage),
            messages_evidence: Some(&split),
            ..TextOutcome::default()
        };
        let valid = short + long == writes && read + writes <= prompt;
        let want = if valid {
            exact += 1;
            let bill = [
                (prompt - read - writes, 100),
                (read, 10),
                (short, 125),
                (long, 200),
                (completion, 500),
            ];
            Charge::Exact(Units(bill.iter().map(|(n, p)| n * p).sum()))
        } else {
            Charge::Pending
        };
        assert_eq!(TextPrice::Messages(rates).settle(&messages, &seen), want);
        let want = if read <= prompt && long <= completion {
            Charge::Exact(Units((prompt - read) * 100 + read * 10 + completion * 500))
        } else {
            Charge::Pending
        };
        assert_eq!(TextPrice::OpenAiChat(cached).settle(&chat, &seen), want);
        let proof = text_proof(&chat, &seen);
        assert_eq!(
            TextPrice::OpenAiChat(cached).charge(
                &chat,
                &Outcome {
                    state: State::Complete,
                    status: Some(200),
                    proof
                }
            ),
            want
        );
    }
    assert!(exact > 100);
}

struct Jumpy(AtomicU64);
impl Clock for Jumpy {
    fn mono(&self) -> Duration {
        Duration::from_nanos(self.0.load(SeqCst))
    }
    fn wall(&self) -> f64 {
        f64::NAN
    }
}

/// A clock that breaks its contract must not panic, leak a place or pass a limit for ever.
#[test]
fn clock_jumps_leave_the_pool_usable() {
    for strategy in Strategy::ALL {
        for seed in 0..200u64 {
            let clock = Arc::new(Jumpy(AtomicU64::new(1 << 40)));
            let replica = Replica {
                weight: Some(1),
                max_parallel_requests: Some(2),
                rpm: Some(5),
                tpm: Some(50),
                ..Replica::default()
            };
            let config = PoolConfig {
                strategy,
                cooldown_seconds: 7,
                allowed_fails: Some(1),
                retry_on_429: false,
                replicas: vec![replica; 3],
            };
            let pool = Pool::new(
                &config,
                false,
                clock.clone(),
                Arc::new(SystemRandom::default()),
            )
            .unwrap();
            let (mut live, mut x) = (Vec::new(), seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            for _ in 0..500 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                clock.0.store(
                    match x % 9 {
                        0 => 0,
                        1 => u64::MAX,
                        _ => x % (1 << 42),
                    },
                    SeqCst,
                );
                match x >> 60 {
                    0..=8 => live.extend(pool.acquire(Some(10), None, None)),
                    9..=11 if !live.is_empty() => live.swap_remove(0).failed(Some(x)),
                    12 if !live.is_empty() => live[0].observe(f64::from_bits(x)),
                    _ => {
                        live.pop();
                    }
                }
                for i in 0..3 {
                    assert!(live.iter().filter(|l| l.index() == i).count() <= 2);
                }
            }
            live.clear();
            clock.0.store(u64::MAX, SeqCst); // Whatever was set can only expire by now, or within an hour.
            let later = pool
                .acquire(Some(10), None, None)
                .err()
                .and_then(PoolRefusal::retry_after);
            assert!(later.is_none_or(|s| s <= 3600), "{later:?}");
        }
    }
}

#[test]
fn a_panic_or_cancelled_task_returns_the_place() {
    let replica = Replica {
        weight: Some(1),
        max_parallel_requests: Some(1),
        ..Replica::default()
    };
    let config = PoolConfig {
        strategy: Strategy::LatencyBased,
        cooldown_seconds: 0,
        allowed_fails: None,
        retry_on_429: false,
        replicas: vec![replica; 2],
    };
    let pool = Pool::new(
        &config,
        false,
        Arc::new(SystemClock::default()),
        Arc::new(SystemRandom::default()),
    )
    .unwrap();
    for _ in 0..5 {
        let lease = pool.acquire(None, None, None).unwrap();
        let future = async move {
            let _held = lease;
            std::future::pending::<()>().await
        };
        drop(future);
        let lease = pool.acquire(None, None, None).unwrap();
        assert!(
            std::thread::spawn(move || {
                let _held = lease;
                std::panic::resume_unwind(Box::new(()))
            })
            .join()
            .is_err()
        );
    }
    let both = [
        pool.acquire(None, None, None),
        pool.acquire(None, None, None),
    ];
    assert!(both.iter().all(Result::is_ok));
}

#[test]
fn a_team_only_gets_its_own_tag() {
    let replica = |tag: &str| Replica {
        weight: Some(1),
        routing_tag: Some(tag.into()),
        ..Replica::default()
    };
    let config = PoolConfig {
        strategy: Strategy::RoundRobin,
        cooldown_seconds: 9,
        allowed_fails: None,
        retry_on_429: false,
        replicas: vec![replica("a"), replica("A"), replica("a"), replica("b")],
    };
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::default());
    let random: Arc<dyn RandomSource> = Arc::new(SystemRandom::default());
    let pools = BTreeMap::from([("m".to_string(), config.bind(&clock, &random).unwrap())]);
    let grant = |tag: Option<&str>| {
        tag.map(|t| ("m".to_string(), t.to_string()))
            .into_iter()
            .collect::<BTreeMap<_, _>>()
    };
    let grants = BTreeMap::from([
        ("t1".to_string(), grant(Some("a"))),
        ("t2".to_string(), grant(Some("A"))),
        ("t3".to_string(), grant(None)),
    ]);
    let members: HashMap<_, _> = [("c1", "t1"), ("c2", "t2"), ("c3", "t3")]
        .map(|(c, t)| (c.to_string(), t.to_string()))
        .into();
    let groups = DeploymentGroups::new(pools, Some(&grants), members).unwrap();
    for (client, want) in [("c1", vec![0, 2]), ("c2", vec![1])] {
        let group = groups.select(Some(client), "m").unwrap().unwrap();
        for _ in 0..50 {
            let lease = group.pool.acquire(None, None, None).unwrap();
            assert!(want.contains(&group.members[lease.index()]));
        }
        assert!(group.pool.acquire(None, None, None).is_ok());
    }
    for client in ["c3", "C1", "c1 ", "t1", ""] {
        assert_eq!(
            groups.select(Some(client), "m").err(),
            Some(GroupError::NotGranted)
        );
    }
    assert_eq!(groups.select(None, "m").err(), Some(GroupError::NoClient));
}
