//! Exact reuse of buffered OpenAI text Chat (`chat_cache.py`).

use super::headers::{Mode, Sent, reusable};
use super::store::{Key, Store, Turn};
use super::{Filled, Permit, Reused, late, scope};
use crate::query::Query;
use bytes::Bytes;
use gw_policy_config::CacheBounds;
use gw_types::text::is_blank;
use gw_types::{Caller, ConfigError, GatewayError, JsonText, Number, PyStyle, Value, py_dumps};
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

/// The largest integer that every JSON parser reads exactly.
const MAX_COUNT: u64 = (1 << 53) - 1;

type Members = [(String, Value)];

fn only(members: &Members, names: &[&str]) -> bool {
    members.iter().all(|(name, _)| names.contains(&&**name))
}

/// The member, or `None` if it is missing or null.
fn present<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value.get(name).filter(|v| !v.is_null())
}

fn is_text(value: Option<&Value>, text: &str) -> bool {
    value.and_then(Value::as_str) == Some(text)
}

/// A nonempty string that isn't only white space.
fn filled(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|text| !is_blank(text))
}

fn is_zero(number: &Number) -> bool {
    let digits = number.as_str().split(['e', 'E']).next().unwrap_or_default();
    // Python compares the rounded value, so 1e-400 is zero too.
    digits.bytes().all(|c| matches!(c, b'0' | b'.' | b'-')) || number.as_f64() == 0.0
}

fn is_positive_integer(value: &Value) -> bool {
    let number = value.as_number().filter(|n| n.is_int() && !n.as_str().starts_with('-'));
    number.is_some_and(|n| !is_zero(n))
}

/// Whether a request is plain enough for exact reuse: text messages and temperature zero.
pub(super) fn eligible(body: &Value) -> bool {
    const FIELDS: [&str; 6] =
        ["model", "messages", "temperature", "stream", "max_tokens", "max_completion_tokens"];
    const ROLES: [&str; 4] = ["user", "assistant", "system", "developer"];
    let Some(members) = body.as_object().filter(|members| only(members, &FIELDS)) else {
        return false;
    };
    let limits = || members.iter().filter(|(name, _)| name.starts_with("max_"));
    let message = |message: &Value| {
        message.as_object().is_some_and(|m| m.len() == 2)
            && message.get("role").and_then(Value::as_str).is_some_and(|r| ROLES.contains(&r))
            && message.get("content").is_some_and(|c| c.as_str().is_some())
    };
    body.get("temperature").and_then(Value::as_number).is_some_and(is_zero)
        && matches!(body.get("stream"), None | Some(Value::Bool(false)))
        && filled(body.get("model"))
        && limits().count() <= 1
        && limits().all(|(_, limit)| is_positive_integer(limit))
        && body
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| !messages.is_empty() && messages.iter().all(message))
}

fn count(value: Option<&Value>, maximum: u64) -> Option<u64> {
    let number = value?.as_number().filter(|n| n.is_int())?;
    // Python reads "-0" as the integer zero.
    let count = if is_zero(number) { 0 } else { number.as_u64()? };
    (count <= maximum).then_some(count)
}

fn details(usage: &Value, name: &str, fields: &[&str], maximum: u64) -> bool {
    let Some(details) = present(usage, name) else { return true };
    details.as_object().is_some_and(|members| only(members, fields))
        && fields
            .iter()
            .filter_map(|field| present(details, field))
            .all(|n| count(Some(n), maximum).is_some())
        && present(details, "audio_tokens").is_none_or(|n| count(Some(n), 0).is_some())
}

/// The total, if the counters are complete and add up.
fn usage_total(usage: &Value) -> Option<u64> {
    const FIELDS: [&str; 5] = [
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "prompt_tokens_details",
        "completion_tokens_details",
    ];
    const COMPLETION: [&str; 4] = [
        "reasoning_tokens",
        "audio_tokens",
        "accepted_prediction_tokens",
        "rejected_prediction_tokens",
    ];
    usage.as_object().filter(|members| only(members, &FIELDS))?;
    let prompt = count(usage.get("prompt_tokens"), MAX_COUNT)?;
    let completion = count(usage.get("completion_tokens"), MAX_COUNT)?;
    let total = count(usage.get("total_tokens"), MAX_COUNT)?;
    let valid = total == prompt + completion
        && details(usage, "prompt_tokens_details", &["cached_tokens", "audio_tokens"], prompt)
        && details(usage, "completion_tokens_details", &COMPLETION, completion);
    valid.then_some(total)
}

