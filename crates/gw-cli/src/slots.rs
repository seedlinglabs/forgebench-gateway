//! `ledger slots`: concurrency tickets in Valkey. Replaces `reconcile_valkey_slots.py`.

use crate::Env;
use crate::request::{Answer, Fields, Refused, amount, is_blank, is_hex, object};
use crate::valkey::{Shared, block_on, connect};
use bytes::Bytes;
use gw_store_valkey_limits::{SlotConfig, SlotTicket, ValkeySlots};
use gw_store_valkey_money::validate_namespace;
use gw_types::{JsonText, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

pub(crate) const HELP: &str = r#"Inspect and release standalone Valkey concurrency tickets offline.

Stop all gateway workers using this namespace and back up the primary. Set
FORGEBENCH_GATEWAY_VALKEY_URL to the deployment's primary in the environment.
For pending, provide a JSON object on stdin.
    {"policy":"/absolute/policy.json","limit":100}

The policy selects the concurrency namespace. Pending returns up to limit
opaque ticket IDs in lexical order (default 100, maximum 1000). More tickets
may remain. Run pending again after explicitly releasing verified tickets.

Independently confirm that the exact ticket's owner has stopped serving and
cannot resume. Age and timeouts are insufficient. Keep evidence privately.
Then pipe the following to the same command with the release action
    {"policy":"/absolute/policy.json","ticket":"<ticket ID>","owner_stopped":true}

The confirmation is an operator attestation. Release reports "released" or
"absent", including on retry after a lost reply. It preserves the policy's
pinned limits. There is no automatic release."#;

const NAMESPACE: &str = "valkey_concurrency_namespace";

/// Every field of policy version 1. An unknown one means that the file is for another version.
const FIELDS: [&str; 43] = [
    "version",
    "key_source",
    "key_db",
    "client_limits_db",
    "idempotency_db",
    "budget_db",
    "team_models",
    "team_operations",
    "client_limits",
    "team_limits",
    "client_concurrency",
    "team_concurrency",
    "client_teams",
    "client_concurrency_dir",
    "client_budgets",
    "team_budgets",
    "model_prices",
    "self_key_info",
    "self_usage_clients",
    "budget_ledger_id",
    "stored_responses",
    "managed_batches",
    "cost_estimate_units_per_usd",
    "response_cost_header",
    "valkey_concurrency_namespace",
    "valkey_budget_namespace",
    "valkey_limits_namespace",
    "valkey_idempotency_namespace",
    "valkey_idempotency_max_entries",
    "valkey_idempotency_max_replay_bytes",
    "valkey_stream_request_ids",
    "valkey_budget_allowances",
    "valkey_pipeline",
    "client_model_limits",
    "team_model_limits",
    "embedding_cache",
    "chat_cache",
    "team_deployment_tags",
    "tool_allowlists",
    "messages_via_chat",
    "checked_chat_streams",
    "checked_messages",
    "web_search_forbidden",
];

/// The namespace that a policy file selects. Loading the whole policy would also need every
/// provider key.
fn namespace(path: &str) -> Answer<String> {
    if !path.starts_with('/') || path.contains('\0') {
        return Err(Refused);
    }
    let path = Path::new(path);
    if !std::fs::metadata(path)?.is_file() {
        return Err(Refused);
    }
    let policy = JsonText::client(Bytes::from(std::fs::read(path)?))?.value();
    let members = policy.as_object().ok_or(Refused)?;
    let has = |name: &str| policy.get(name).is_some();
    let source_ok = match policy.get("key_source") {
        Some(source) => {
            source.as_str() == Some("external")
                && !["key_db", "stored_responses", "managed_batches"].iter().any(|name| has(name))
        }
        None => has("key_db"),
    };
    let version = policy.get("version").map(amount).transpose()?;
    if members.iter().any(|(name, _)| !FIELDS.contains(&name.as_str()))
        || !source_ok
        || version != Some(gw_types::Units(1))
        || has("client_concurrency_dir")
    {
        return Err(Refused);
    }
    let mut capped = false;
    for field in ["client_concurrency", "team_concurrency"] {
        let Some(caps) = policy.get(field) else { continue };
        for (name, cap) in caps.as_object().ok_or(Refused)? {
            if is_blank(name) || name.contains('\0') || !(1..1 << 32).contains(&amount(cap)?.0) {
                return Err(Refused);
            }
            capped = true;
        }
    }
    let name = policy.get(NAMESPACE).and_then(Value::as_str);
    let name = name.filter(|name| capped && validate_namespace(name));
    name.map(str::to_owned).ok_or(Refused)
}

pub(crate) fn run(action: &str, mut fields: Fields, env: Env<'_>) -> Answer<Value> {
    let policy = fields.text("policy")?;
    let mut limit = 100;
    let mut ticket = String::new();
    if action == "pending" {
        if let Some(value) = fields.take("limit") {
            let asked = amount(&value)?.0;
            limit = u16::try_from(asked).ok().filter(|n| (1..=1000).contains(n)).ok_or(Refused)?;
        }
    } else {
        ticket = fields.text("ticket")?;
        if fields.need("owner_stopped")? != Value::Bool(true) || !is_hex(&ticket, 64) {
            return Err(Refused);
        }
    }
    fields.end()?;
    let namespace = namespace(&policy)?;
    let client = connect(env, false)?;
    // Neither operation looks at the caps, so an empty set stands in for them.
    let config = SlotConfig { clients: Some(BTreeMap::new()), ..SlotConfig::default() };
    let slots =
        ValkeySlots::new(Arc::new(Shared(client)), &namespace, config).map_err(|_| Refused)?;
    block_on(async {
        if action == "pending" {
            let tickets = slots.pending(limit).await.map_err(|_| Refused)?;
            let tickets: Vec<Value> = tickets.into_iter().map(|ticket| ticket.0.into()).collect();
            return Ok(object([("tickets", tickets.into())]));
        }
        let released = slots.try_release(&SlotTicket(ticket)).await.map_err(|_| Refused)?;
        Ok(object([("status", if released { "released" } else { "absent" }.into())]))
    })
}
