//! Send a request with an idempotency key at most once.
//!
//! A claim is permission to send. A crash or a lost reply leaves the claim active for good,
//! because nobody can know whether the request went out. Nothing here reclaims it.
use crate::{
    detached, hex,
    pyjson::{Value, compact},
    random,
    script::{Reply, Script, Scripts},
    sha256, tagged,
    types::*,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use std::{sync::Arc, time::Duration};

pub const SCRIPT: &str = include_str!("scripts/replay.lua");
pub const INSPECT_SCRIPT: &str = include_str!("scripts/replay_inspect.lua");

pub(crate) const MARKER_TTL: Duration = Duration::from_secs(24 * 3600);
pub(crate) const REPLAY_TTL: Duration = Duration::from_secs(3600);
pub(crate) const MAX_BODY: usize = 256 * 1024;
const INSPECT_BATCH: i64 = 128;
const INSPECT_LIMIT: i64 = 10_000;
const INSPECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const INVALID_KEY: ClaimAnswer = ClaimAnswer::Refused {
    status: 400,
    code: "invalid_idempotency_key",
    message: "Idempotency-Key must be one header of 1 to 128 printable ASCII characters.",
};
pub(crate) const FULL: ClaimAnswer = ClaimAnswer::Refused {
    status: 503,
    code: "idempotency_unavailable",
    message: "Idempotency key store is full. Nothing was sent.",
};
pub(crate) const REUSED: ClaimAnswer = ClaimAnswer::Refused {
    status: 409,
    code: "idempotency_key_reused",
    message: "This Idempotency-Key was used with a different request body.",
};
pub(crate) const IN_FLIGHT: ClaimAnswer = ClaimAnswer::Refused {
    status: 409,
    code: "idempotency_key_in_flight",
    message: "A request with this Idempotency-Key is still in progress.",
};
pub(crate) const COMPLETED: ClaimAnswer = ClaimAnswer::Refused {
    status: 409,
    code: "idempotency_key_completed",
    message: "A request with this Idempotency-Key already completed and its response is no longer available.",
};

/// The digests of caller and header, then of the fingerprint. `None` for an invalid header.
pub(crate) fn identity(scope: &str, key: &str, fingerprint: &str) -> Option<([u8; 64], [u8; 32])> {
    let key = key.trim_matches([' ', '\t']);
    if !(1..=128).contains(&key.len()) || !printable(key) {
        return None;
    }
    let mut id = [0; 64];
    id[..32].copy_from_slice(&sha256(scope.as_bytes()));
    id[32..].copy_from_slice(&sha256(key.as_bytes()));
    Some((id, sha256(fingerprint.as_bytes())))
}

fn printable(text: &str) -> bool {
    text.bytes().all(|b| matches!(b, b' '..=b'~'))
}

/// Offline counts of claims that need an operator.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct MarkerCounts {
    pub active: u64,
    pub uncertain: u64,
}

struct Core {
    scripts: Arc<dyn Scripts>,
    script: Script,
    prefix: String,
    budget: u64,
    max_entries: u32,
    policy: [String; 4],
}

pub struct ValkeyReplay {
    core: Arc<Core>,
}

impl ValkeyReplay {
    pub const DEFAULT_MAX_ENTRIES: u32 = 10_000;

    /// `max_replay_bytes` of zero keeps every reply out of Valkey. Both numbers are pinned in
    /// the namespace and must match on every replica.
    pub fn new(
        scripts: Arc<dyn Scripts>,
        namespace: &str,
        max_entries: u32,
        max_replay_bytes: u64,
    ) -> Result<Self, ConfigError> {
        let prefix = tagged("idempotency", namespace)?;
        if max_entries == 0 || max_replay_bytes >= 1 << 53 {
            return Err(ConfigError("Invalid idempotency capacity"));
        }
        let policy = [
            max_entries.to_string(),
            max_replay_bytes.to_string(),
            MARKER_TTL.as_millis().to_string(),
            REPLAY_TTL.as_millis().to_string(),
        ];
        let script = Script::new(SCRIPT);
        let core = Core { scripts, script, prefix, budget: max_replay_bytes, max_entries, policy };
        Ok(Self { core: Arc::new(core) })
    }