/// One finished choice with plain text.
fn stopped_text(choices: Option<&Value>) -> bool {
    let Some([choice]) = choices.and_then(Value::as_array) else { return false };
    let known = |value: &Value, names: &[&str]| {
        value.as_object().is_some_and(|members| only(members, names))
    };
    let Some(message) = choice.get("message") else { return false };
    let nulls = ["refusal", "tool_calls", "function_call", "audio"];
    let fields =
        ["role", "content", "annotations", "refusal", "tool_calls", "function_call", "audio"];
    known(choice, &["index", "finish_reason", "message", "logprobs"])
        && count(choice.get("index"), 0).is_some()
        && is_text(choice.get("finish_reason"), "stop")
        && present(choice, "logprobs").is_none()
        && known(message, &fields)
        && is_text(message.get("role"), "assistant")
        && filled(message.get("content"))
        && nulls.iter().all(|name| present(message, name).is_none())
        && present(message, "annotations")
            .is_none_or(|a| a.as_array().is_some_and(<[Value]>::is_empty))
}

/// The tokens of a finished reply that may be stored for `alias`, or `None`.
pub(super) fn reusable_tokens(alias: &str, answer: &Value) -> Option<u64> {
    const REQUIRED: [&str; 6] = ["id", "object", "created", "model", "choices", "usage"];
    const OPTIONAL: [&str; 2] = ["system_fingerprint", "service_tier"];
    const TIERS: [&str; 5] = ["auto", "default", "flex", "scale", "priority"];
    let members = answer.as_object()?;
    let valid =
        members.iter().all(|(name, _)| REQUIRED.contains(&&**name) || OPTIONAL.contains(&&**name))
            && REQUIRED.iter().all(|name| answer.get(name).is_some())
            && is_text(answer.get("object"), "chat.completion")
            && is_text(answer.get("model"), alias)
            && filled(answer.get("id"))
            && count(answer.get("created"), MAX_COUNT).is_some()
            && present(answer, "system_fingerprint").is_none_or(|value| filled(Some(value)))
            && present(answer, "service_tier")
                .is_none_or(|tier| tier.as_str().is_some_and(|tier| TIERS.contains(&tier)))
            && stopped_text(answer.get("choices"));
    if valid { usage_total(answer.get("usage")?) } else { None }
}

/// Text completions in memory.
pub struct ChatCache {
    store: Arc<Store>,
    scope: [u8; 32],
}

impl ChatCache {
    /// An empty cache. It fails only without a source of random numbers.
    pub fn new(bounds: &CacheBounds) -> Result<Self, ConfigError> {
        Ok(Self { store: Store::new(bounds), scope: scope()? })
    }

    /// The same storage and bounds for another app in this process. The two share no entry.
    pub fn for_another_app(&self) -> Result<Self, ConfigError> {
        Ok(Self { store: self.store.clone(), scope: scope()? })
    }

    /// Bind one checked Chat request to a [`cacheable_target`](super::cacheable_target).
    ///
    /// `headers` and `raw` are as the client sent them. `restricted` is true if the alias has a
    /// tool allowlist. `None` if this request can't use the cache.
    pub fn request(
        &self,
        caller: &Caller,
        headers: &[(String, Bytes)],
        query: &Query,
        raw: &Bytes,
        restricted: bool,
    ) -> Option<ChatReuse> {
        let client = caller.client.as_deref()?;
        if restricted || query.is_sent() {
            return None;
        }
        let mode = Sent::new(headers).request_mode()?;
        // A repeated key could mean something else to another parser.
        let text = JsonText::client(raw.clone()).ok()?;
        if !eligible(&text.value()) {
            return None;
        }
        Some(ChatReuse {
            store: self.store.clone(),
            request: gw_prov_units::cache_key(&self.scope, &caller.digest, client, raw),
            alias: text.member_value("model")?.as_str()?.to_owned(),
            refresh: mode == Mode::Refresh,
            turn: Mutex::default(),
        })
    }
}

