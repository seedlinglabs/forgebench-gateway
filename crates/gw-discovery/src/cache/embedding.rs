//! Exact reuse of OpenAI embeddings (`embedding_cache.py`).

use super::headers::{Mode, Sent, reusable, reusable_embedding};
use super::store::{Key, Store, Turn};
use super::walk::{elements, members};
use super::{Filled, Permit, Reused, late, scope};
use crate::query::Query;
use base64::Engine;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use bytes::Bytes;
use gw_policy_config::CacheBounds;
use gw_types::{Caller, ConfigError, GatewayError, JsonText, Value};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::time::Instant;

/// Python's strict decoder: padding is required, stray low bits are not checked.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical)
        .with_decode_allow_trailing_bits(true),
);

/// What a reply has to look like.
#[derive(Clone, PartialEq, Debug)]
pub(super) struct Expected {
    alias: String,
    rows: usize,
    /// If the client chose the length.
    dimensions: Option<f64>,
    base64: bool,
}

impl Expected {
    pub fn of(request: &JsonText) -> Option<Self> {
        let input = request.member("input")?;
        let input = request.bytes().get(input)?;
        // A list of numbers is one input of token IDs.
        let rows = match elements(input) {
            None => 1,
            Some(mut items) => match items.next() {
                None => 1,
                Some(first) if is_integer(first) => 1,
                Some(_) => 1 + items.count(),
            },
        };
        let dimensions = match request.member_value("dimensions") {
            None | Some(Value::Null) => None,
            Some(Value::Number(number)) => Some(number.as_f64()),
            // Not a length that any reply can have.
            Some(_) => return None,
        };
        let encoding = request.member_value("encoding_format");
        Some(Self {
            alias: request.member_value("model")?.as_str()?.to_owned(),
            rows,
            dimensions,
            base64: encoding.as_ref().and_then(Value::as_str) == Some("base64"),
        })
    }

    /// The tokens of a complete reply without extras, or `None`.
    pub fn tokens(&self, answer: &Bytes) -> Option<u64> {
        let text = JsonText::client(answer.clone()).ok()?;
        let fields = ["object", "model", "data", "usage"];
        let known = text.members().len() == 4 && fields.iter().all(|f| text.member(f).is_some());
        if !known
            || text.member_value("object")?.as_str() != Some("list")
            || text.member_value("model")?.as_str() != Some(&self.alias)
        {
            return None;
        }
        let usage = text.member_value("usage")?;
        let prompt = integer(usage.get("prompt_tokens")?)?;
        if usage.as_object()?.len() != 2 || integer(usage.get("total_tokens")?)? != prompt {
            return None;
        }
        let data = answer.get(text.member("data")?)?;
        let (mut rows, mut length) = (0usize, None);
        for row in elements(data)? {
            let row_length = self.row(row, rows)?;
            let fits = match length {
                None => self.dimensions.is_none_or(|wanted| row_length as f64 == wanted),
                Some(length) => row_length == length,
            };
            if row_length == 0 || !fits {
                return None;
            }
            length = Some(row_length);
            rows += 1;
        }
        (rows == self.rows).then_some(prompt)
    }

    /// The vector's length if the row is exactly as documented.
    fn row(&self, row: &[u8], at: usize) -> Option<usize> {
        let (mut fields, mut index, mut object, mut length) = (0, false, false, None);
        for (name, value) in members(row)? {
            fields += 1;
            match name {
                br#""index""# => index = value == at.to_string().as_bytes(),
                br#""object""# => object = value == br#""embedding""#,
                br#""embedding""# => length = self.dimension(value),
                _ => return None,
            }
        }
        if fields == 3 && index && object { length } else { None }
    }

    fn dimension(&self, vector: &[u8]) -> Option<usize> {
        if self.base64 {
            let quoted = vector.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
            // JSON may escape the slash.
            let raw = if quoted.contains(&b'\\') {
                let plain = JsonText::client(Bytes::copy_from_slice(vector)).ok()?.value();
                BASE64.decode(plain.as_str()?).ok()?
            } else {
                BASE64.decode(quoted).ok()?
            };
            let (floats, rest) = raw.as_chunks::<4>();
            let finite = floats.iter().all(|x| f32::from_le_bytes(*x).is_finite());
            return (rest.is_empty() && finite).then_some(floats.len());
        }
        let mut length = 0;
        for number in elements(vector)? {
            let first = *number.first()?;
            if first != b'-' && !first.is_ascii_digit() {
                return None;
            }
            let value: f64 = std::str::from_utf8(number).ok()?.parse().ok()?;
            if value.abs() > 3.4028235e38 {
                return None;
            }
            length += 1;
        }
        Some(length)
    }
}

fn is_integer(value: &[u8]) -> bool {
    value.iter().all(|c| c.is_ascii_digit() || *c == b'-')
}