    /// Count active claims and unexpired uncertain ones. Stop every writer first. Above
    /// 10,000 markers the answer is `Overflow`. Counts never prove what was sent or billed.
    pub async fn inspect_offline(&self) -> Result<MarkerCounts, StoreError> {
        tokio::time::timeout(INSPECT_TIMEOUT, self.core.inspect())
            .await
            .unwrap_or(Err(StoreError::Unavailable))
    }
}

impl Core {
    async fn run(&self, claim: &Claim, op: &str, extra: Vec<String>) -> Result<Reply, StoreError> {
        let key = hex(&claim.key);
        let keys = ["markers", "deadlines", "charges", &format!("response:{key}")];
        let keys = keys.map(|suffix| format!("{}:{suffix}", self.prefix));
        let mut args = vec![op.to_owned(), key, hex(&claim.fingerprint), hex(&claim.owner)];
        args.extend_from_slice(&self.policy);
        args.extend(extra);
        self.scripts.run(&self.script, &keys, &args).await.map_err(|_| StoreError::Unavailable)
    }

    async fn claim(&self, claim: Claim) -> Result<ClaimAnswer, StoreError> {
        let reply = self.run(&claim, "claim", Vec::new()).await?;
        let answer = match reply {
            Reply::Text(code) => match code.as_slice() {
                b"full" => Some(FULL),
                b"reused" => Some(REUSED),
                b"in_flight" => Some(IN_FLIGHT),
                b"completed" => Some(COMPLETED),
                _ => None,
            },
            Reply::List(items) => match items.as_slice() {
                [Reply::Text(tag), Reply::Text(owner)]
                    if tag == b"claimed" && owner == hex(&claim.owner).as_bytes() =>
                {
                    Some(ClaimAnswer::Claimed(claim))
                }
                [Reply::Text(tag), Reply::Text(sum), Reply::Text(payload)] if tag == b"replay" => {
                    self.stored(&claim, sum, payload).map(ClaimAnswer::Replay)
                }
                _ => None,
            },
            _ => None,
        };
        answer.ok_or(StoreError::Unavailable)
    }

    async fn end(&self, claim: Claim, end: ClaimEnd) -> Result<(), StoreError> {
        let (op, extra) = match end {
            ClaimEnd::Release => ("release", Vec::new()),
            ClaimEnd::Uncertain => ("uncertain", Vec::new()),
            ClaimEnd::CompleteWithoutReply => ("complete", Vec::new()),
            ClaimEnd::Complete(reply) if self.cacheable(&reply) => {
                let payload = encode(&reply);
                let sum = checksum(&claim, &payload);
                ("complete", vec![reply.body.len().to_string(), sum, payload])
            }
            ClaimEnd::Complete(_) => ("complete", Vec::new()),
        };
        match self.run(&claim, op, extra).await? {
            // Stale: someone else settled it, and has the say.
            Reply::Text(code) if code == b"settled" || code == b"stale" => Ok(()),
            _ => Err(StoreError::Unavailable),
        }
    }

    fn cacheable(&self, reply: &StoredReply) -> bool {
        self.budget > 0
            && (200..300).contains(&reply.status)
            && reply.body.len() <= MAX_BODY
            && reply.body.len() as u64 <= self.budget
            && (1..=1024).contains(&reply.mime.len())
            && printable(&reply.mime)
    }