impl fmt::Debug for ChatCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChatCache")
    }
}

#[derive(Default)]
struct Pending {
    key: Key,
    permit: Permit,
}

/// One Chat request and its place in the cache.
pub struct ChatReuse {
    store: Arc<Store>,
    request: Key,
    alias: String,
    refresh: bool,
    turn: Mutex<Pending>,
}

impl ChatReuse {
    /// Look up, or wait for an equal request. Call it once, after admission.
    ///
    /// `upstream` is the body for the provider and `model` its model name there. `contract` is the
    /// name of the active reply check. Each of them separates entries. The future may be dropped
    /// at any time. Then settle with [`CACHE_WAIT_ABANDONED`](super::CACHE_WAIT_ABANDONED).
    ///
    /// # Errors
    /// 504 if the wait used up the time. Its proof releases the hold.
    pub async fn acquire(
        &self,
        upstream: &Bytes,
        model: &str,
        contract: &str,
        deadline: Instant,
    ) -> Result<Reused, GatewayError> {
        let plain = JsonText::client(upstream.clone()).is_ok_and(|text| eligible(&text.value()));
        if !plain {
            return Ok(Reused::Bypass);
        }
        let key: Key = Sha256::new()
            .chain_update(self.request)
            .chain_update(Sha256::digest(contract))
            .chain_update(model)
            .finalize()
            .into();
        let permit = match self.store.acquire(key, self.refresh, deadline).await {
            Turn::Hit(entry) => {
                return Ok(Reused::Hit { body: replay(&entry.payload), delivered: entry.tokens });
            }
            Turn::Late => return Err(late("Chat")),
            Turn::Fill(ticket) => Permit::Owner(ticket),
            Turn::Alone if self.store.coalesce => Permit::None,
            Turn::Alone => Permit::Free,
        };
        *self.turn.lock().unwrap_or_else(PoisonError::into_inner) = Pending { key, permit };
        Ok(Reused::Miss)
    }

    /// End a miss. `None` if there is no settled reply. Only the first call counts.
    pub fn done(&self, reply: Option<Filled<'_>>) {
        let turn = std::mem::take(&mut *self.turn.lock().unwrap_or_else(PoisonError::into_inner));
        if matches!(turn.permit, Permit::None) {
            return;
        }
        // Unlike an embedding, an unusable reply leaves an older entry alone.
        let Some(entry) = reply.and_then(|reply| self.entry(reply)) else { return };
        match turn.permit {
            Permit::Owner(ticket) => ticket.publish(Some(entry)),
            Permit::Free => self.store.set(turn.key, Some(entry)),
            Permit::None => {}
        }
    }

    fn entry(&self, reply: Filled<'_>) -> Option<(Bytes, u64)> {
        // The provider's own text must be unambiguous, not only our copy of it.
        if !reusable(&reply.head.headers) || JsonText::client(reply.raw.clone()).is_err() {
            return None;
        }
        let mut answer = JsonText::client(reply.body.clone()).ok()?.value();
        let tokens = reusable_tokens(&self.alias, &answer)?;
        // Every replay gets its own.
        answer.remove("id");
        answer.remove("created");
        let text = py_dumps(&answer, PyStyle::CompactUnicode).ok()?;
        Some((text.into(), tokens))
    }
}

impl fmt::Debug for ChatReuse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChatReuse")
    }
}

/// The stored reply with a new ID and the current time.
fn replay(stored: &Bytes) -> Bytes {
    let id: u128 = rand::random();
    let created = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_secs());
    let mut body = stored.strip_suffix(b"}").unwrap_or(stored).to_vec();
    let tail = format!(r#","id":"chatcmpl-local-{id:032x}","created":{created}}}"#);
    body.extend_from_slice(tail.as_bytes());
    body.into()
}
