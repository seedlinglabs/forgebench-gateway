//! Review of P12: the ranges that gw-policy-rules relies on.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use gw_policy_config::*;
use std::sync::atomic::{AtomicU32, Ordering};

fn pool(fields: &str) -> Result<Config, String> {
    let entry =
        |n: u8, more: &str| format!(r#"{{"key_env": "FORGEBENCH_DEPLOYMENT_KEY_{n}"{more}}}"#);
    let models = format!(
        r#"{{"pool": {{"model": "openai/gpt-4o", "strategy": "round_robin", "deployments": [{}, {}]}}}}"#,
        entry(1, fields),
        entry(2, "")
    );
    load(&|name: &str| match name {
        "FORGEBENCH_GATEWAY_MODELS" => Some(models.clone()),
        "FORGEBENCH_GATEWAY_TOKEN" => Some("gateway-token".into()),
        "FORGEBENCH_DEPLOYMENT_KEY_1" => Some("k1".into()),
        "FORGEBENCH_DEPLOYMENT_KEY_2" => Some("k2".into()),
        _ => None,
    })
    .map_err(|error| error.0)
}

/// P12 holds `order` as `i64`.
#[test]
fn order_outside_64_bits_is_refused() {
    for order in [i128::from(i64::MIN), -1, 0, i128::from(i64::MAX)] {
        assert!(pool(&format!(r#", "order": {order}"#)).is_ok(), "{order}");
    }
    for order in [i128::from(i64::MIN) - 1, i128::from(i64::MAX) + 1, i128::MIN, i128::MAX] {
        let error = pool(&format!(r#", "order": {order}"#)).err();
        assert_eq!(error.as_deref(), Some("Deployment 1 order is out of range"), "{order}");
    }
}

#[test]
fn pool_limits_outside_64_bits_are_refused() {
    for field in ["rpm", "tpm", "max_parallel_requests", "max_input_tokens"] {
        assert!(pool(&format!(r#", "{field}": {}"#, u64::MAX)).is_ok(), "{field}");
        for value in [
            "18446744073709551616",
            "340282366920938463463374607431768211456",
            "1.0",
            "true",
            "-1",
            "0",
        ] {
            assert!(pool(&format!(r#", "{field}": {value}"#)).is_err(), "{field} {value}");
        }
    }
}

#[test]
fn prices_outside_the_ledger_range_are_refused() {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let attempt = |provider: &str, price: &str, value: &str| {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rev-p12-{}-{n}", std::process::id()));
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&dir)
            .unwrap();
        let path = dir.join("policy.json");
        let text = format!(
            r#"{{"version": 1, "key_db": "{0}/keys.db", "budget_db": "{0}/budget.db",
                "client_budgets": {{"c": {{"daily": 5}}}},
                "model_prices": {{"{provider}": {{"m": {1}}}}}}}"#,
            dir.display(),
            price.replace('#', value)
        );
        for (file, text) in [("policy.json", text.as_str()), ("keys.db", "")] {
            let mut options = std::fs::OpenOptions::new();
            std::os::unix::fs::OpenOptionsExt::mode(options.write(true).create_new(true), 0o600);
            std::io::Write::write_all(&mut options.open(dir.join(file)).unwrap(), text.as_bytes())
                .unwrap();
        }
        let path = path.to_str().unwrap().to_owned();
        let result = load(&|name: &str| match name {
            "FORGEBENCH_GATEWAY_MODELS" => Some(r#"{"chat": "openai/m"}"#.into()),
            "OPENAI_API_KEY" => Some("provider-key".into()),
            "FORGEBENCH_GATEWAY_POLICY" => Some(path.clone()),
            _ => None,
        });
        std::fs::remove_dir_all(&dir).unwrap();
        result.map(|config| config.budget.is_some()).map_err(|error| error.0)
    };
    for price in [
        r#"{"text": {"input_per_token": #, "output_per_token": 1}}"#,
        r#"{"text": {"input_per_token": 1, "output_per_token": #}}"#,
        r#"{"embeddings_input_per_token": #}"#,
        r#"{"speech_per_character": #}"#,
    ] {
        for fits in ["0", "170141183460469231731687303715884105727"] {
            assert_eq!(attempt("openai", price, fits), Ok(true), "{price} {fits}");
        }
        for bad in [
            "170141183460469231731687303715884105728",
            "340282366920938463463374607431768211455",
            "340282366920938463463374607431768211456",
            "-1",
            "1.0",
            "1e3",
            "true",
            "null",
            "\"3\"",
        ] {
            let error = attempt("openai", price, bad).unwrap_err();
            assert!(
                ["integer below 2^127 for model_prices", "onnegative"]
                    .iter()
                    .any(|r| error.contains(r)),
                "wrong reason: {error}"
            );
        }
    }
}