    /// A stored reply that passes its checksum and reads back to the same text.
    fn stored(&self, claim: &Claim, sum: &[u8], payload: &[u8]) -> Option<StoredReply> {
        let payload = std::str::from_utf8(payload).ok()?;
        if payload.len() > 2 * MAX_BODY || sum != checksum(claim, payload).as_bytes() {
            return None;
        }
        let (status, rest) = payload.strip_prefix('[')?.split_once(", \"")?;
        let (body, mime) = rest.strip_suffix("\"]")?.split_once("\", \"")?;
        let mut mime_text = String::with_capacity(mime.len());
        let mut chars = mime.chars();
        while let Some(c) = chars.next() {
            mime_text.push(if c == '\\' { chars.next()? } else { c });
        }
        let body = Bytes::from(STANDARD.decode(body).ok()?);
        let reply = StoredReply { status: status.parse().ok()?, mime: mime_text, body };
        (self.cacheable(&reply) && encode(&reply) == payload).then_some(reply)
    }

    async fn inspect(&self) -> Result<MarkerCounts, StoreError> {
        let script = Script::new(INSPECT_SCRIPT);
        let keys =
            ["markers", "deadlines", "charges"].map(|suffix| format!("{}:{suffix}", self.prefix));
        let (mut total, mut as_of) = (0, 0);
        let mut counts = MarkerCounts::default();
        let mut offset = 0;
        while offset < INSPECT_LIMIT {
            let args = [
                offset.to_string(),
                as_of.to_string(),
                self.policy.join(":"),
                self.policy[0].clone(),
            ];
            let reply = self.scripts.run(&script, &keys, &args).await;
            let page = match reply.map_err(|_| StoreError::Unavailable)? {
                Reply::Text(text) if text == b"limit" => return Err(StoreError::Overflow),
                Reply::List(page) => page,
                _ => return Err(StoreError::Unavailable),
            };
            let [Reply::Int(count), Reply::Int(at), Reply::Int(active), Reply::Int(uncertain)] =
                *page
            else {
                return Err(StoreError::Unavailable);
            };
            let left = INSPECT_BATCH.min(count.saturating_sub(offset));
            if !(0..=INSPECT_LIMIT.min(i64::from(self.max_entries))).contains(&count)
                || !(1..1 << 53).contains(&at)
                || (offset > 0 && (count != total || at != as_of))
                || active < 0
                || uncertain < 0
                || active.saturating_add(uncertain) > left
            {
                return Err(StoreError::Unavailable);
            }
            (total, as_of) = (count, at);
            counts.active += active.unsigned_abs();
            counts.uncertain += uncertain.unsigned_abs();
            offset += INSPECT_BATCH;
            if offset >= total {
                return Ok(counts);
            }
        }
        Err(StoreError::Overflow)
    }
}

/// `json.dumps([status, base64, media_type])` with Python's default separators.
fn encode(reply: &StoredReply) -> String {
    // A string always has JSON text.
    let mime = compact(&Value::text(&reply.mime)).unwrap_or_default();
    format!("[{}, \"{}\", {mime}]", reply.status, STANDARD.encode(&reply.body))
}

fn checksum(claim: &Claim, payload: &str) -> String {
    hex(&sha256([&hex(&claim.key), &hex(&claim.fingerprint), payload].concat().as_bytes()))
}

impl ReplayStore for ValkeyReplay {
    fn claim<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        fingerprint: &'a str,
    ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>> {
        Box::pin(async move {
            let Some((key, fingerprint)) = identity(scope, key, fingerprint) else {
                return Ok(INVALID_KEY);
            };
            let claim = Claim { key, owner: random()?, fingerprint };
            let (core, undo) = (self.core.clone(), self.core.clone());
            // Only a confirmed new claim that never reached the sender is returned.
            detached::run(async move { core.claim(claim).await }, move |answer| {
                Box::pin(async move {
                    if let ClaimAnswer::Claimed(claim) = answer
                        && undo.end(claim, ClaimEnd::Release).await.is_err()
                    {
                        log::error!("Cancelled idempotency write. Reconcile the active claim.");
                    }
                })
            })
            .await
        })
    }

    fn end<'a>(&'a self, claim: Claim, end: ClaimEnd) -> BoxFuture<'a, Result<(), StoreError>> {
        let core = self.core.clone();
        Box::pin(detached::run(async move { core.end(claim, end).await }, detached::keep))
    }
}
