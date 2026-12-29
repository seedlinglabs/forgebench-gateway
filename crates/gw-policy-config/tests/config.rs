//! Behaviour that the comparison with Python can't show.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use gw_policy_config::*;
use std::time::Duration;

const MODELS: &str = "FORGEBENCH_GATEWAY_MODELS";

fn load_from(settings: &[(&str, &str)]) -> Result<Config, String> {
    let base = [
        (MODELS, r#"{"chat": "openai/gpt-4o-mini"}"#),
        ("FORGEBENCH_GATEWAY_TOKEN", "gateway-token"),
        ("OPENAI_API_KEY", "provider-key"),
    ];
    let env = |name: &str| {
        let found = settings.iter().chain(&base).find(|(known, _)| *known == name);
        found.map(|(_, value)| (*value).to_owned())
    };
    load(&env).map_err(|error| error.0)
}

#[test]
fn defaults() {
    let config = load_from(&[]).unwrap();
    assert!(config.notices.is_empty());
    assert!(config.budget.is_none() && config.limits.minutes.is_none());
    assert_eq!(config.process.request_timeout, Duration::from_secs(300));
    assert_eq!(config.process.max_attempts, 1);
    assert_eq!(config.process.response_contract, ResponseContract::Enforce);
    assert!(config.access.registered.contains("/v1/chat/completions"));
    let Route::Single(target) = &config.routes["chat"] else { panic!("one target") };
    assert_eq!(target.key.expose(), "provider-key");
}

#[test]
fn retired_settings_are_named_in_a_notice() {
    let config = load_from(&[
        ("FORGEBENCH_GATEWAY_HTTP_TRANSPORT", "aiohttp"),
        ("FORGEBENCH_GATEWAY_JSON_DECODER", "native"),
        ("FORGEBENCH_GATEWAY_TEXT_COUNTER", "native"),
        ("FORGEBENCH_GATEWAY_REQUEST_ENGINE", "native"),
        // Python's aiohttp transport refuses proxies. The native client supports them.
        ("HTTPS_PROXY", "http://user:proxy-password@proxy.example"),
    ])
    .unwrap();
    assert_eq!(config.notices.len(), 4);
    assert!(config.notices.iter().all(|line| line.contains("has no effect")));
    assert!(!format!("{config:?}").contains("proxy-password"));
    for name in ["HTTP_TRANSPORT", "JSON_DECODER", "TEXT_COUNTER", "REQUEST_ENGINE"] {
        let name = format!("FORGEBENCH_GATEWAY_{name}");
        let error = load_from(&[(&name, "mistyped")]).unwrap_err();
        assert!(error.starts_with(&name) && !error.contains("mistyped"), "{error}");
    }
}

#[test]
fn settings_that_python_reads_late_only_warn() {
    let config = load_from(&[
        ("VOICE_MAX_UPLOAD_BYTES", "mistyped"),
        ("VOICE_MAX_AUDIO_SECONDS", " 60 "),
        ("GATEWAY_RESPONSE_CONTRACT", "mistyped"),
    ])
    .unwrap();
    assert_eq!(config.process.voice_max_upload_bytes, None);
    assert_eq!(config.process.voice_max_audio_seconds, Some(60));
    assert_eq!(config.process.response_contract, ResponseContract::Enforce);
    assert_eq!(config.notices.len(), 2);
    assert!(!config.notices.concat().contains("mistyped"));
}

#[test]
fn lowercase_proxy_wins_and_empty_turns_it_off() {
    let set =
        [("HTTP_PROXY", "http://upper"), ("http_proxy", ""), ("NO_PROXY", "a"), ("no_proxy", "b")];
    let proxies = load_from(&set).unwrap().process.proxies;
    assert_eq!(proxies.http, None);
    assert_eq!(proxies.no_proxy.as_deref(), Some("b"));
}

#[test]
fn order_and_groups_follow_the_configuration() {
    let entry = |n: u8, tag: &str| {
        format!(r#"{{"key_env": "FORGEBENCH_DEPLOYMENT_KEY_{n}", "routing_tag": "{tag}"}}"#)
    };
    let entries = [entry(1, "b"), entry(2, "a"), entry(3, "b")].join(",");
    let pool = format!(
        r#"{{"model": "openai/gpt-4o", "strategy": "round_robin", "deployments": [{entries}]}}"#
    );
    let models = format!(r#"{{"z": "openai/gpt-4o", "a": "openai/gpt-4o", "pool": {pool}}}"#);
    let keys = [
        ("FORGEBENCH_DEPLOYMENT_KEY_1", "k1"),
        ("FORGEBENCH_DEPLOYMENT_KEY_2", "k2"),
        ("FORGEBENCH_DEPLOYMENT_KEY_3", "k3"),
    ];
    let settings: Vec<_> = keys.into_iter().chain([(MODELS, models.as_str())]).collect();
    // Tags need a policy with teams.
    assert!(load_from(&settings).unwrap_err().contains("team_deployment_tags"));

    let untagged =
        models.replace(r#", "routing_tag": "a""#, "").replace(r#", "routing_tag": "b""#, "");
    let settings: Vec<_> = keys.into_iter().chain([(MODELS, untagged.as_str())]).collect();
    let config = load_from(&settings).unwrap();
    assert_eq!(config.alias_order, ["z", "a", "pool"]);
    let Route::Pool(pool) = &config.routes["pool"] else { panic!("a pool") };
    assert_eq!(pool.groups(), [(None, vec![0, 1, 2])]);
    let mut tagged = pool.clone();
    for (entry, tag) in tagged.deployments.iter_mut().zip(["b", "a", "b"]) {
        entry.routing_tag = Some(tag.into());
    }
    assert_eq!(tagged.groups(), [(Some("b"), vec![0, 2]), (Some("a"), vec![1])]);
}

#[test]
fn values_outside_the_native_range_are_refused_by_name() {
    let error = load_from(&[("FORGEBENCH_GATEWAY_RPM", "99999999999999999999")]).unwrap_err();
    assert_eq!(error, "Use an integer below 2^64 for FORGEBENCH_GATEWAY_RPM");
}

#[test]
fn deep_and_long_input_is_refused_without_a_crash() {
    for text in ["[".repeat(200_000), format!("{{\"a\": {}}}", "9".repeat(5000))] {
        assert!(load_from(&[(MODELS, &text)]).unwrap_err().starts_with(MODELS));
    }
}

#[test]
fn the_process_environment_must_be_utf8() {
    use std::os::unix::ffi::OsStringExt;
    let exe = std::env::current_exe().unwrap();
    if std::env::var_os("GW_CHILD").is_some() {
        let error = load_process().unwrap_err().0;
        assert_eq!(error, "FORGEBENCH_GATEWAY_TOKEN must be valid UTF-8");
        return;
    }
    let status = std::process::Command::new(exe)
        .args(["--exact", "the_process_environment_must_be_utf8"])
        .env("GW_CHILD", "1")
        .env("FORGEBENCH_GATEWAY_TOKEN", std::ffi::OsString::from_vec(vec![0xff]))
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn the_catalog_is_readable() {
    assert!(catalog().is_chat("openai", "gpt-4o-mini"));
    assert_eq!(catalog().mode("openai", "nothing"), None);
    assert!(catalog().models("anthropic").count() > 10);
}

#[test]
fn a_policy_from_rc5_loads_and_names_the_pipeline_setting() {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let root = std::env::temp_dir().join(format!("gw-policy-pipeline-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let keys = root.join("keys.db");
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&keys).unwrap();
    let policy = root.join("policy.json");
    let text = format!(
        r#"{{"version": 1, "key_db": {keys:?}, "valkey_idempotency_namespace": "a", "valkey_pipeline": true}}"#
    );
    std::fs::write(&policy, text).unwrap();
    let config = load_from(&[
        ("FORGEBENCH_GATEWAY_TOKEN", ""),
        ("FORGEBENCH_GATEWAY_POLICY", policy.to_str().unwrap()),
        ("FORGEBENCH_GATEWAY_VALKEY_URL", "redis://localhost"),
    ])
    .unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(config.notices, ["valkey_pipeline has no effect. You can remove it."]);
}

#[test]
fn holds_are_strict_and_a_mix_is_named() {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let root = std::env::temp_dir().join(format!("gw-policy-holds-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let keys = root.join("keys.db");
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&keys).unwrap();
    let policy = root.join("policy.json");
    let load = |prices: &str| {
        let text = format!(
            r#"{{"version": 1, "key_db": {keys:?}, "budget_db": "{}/spend.db",
                 "client_budgets": {{"a": {{"daily": 5}}}}, "model_prices": {{"openai": {{{prices}}}}}}}"#,
            root.display()
        );
        std::fs::write(&policy, text).unwrap();
        let policy = policy.to_str().unwrap();
        let env = [("FORGEBENCH_GATEWAY_TOKEN", ""), ("FORGEBENCH_GATEWAY_POLICY", policy)];
        load_from(&env).map(|config| config.budget.unwrap())
    };
    let plain = r#""gpt-5": {"text": {"input_per_token": 1, "output_per_token": 2}}"#;
    let budget = load(plain).unwrap();
    let price = &budget.text_prices[&("openai".to_owned(), "gpt-5".to_owned())];
    assert!(price.reserve_max_output);
    assert_eq!((price.max_output_tokens, price.context_window), (Some(128_000), 272_000));
    assert_eq!(price.limit_output_tokens, None);
    assert_eq!(
        budget.describe_holds(),
        [
            "Budget holds: strict: openai/gpt-5; web search refused, no price: openai/gpt-5",
            "Cached input costs the full input price, because no ratio is published: openai/gpt-5",
        ]
    );
    let more = r#", "own": {"text": {"input_per_token": 1, "output_per_token": 2,
        "reserve_max_output": false, "limit_output_tokens": 32000}}"#;
    let lines = load(&format!("{plain}{more}")).unwrap().describe_holds();
    assert_eq!(lines[2], "Output limits of requests are lowered: openai/own (32000 tokens)");
    assert!(lines[3].starts_with("Budgets can be passed") && lines[3].contains("openai/own"));
    for wrong in ["0", "-1", "true", "1.5", "9007199254740992"] {
        let more = more.replace("32000", wrong);
        let error = load(&format!("{plain}{more}")).unwrap_err();
        assert_eq!(error, "Expected a positive integer for limit_output_tokens");
    }
    let sol = r#""gpt-6.2-sol": {"text": {"input_per_token": 2, "output_per_token": 10 MORE}}"#;
    let with = |more: &str| load(&sol.replace(" MORE", more));
    let lines = with("").unwrap().describe_holds();
    assert_eq!(lines[1], "Cached input costs the provider's published ratios: openai/gpt-6.2-sol");
    let long = "Long prompts have higher prices: openai/gpt-6.2-sol (above 272000 tokens)";
    assert_eq!(lines[2], long);
    let key = ("openai".to_owned(), "gpt-6.2-sol".to_owned());
    let own = r#", "cache_read_per_token": 1, "cache_write_short_per_token": 3,
        "cache_write_long_per_token": 5, "long_prompt_tokens": 9,
        "long_prompt_input_per_token": 4, "long_prompt_output_per_token": 15"#;
    let budget = with(own).unwrap();
    let price = &budget.text_prices[&key];
    let per_token = |p: &TokenPrices| {
        [p.read, p.input, p.write_short, p.write_long, p.output].map(|n| n / p.scale)
    };
    assert_eq!(per_token(&price.tokens), [1, 2, 3, 5, 10]);
    let (above, more) = price.long_prompt.unwrap();
    assert_eq!((above, per_token(&more)), (9, [2, 4, 6, 10, 15]));
    assert!(price.writes_unasked && price.cache_prices == CachePrices::Policy);
    let long = r#", "long_prompt_tokens": 5, "long_prompt_input_per_token": 1,
        "long_prompt_output_per_token": 10"#;
    for (wrong, why) in [
        (r#", "cache_read_per_token": 3"#, "cache_read_per_token is above input_per_token"),
        (r#", "cache_write_short_per_token": 1"#, "A cache write is below input_per_token"),
        (
            r#", "cache_write_short_per_token": 5, "cache_write_long_per_token": 4"#,
            "cache_write_long_per_token is below",
        ),
        (r#", "cache_read_per_token": 0.2"#, "Expected a nonnegative integer for cache_read"),
        (r#", "long_prompt_tokens": 5"#, "Set long_prompt_tokens, long_prompt_input_per_token"),
        (long, "Prices for long prompts are below"),
    ] {
        let error = with(wrong).unwrap_err();
        assert!(error.starts_with(why), "{error}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn web_search_is_forbidden_by_client_or_alias() {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let root = std::env::temp_dir().join(format!("gw-policy-search-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let keys = root.join("keys.db");
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&keys).unwrap();
    let policy = root.join("policy.json");
    let load = |forbidden: &str| {
        let text =
            format!(r#"{{"version": 1, "key_db": {keys:?}, "web_search_forbidden": {forbidden}}}"#);
        std::fs::write(&policy, text).unwrap();
        let policy = policy.to_str().unwrap();
        load_from(&[("FORGEBENCH_GATEWAY_TOKEN", ""), ("FORGEBENCH_GATEWAY_POLICY", policy)])
            .map(|config| config.tools.no_search)
    };
    let ban = load(r#"{"clients": ["alice"]}"#).unwrap();
    assert!(ban.covers(Some("alice"), "chat"));
    assert!(!ban.covers(Some("bob"), "chat") && !ban.covers(None, "chat"));
    let ban = load(r#"{"aliases": ["chat"]}"#).unwrap();
    assert!(ban.covers(Some("bob"), "chat") && ban.covers(None, "chat"));
    for wrong in ["{}", "[]", "true", r#"{"clients": []}"#, r#"{"client": ["a"]}"#] {
        let error = load(wrong).unwrap_err();
        assert!(error.contains("web_search_forbidden"), "{wrong}: {error}");
    }
    // A typing mistake must not leave the search open without a word.
    let error = load(r#"{"aliases": ["chatt"]}"#).unwrap_err();
    assert_eq!(error, "web_search_forbidden must use known model aliases");
    std::fs::remove_dir_all(&root).unwrap();
}