fn integer(value: &Value) -> Option<u64> {
    let number = value.as_number().filter(|n| n.is_int())?;
    if number.as_str() == "-0" { Some(0) } else { number.as_u64() }
}

/// Embedding vectors in memory.
pub struct EmbeddingCache {
    store: Arc<Store>,
    scope: [u8; 32],
}

impl EmbeddingCache {
    /// An empty cache. It fails only without a source of random numbers.
    pub fn new(bounds: &CacheBounds) -> Result<Self, ConfigError> {
        Ok(Self { store: Store::new(bounds), scope: scope()? })
    }

    /// The same storage and bounds for another app in this process. The two share no entry.
    pub fn for_another_app(&self) -> Result<Self, ConfigError> {
        Ok(Self { store: self.store.clone(), scope: scope()? })
    }

    /// Bind one checked embeddings request to a [`cacheable_target`](super::cacheable_target),
    /// with the client's own headers and body. `None` if this request can't use the cache.
    pub fn request(
        &self,
        caller: &Caller,
        headers: &[(String, Bytes)],
        query: &Query,
        raw: &Bytes,
    ) -> Option<EmbeddingReuse> {
        let client = caller.client.as_deref()?;
        let sent = Sent::new(headers);
        if sent.has("idempotency-key") || sent.has("pragma") {
            return None;
        }
        let mode = if self.store.coalesce {
            if query.is_sent() {
                return None;
            }
            sent.request_mode()?
        } else {
            sent.cache_mode()?
        };
        let expected = Expected::of(&JsonText::client(raw.clone()).ok()?)?;
        Some(EmbeddingReuse {
            store: self.store.clone(),
            key: gw_prov_units::cache_key(&self.scope, &caller.digest, client, raw),
            expected,
            refresh: mode == Mode::Refresh,
            permit: Mutex::default(),
        })
    }
}

impl fmt::Debug for EmbeddingCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EmbeddingCache")
    }
}

/// One embeddings request and its place in the cache.
pub struct EmbeddingReuse {
    store: Arc<Store>,
    key: Key,
    expected: Expected,
    refresh: bool,
    permit: Mutex<Permit>,
}

impl EmbeddingReuse {
    /// Look up, or wait for an equal request. Call it once, after admission.
    ///
    /// The future may be dropped at any time. Then settle with
    /// [`CACHE_WAIT_ABANDONED`](super::CACHE_WAIT_ABANDONED).
    ///
    /// # Errors
    /// 504 if the wait used up the time. Its proof releases the hold.
    pub async fn acquire(&self, deadline: Instant) -> Result<Reused, GatewayError> {
        let turn = if self.store.coalesce {
            self.store.acquire(self.key, self.refresh, deadline).await
        } else if self.refresh {
            // The old entry stays until the new reply replaces it.
            Turn::Alone
        } else {
            self.store.get(&self.key).map_or(Turn::Alone, Turn::Hit)
        };
        let permit = match turn {
            Turn::Hit(entry) => {
                // Python counts a hit against the minute limits only if requests coalesce.
                let delivered = if self.store.coalesce { entry.tokens } else { 0 };
                return Ok(Reused::Hit { body: entry.payload, delivered });
            }
            Turn::Late => return Err(late("Embedding")),
            Turn::Fill(ticket) => Permit::Owner(ticket),
            Turn::Alone if self.store.coalesce => Permit::None,
            Turn::Alone => Permit::Free,
        };
        *self.permit.lock().unwrap_or_else(PoisonError::into_inner) = permit;
        Ok(Reused::Miss)
    }

    /// End a miss. `model` is the provider's name for the model. `None` if there is no settled
    /// reply. Only the first call counts.
    pub fn done(&self, reply: Option<Filled<'_>>, model: &str) {
        let mut permit = self.permit.lock().unwrap_or_else(PoisonError::into_inner);
        let permit = std::mem::take(&mut *permit);
        let Some(reply) = reply.filter(|reply| reply.head.status == 200) else { return };
        match permit {
            Permit::None => {}
            Permit::Free => self.store.set(self.key, self.entry(reply)),
            // Others may be waiting for it, so the provider has to name the right model.
            Permit::Owner(ticket) => {
                if gw_prov_units::is_from_model(reply.raw, model) {
                    ticket.publish(self.entry(reply));
                }
            }
        }
    }

    fn entry(&self, reply: Filled<'_>) -> Option<(Bytes, u64)> {
        let allowed = reply.body.len() <= self.store.max_bytes
            && reusable_embedding(&reply.head.headers)
            && (!self.store.coalesce || reusable(&reply.head.headers));
        let tokens = if allowed { self.expected.tokens(reply.body)? } else { return None };
        // Its own copy: a slice would keep a larger buffer alive that no bound counts.
        Some((Bytes::copy_from_slice(reply.body), tokens))
    }
}

impl fmt::Debug for EmbeddingReuse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EmbeddingReuse")
    }
}
