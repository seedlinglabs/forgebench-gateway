# Interfaces for the native gateway

Code against this file. [PORT_MAP.md](PORT_MAP.md) says what must be ported and why. [WAVES.md](WAVES.md) says who builds what.

**Status:** the Rust below has not been compiled. Task zero in WAVES.md turns it into the `gw-types` crate and corrects this file. After that, a change to any item here needs the agreement of the owner of `gw-types`, because every package depends on it.

The first half of each section states the rule in any language. The Rust makes it exact. Section 12 covers Blood.

## 1. Rules that hold everywhere

1. **Translators do no I/O.** They turn bytes into bytes. This is what makes golden fixtures enough to test them.
2. **Money moves through one owned object.** A `Reservation` is finished once. If it is lost, the hold stays pending. Nothing ever releases money by default.
3. **Only proof changes money.** Settle at zero only with proof that nothing was sent. Charge only from usage the adapter verified. Everything else stays pending.
4. **No hidden context.** Python passes ten values through context variables. Native passes an `AttemptCx`.
5. **Credentials join last.** A translator never sees a key. The client adds it, and masks it in every error.
6. **A body is either spliced or typed, never both.** Section 4 decides which.
7. **Refuse what you can't represent.** Never drop a field silently unless Python does, and then copy the exact rule.
8. **Library code never panics on input.** No `unwrap` on anything that came from a client, provider, store or file.

## 2. Crates

One workspace, one binary named `forgebench-gateway`. Arrows point to what a crate may use. A crate may not use anything to its right.

```text
gw-types <- gw-json <- gw-wire <- gw-size <- gw-providers <- gw-managed <- gw-server <- gw-cli
                                    ^            ^               ^            ^
gw-types <- gw-http ---------------------------------------------+------------+
gw-types <- gw-json <- gw-policy (config, access, pools, prices) +------------+
gw-types <- gw-json <- gw-store (Valkey, SQLite, memory) --------+------------+
gw-golden: test only, may use everything
```

| Crate | Holds | Replaces |
| --- | --- | --- |
| `gw-types` | Everything in sections 3, 5 to 10 that is a type or trait | `results`, `errors`, `contracts` types |
| `gw-json` | Strict scanner, spans, splicing, ordered values, Python-compatible output | `request_json`, C codec |
| `gw-wire` | SSE and AWS event framing, multipart, usage observers, harness views | `streams`, `sse_frame`, `harness_wire`, `usage` |
| `gw-size` | Token estimates, media sizes, vocabularies | `tokens`, `prompt_sizing`, `media_sizing` |
| `gw-http` | HTTP/1.1 server and client, TLS, pools, proxies | `transport`, `workers`, Uvicorn |
| `gw-policy` | Environment, policy file, model catalog, access, pools, prices, tools | `standalone_config`, `policy`, `deployment_pool`, `text_pricing` |
| `gw-store` | Keys, budgets, minutes, slots, replay, evidence | `sqlite_*`, `valkey_*` |
| `gw-providers` | One module per wire format and the client format bridges | `providers/` |
| `gw-managed` | Stored responses, files, batches | `standalone_stored`, `standalone_batches` |
| `gw-server` | Routes, pipeline, attempts, rendering, discovery, caches, metrics | `standalone*`, `execution` |
| `gw-cli` | `serve`, `check`, `keys`, `ledger`, `demo` | module commands |

Allowed dependencies: `tokio`, `bytes`, `httparse`, `memchr`, `simdutf8`, `rustls` with `aws-lc-rs`, `rustls-native-certs`, `rusqlite` (bundled), `sha1`, `sha2`, `hmac`, `aes`, `cbc`, `base64`, `flate2`, `itoa`, `ryu`, `rand`, `mimalloc`. Adding one needs a reason in the pull request. `serde_json` is allowed for the policy file and command output only. It sorts or merges keys and rewrites numbers, so it must not touch request bodies.

## 3. Core types

```rust
use bytes::Bytes;
use std::{fmt, future::Future, ops::Range, pin::Pin, sync::Arc, time::Duration};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Never printed, compared in constant time.
#[derive(Clone)]
pub struct Secret(Arc<str>);
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("Secret(***)") }
}
impl Secret {
    pub fn new(value: &str) -> Self { Self(value.into()) }
    pub fn expose(&self) -> &str { &self.0 }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Operation {
    Chat, Messages, CountTokens, Responses, InputTokens, Compact,
    Embeddings, Rerank, Moderations, Ocr,
    Speech, Transcriptions, Translations, ImageGenerations, ImageEdits,
}

/// The format a client speaks. It decides the shape of errors and replies.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dialect { OpenAi, Anthropic, Google }

/// The provider prefix in FORGEBENCH_GATEWAY_MODELS, such as "openai" or "vertex_express".
/// Interned at startup. Compare by value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Family(pub &'static str);

/// Where the operator sent this family. Clients can never set it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Destination {
    Fixed,
    Azure { resource: String, api_version: Option<String> },
    AzureAi { resource: String },
    Bedrock { region: String },
    Mantle { region: String },
    Vertex { project: String, location: String },
    /// A DNS name. HTTPS on 443 only.
    Customer { host: String },
}

#[derive(Clone, Debug)]
pub struct Target {
    pub family: Family,
    pub model: String,
    pub key: Secret,
    pub destination: Destination,
    pub timeout: Duration,
    /// Ordered Azure replicas. Empty for every other family.
    pub replicas: Vec<Target>,
}

/// The authenticated caller. `None` client means the shared token.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Caller {
    pub client: Option<Arc<str>>,
    pub team: Option<Arc<str>>,
    /// Exact public aliases.
    pub models: Arc<std::collections::HashSet<String>>,
    /// `None` allows every operation except those that need an explicit grant.
    pub operations: Option<Arc<std::collections::HashSet<String>>>,
    pub expires_at: Option<i64>,
    /// SHA-256 of the credential. Used by caches and stored objects. Never logged.
    pub digest: [u8; 32],
}
```

## 4. JSON: when to splice and when to type

### The rule

| Case | Body | Why |
| --- | --- | --- |
| The provider speaks the client's format and only known members change | **Spliced.** Client bytes with small replacements | Fast, and unknown but allowed content keeps its exact form |
| Same format, but a rule must delete or rewrite something inside it | **Typed rebuild** | Many small edits are harder to prove right than one rebuild |
| The provider speaks another format | **Typed** | Nothing of the original survives |
| Managed objects, batches, stored responses | **Typed** | Python validates and re-encodes them |

A translator first asks "is this request plain?" If yes, it returns edits. If not, it rebuilds. A test must show that for every plain request the splice and the rebuild mean the same JSON.

Typical edits are the model name, `stream_options.include_usage` and nothing else. Chat is plain only if all of these hold: every top-level field is on the allow list, no optional field is null, no assistant message carries SDK copies, no tool schema needs cleaning, and the model's rules keep every field.

### Parsing

Client JSON is strict: UTF-8, no duplicate keys at any depth, no trailing data, no NaN, no unpaired surrogate escapes, at most 512 levels. Provider JSON is lenient: the last duplicate wins, but duplicates mark the usage as ambiguous.

```rust
pub struct JsonError { pub at: usize, pub what: &'static str }

/// Text that passed a parser. The only way to get one is `client` or `provider`.
#[derive(Clone)]
pub struct JsonText { text: Bytes, ambiguous: bool }

impl JsonText {
    pub fn client(text: Bytes) -> Result<Self, JsonError> { todo!() }
    pub fn provider(text: Bytes) -> Result<Self, JsonError> { todo!() }
    pub fn bytes(&self) -> &Bytes { &self.text }
    /// A provider reply that repeated a key. It can be forwarded but never priced in a header.
    pub fn ambiguous(&self) -> bool { self.ambiguous }
    /// Span of one top-level member's value.
    pub fn member(&self, name: &str) -> Option<Range<usize>> { todo!() }
    pub fn value(&self) -> Value { todo!() }
}

/// Keeps member order and the source text of numbers.
#[derive(Clone, PartialEq, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

#[derive(Clone, PartialEq, Debug)]
pub struct Number(Box<str>);
impl Number {
    /// True only for Python's `type(x) is int`: no dot, no exponent.
    pub fn is_int(&self) -> bool { todo!() }
    pub fn as_u64(&self) -> Option<u64> { todo!() }
    pub fn as_f64(&self) -> f64 { todo!() }
}

/// Edits to one body. Spans must not overlap.
pub struct Splice { body: Bytes, edits: Vec<(Range<usize>, Bytes)> }
impl Splice {
    pub fn new(body: Bytes) -> Self { Self { body, edits: Vec::new() } }
    pub fn replace(&mut self, span: Range<usize>, with: Bytes) { self.edits.push((span, with)); }
    /// Slices in order, for a vectored write. No copy of the prompt.
    pub fn parts(&self) -> Vec<&[u8]> { todo!() }
    pub fn len(&self) -> usize { todo!() }
}

pub enum Body { Spliced(Splice), Owned(Bytes) }
```

### Output that must match Python

```rust
/// Exact copies of json.dumps. Floats print as repr() prints them.
#[derive(Clone, Copy)]
pub enum PyStyle {
    /// separators=(",", ":"), ASCII, sort_keys. Replay fingerprints, slot policies.
    CanonicalSorted,
    /// separators=(",", ":"), ASCII. Scope names, terms, minute policies.
    Compact,
    /// Default separators ", " and ": ", ASCII. SQLite minute policy, key grants, tool arguments.
    Default,
    /// Default separators, non-ASCII kept. Prompt sizing.
    DefaultUnicode,
    /// separators=(",", ":"), non-ASCII kept. Provider bodies.
    CompactUnicode,
}
pub fn py_dumps(value: &Value, style: PyStyle) -> Result<String, JsonError> { todo!() }
```

`sort_keys` sorts by Unicode code point. Integers keep every digit, and `-0` prints as `0`. Characters above U+FFFF become two `\u` escapes in ASCII styles.

## 5. Calls, usage and proof

`Call` is what admission sees. `Outcome` is what settlement sees. Neither contains prompts, headers or keys.

```rust
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct Units(pub u128);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnitKind { Tokens, Images, AudioSeconds, Characters, Pages }

/// Ceilings that text prices can't cover. Any of them makes a text price unusable.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct PromptBound {
    pub text: u64,
    pub unbounded: bool,
    pub has_media: bool,
    pub cache_writes: bool,
}

#[derive(Clone, Debug)]
pub struct Call {
    pub op: Operation,
    pub alias: Arc<str>,
    pub family: Family,
    pub upstream_model: Arc<str>,
    pub stream: bool,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub bound: PromptBound,
    /// The client's output limit times the number of choices, if there is exactly one.
    pub requested_output: Option<u64>,
    /// Every input token, for a deployment's max_input_tokens. Computed only when needed.
    pub full_input: Option<u64>,
    /// Set for embeddings, speech, images, audio and OCR.
    pub units: Option<(UnitKind, u64)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct TokenUsage {
    pub prompt: u64,
    pub completion: u64,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State { Complete, Failed, Interrupted, Incomplete }

/// The only input to a money decision.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Proof {
    /// No byte can have reached a provider. Settle at zero.
    Unsent,
    /// The adapter verified the final counters. Charge them.
    Final(TokenUsage),
    /// A verified quantity in the call's own unit, such as characters.
    FinalUnits(u64),
    /// Served from a local cache. Charge zero, count these tokens against TPM.
    LocalReplay { delivered: u64 },
    /// Anything else. The hold stays pending.
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub struct Outcome { pub state: State, pub status: Option<u16>, pub proof: Proof }
```

How Python's flags become `Proof`, from `text_pricing.py:276-304` and `execution.py:500-564`:

| Python | `Proof` |
| --- | --- |
| `unsent` | `Unsent` |
| Buffered, counters valid, total equals prompt plus completion, not `usage_unverified` | `Final` |
| Stream with `usage_final` and the same valid counters | `Final` |
| `ChatReplayOutcome` or `local_embedding_tokens` | `LocalReplay` |
| Speech that completed with 2xx | `FinalUnits` |
| Missing, partial, conflicting or repeated usage | `Unknown` |

### Which streams can end as `Final`

| Client route | Families |
| --- | --- |
| Chat | `openai`, `azure` (one usage-only event, nothing after it), `gemini`, `vertex` native Gemini, `vertex_express`, `anthropic`, `bedrock` (the translator proves it) |
| Messages | `anthropic`, `anthropic_compatible` |
| Responses | `openai`, `azure`, `openai_compatible_responses` |
| Everything else | Never. The hold stays pending |

## 6. Translators

One object per wire format and operation. Prepare is called before any money is held, so a refusal here costs the client nothing. Python converts some formats only after admission. There, a request the adapter refuses still uses up one request of the minute limit.

```rust
/// Where the credential goes. The client fills it in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AuthStyle { Bearer, XApiKey, GoogApiKey, XiApiKey, DeepgramToken }

pub struct Outbound {
    pub url: String,
    /// Lowercase names. Never host, content-length, authorization or any key header.
    pub headers: Vec<(&'static str, String)>,
    pub auth: AuthStyle,
    pub body: Body,
}

/// Validated input. `raw` is the client's body, `text` the parsed one.
pub struct ApiRequest {
    pub op: Operation,
    pub alias: Arc<str>,
    pub stream: bool,
    pub text: JsonText,
    /// Set only for multipart uploads.
    pub upload: Option<Upload>,
    /// Only headers a translator may read: anthropic-version, anthropic-beta.
    pub headers: Vec<(String, String)>,
}
pub struct Upload { pub fields: Vec<(String, String)>, pub files: Vec<UploadFile> }
pub struct UploadFile { pub name: String, pub filename: Option<String>, pub mime: Option<String>, pub data: Bytes }

pub struct Prepared {
    pub out: Outbound,
    /// Sized from the body the provider gets, not from the client's.
    pub call: Call,
    pub reply: Box<dyn ReplyReader>,
}

pub trait Translator: Send + Sync {
    /// Checked at startup by `check` and again per request.
    fn supports(&self, model: &str) -> bool;
    /// Pure. Every error here is a 400 with `Sent::No`.
    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError>;
    /// A second body after one specific provider refusal. Only Anthropic uses it, to
    /// retry without old thinking blocks. `sent` is what the provider refused.
    fn recover(&self, _error: &GatewayError, _sent: &[u8]) -> Option<Bytes> { None }
    /// Chat options shown by discovery.
    fn chat_options(&self, _model: &str) -> &'static [&'static str] { &[] }
}

pub struct ReplyHead { pub status: u16, pub headers: Vec<(String, String)> }

pub struct BufferedReply {
    pub status: u16,
    pub mime: &'static str,
    /// Client dialect, alias already restored.
    pub body: Bytes,
    pub outcome: Outcome,
}

pub trait ReplyReader: Send {
    /// A complete 2xx reply.
    fn buffered(self: Box<Self>, head: &ReplyHead, body: Bytes) -> Result<BufferedReply, GatewayError>;
    /// A 2xx event stream.
    fn stream(self: Box<Self>, head: &ReplyHead) -> Box<dyn StreamStage>;
}

/// One step of a stream. Python's `feed` and `finish`.
pub trait StreamStage: Send {
    /// Append what may go on now. Appending nothing is normal.
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError>;
    /// The body ended by itself. The proof is valid only after this returns Ok.
    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError>;
    /// The bytes that end a broken stream in this dialect. Never `[DONE]` or `message_stop`.
    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>);
}

/// (family, operation) to translator. Built once from the table in native.py:372-446.
pub struct Registry { /* private */ }
impl Registry {
    pub fn get(&self, family: Family, op: Operation) -> Option<&dyn Translator> { todo!() }
}
```

### Stream order

Stages run in this order. Each must be able to run without the ones after it.

1. Provider translation to the client's base format.
2. Usage observer. It sees every event, including those hidden later.
3. Reply contract and tool permission check.
4. Removal of the usage-only event, unless the client asked for it.
5. Conversion to Messages or Google format.
6. Write to the client.

A stage that rejects a stream still reads up to 64 KiB, 128 chunks or one second more, so the observer can catch the final usage (`prov/streams.py:49-68`). That remainder is never forwarded.

Settlement happens after `finish` and before the last bytes leave. If the store fails while a buffered call settles, the client gets 503, as today, and the hold stays pending. If the client disconnects, call the client's `close`, then settle with `Unknown`.

## 7. Provider client

```rust
/// Did any request byte possibly reach the provider?
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sent { No, Maybe }

/// One per send. Replaces the context variables in transport.py and budget_evidence.py.
pub struct AttemptCx {
    pub deadline: tokio::time::Instant,
    /// Applies after the first chunk, and only while waiting for the provider.
    pub stream_idle: Option<Duration>,
    /// 1 to 3. Extra tries happen only while `Sent::No`.
    pub max_connects: u8,
    pub allow_recover: bool,
    /// Masked in every error.
    pub secrets: Vec<Secret>,
    /// Written by the client before the first write. Never goes back to `No`.
    pub sent: std::sync::atomic::AtomicBool,
    pub evidence: Evidence,
}

/// The provider's own request ID, kept only if exactly one send had exactly one valid ID.
#[derive(Default)]
pub struct Evidence { /* private */ }
impl Evidence {
    pub fn request_id(&self) -> Option<(&'static str, &str)> { todo!() }
}

pub struct ProviderReply { pub head: ReplyHead, pub body: Box<dyn ProviderBody> }

pub trait ProviderBody: Send {
    /// `None` at a proven end. A cut-off body is an error, never an end.
    fn next<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<Bytes>, GatewayError>>;
    /// Drop the connection unless the body ended cleanly.
    fn close<'a>(&'a mut self) -> BoxFuture<'a, ()>;
}

pub trait ProviderClient: Send + Sync {
    /// Returns only 2xx. Other statuses are errors with a bounded, masked body.
    fn send<'a>(&'a self, out: Outbound, target: &'a Target, cx: &'a AttemptCx)
        -> BoxFuture<'a, Result<ProviderReply, GatewayError>>;
}
```

Fixed behaviour, from `prov/transport.py`: HTTP/1.1, 500 connections per origin, 200 kept for 120 seconds, connect within 5 seconds, no redirects, no cookies, error bodies up to 64 KiB after decompression, gzip and deflate only, `HTTP_PROXY` family and `NO_PROXY` honoured, `SSL_CERT_FILE` and `SSL_CERT_DIR` honoured.

`mock` in tests is just another `ProviderClient`.

## 8. Admission and stores

### Order of admission

Minute windows are held first, then the budget is reserved, then the minute charge commits. If the budget refuses, the minute hold is returned. If the commit fails, the budget settles with `Unsent`. Concurrency slots are taken before both and released last.

```rust
pub trait Admission: Send + Sync {
    fn admit<'a>(&'a self, caller: &'a Caller, call: &'a Call, cx: &'a AttemptCx)
        -> BoxFuture<'a, Result<Reservation, GatewayError>>;
}

/// Holds money and minute charges for one send.
/// Dropping it writes one log line and leaves the hold pending.
#[must_use]
pub struct Reservation { /* private */ }
impl Reservation {
    /// Runs to completion even if the caller is cancelled.
    pub async fn finish(self, outcome: Outcome) -> Result<Receipt, GatewayError> { todo!() }
}

/// What the cost header may use. `charged` is None whenever the hold stays pending.
pub struct Receipt { pub charged: Option<Units>, pub sends: u32 }
```

### Store traits

Every store answers "certain" or "unavailable". A timeout is always unavailable, because the write may have happened. Callers never compensate for an unavailable answer.

```rust
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
/// `Shortage` says why: Busy, Spent or TooLarge.
pub enum StoreError { Exceeded(Shortage), Conflict, Missing, Overflow, Unavailable }

/// `YYYY-MM:DD:HEX32` for Valkey, `HEX32` for SQLite. Unique per send.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AttemptId(pub String);

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Cap { pub scope: String, pub daily: Option<Units>, pub monthly: Option<Units> }

#[derive(Clone, Debug)]
pub struct Hold { pub attempt: AttemptId, pub estimate: Units, pub caps: Arc<[Cap]> }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Balance { pub cap: Units, pub committed: Units, pub pending: Units, pub remaining: i128 }

pub trait BudgetStore: Send + Sync {
    fn new_attempt(&self) -> AttemptId;
    /// Ok(false) is a replay of the same terms. Treat it as 409.
    fn reserve<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>>;
    fn settle<'a>(&'a self, hold: &'a Hold, actual: Units) -> BoxFuture<'a, Result<(), StoreError>>;
    /// Best effort. Never changes a balance.
    // This gateway won't settle the hold. It counts as spent from now on, not as a running request.
    fn leave_pending<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>>;
    fn note_request<'a>(&'a self, hold: &'a Hold, provider: &'a str, id: &'a str) -> BoxFuture<'a, ()>;
    /// (period, balance) for the current UTC day and month.
    fn balances<'a>(&'a self, caps: &'a [Cap]) -> BoxFuture<'a, Result<Vec<(&'static str, Balance)>, StoreError>>;
    /// Settle what is known, report the rest. Called once at shutdown.
    fn close<'a>(&'a self, limit: Duration) -> BoxFuture<'a, ()>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bounds { pub rpm: Option<u64>, pub tpm: Option<u64> }
#[derive(Clone, Copy, Debug)]
pub struct Window { pub bounds: Bounds, pub requests: u64, pub tokens: u64 }
pub struct MinuteReceipt(pub String);
pub enum MinuteAnswer {
    Held { receipt: Option<MinuteReceipt>, windows: Vec<Window> },
    Refused { retry_after: Option<u64>, windows: Vec<Window> },
}
pub trait MinuteStore: Send + Sync {
    fn hold<'a>(&'a self, client: &'a str, alias: &'a str, tokens: u64) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>>;
    fn commit<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>>;
    fn release<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>>;
    /// Replace the estimate. Never moves the deadline.
    fn settle<'a>(&'a self, receipt: &'a MinuteReceipt, actual: u64) -> BoxFuture<'a, Result<(), StoreError>>;
}

pub struct SlotTicket(pub String);
pub trait SlotStore: Send + Sync {
    /// Ok(None) means full.
    fn acquire<'a>(&'a self, client: &'a str) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>>;
    fn release<'a>(&'a self, ticket: SlotTicket) -> BoxFuture<'a, ()>;
}

pub struct StoredReply { pub status: u16, pub mime: String, pub body: Bytes }
pub struct Claim { pub key: [u8; 64], pub owner: [u8; 32], pub fingerprint: [u8; 32] }
pub enum ClaimAnswer {
    Claimed(Claim),
    Replay(StoredReply),
    /// Python's four conflict codes and the 503.
    Refused { status: u16, code: &'static str, message: &'static str },
}
pub enum ClaimEnd { Release, Uncertain, CompleteWithoutReply, Complete(StoredReply) }
pub trait ReplayStore: Send + Sync {
    /// `scope` is `client:ID`, or `single` for the shared token.
    fn claim<'a>(&'a self, scope: &'a str, key: &'a str, fingerprint: &'a str) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>>;
    fn end<'a>(&'a self, claim: Claim, end: ClaimEnd) -> BoxFuture<'a, Result<(), StoreError>>;
}

pub trait KeyStore: Send + Sync {
    /// Ok(None) is 401. Err is 503. Must see a committed revocation on the next call.
    fn lookup<'a>(&'a self, digest: &'a [u8; 32]) -> BoxFuture<'a, Result<Option<Caller>, StoreError>>;
    /// True for leased grants. The pipeline then looks up again after the upload.
    fn recheck_after_upload(&self) -> bool { false }
}
```

SQLite runs on a dedicated blocking thread per database with `BEGIN IMMEDIATE`, `synchronous=FULL`, `trusted_schema=OFF`. Never open a second connection to a file only to close it: closing releases the process's POSIX locks.

## 9. Policy, access and pools

```rust
/// The result of loading the environment and the policy file. Built once, then read only.
pub struct Config {
    pub routes: std::collections::BTreeMap<String, Route>,
    pub access: AccessPolicy,
    pub limits: LimitConfig,
    pub budget: Option<BudgetConfig>,
    pub tools: ToolConfig,
    pub caches: CacheConfig,
    pub managed: ManagedConfig,
    pub process: ProcessConfig,
}
pub enum Route { Single(Target), Pool(PoolConfig) }

/// Messages name the setting and never its value.
pub struct ConfigError(pub String);
pub fn load(env: &dyn Fn(&str) -> Option<String>) -> Result<Config, ConfigError> { todo!() }

impl AccessPolicy {
    /// The refusal text for a 403, or None.
    pub fn operation_refusal(&self, caller: &Caller, path: &str) -> Option<&'static str> { todo!() }
    /// False becomes the same 404 as an unknown alias.
    pub fn model_allowed(&self, caller: &Caller, alias: &str) -> bool { todo!() }
}

pub trait Clock: Send + Sync { fn mono(&self) -> Duration; fn wall(&self) -> f64; }

pub enum PoolRefusal {
    Cooling { retry_after: u64 },
    Busy,
    RateLimited { retry_after: u64 },
    RequestTooLarge,
    InputTooLarge,
}
impl Pool {
    pub fn acquire(&self, tokens: Option<u64>, input: Option<u64>, exclude: Option<usize>) -> Result<Lease, PoolRefusal> { todo!() }
}
/// Releases its place when dropped. Charges stay.
pub struct Lease { pub index: usize, /* private */ }
impl Lease {
    pub fn observe(&mut self, seconds: f64) { todo!() }
    pub fn failed(self, retry_after: Option<u64>) { todo!() }
}

pub enum Charge { Exact(Units), Pending }
pub trait Price: Send + Sync {
    fn estimate(&self, call: &Call) -> Result<Units, GatewayError>;
    fn charge(&self, call: &Call, outcome: &Outcome) -> Charge;
}
```

`AccessPolicy`, `LimitConfig`, `BudgetConfig`, `ToolConfig`, `CacheConfig`, `ManagedConfig`, `ProcessConfig`, `PoolConfig` and `Pool` are defined by P06 and P12 in their first commit. Their fields follow the policy table in PORT_MAP.md section 2.7.

## 10. Errors

One type from the first check to the last byte. The renderer, not the caller, picks the shape.

```rust
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ErrorKind {
    /// Bad input, refused locally.
    Request,
    Auth,
    Permission,
    NotFound,
    /// Budget, minute, slot or pool limit. `code` says which.
    Limit,
    /// A store or setting is unavailable.
    Unavailable,
    /// The provider answered with an error status.
    Provider,
    /// No usable answer: connect, read, deadline or a broken stream.
    Transport,
    /// A 2xx reply we can't pass on. It may already be billed.
    ReplyRejected,
}

#[derive(Debug)]
pub struct GatewayError {
    pub kind: ErrorKind,
    /// None only for Transport. Rendered as 502.
    pub status: Option<u16>,
    /// Safe to show. Already masked.
    pub message: String,
    pub code: Option<String>,
    pub param: Option<&'static str>,
    /// Provider's own `type` and `code`, already checked against the allowed pattern.
    pub provider_type: Option<String>,
    pub retry_after: Option<String>,
    pub sent: Sent,
    pub proof: Proof,
    /// A plain JSON 429 without usage. The only error a pool may retry.
    pub unmetered_429: bool,
}

pub struct Rendered { pub status: u16, pub headers: Vec<(&'static str, String)>, pub body: Bytes }
pub fn render(error: &GatewayError, dialect: Dialect) -> Rendered { todo!() }
```

| Case | OpenAI body | Extra |
| --- | --- | --- |
| Local refusal | `{"error":{"message","type","param","code"},"detail"}` | `detail` repeats the message, for older clients |
| Limit | same without `detail` | `code`, `Retry-After` when known |
| Provider error | `{"error":{"message", "code"?, "type"?}}` | Only fields the provider sent, `Retry-After` if valid |
| Reply rejected | `{"error":{"message"}}`, 502 | `x-should-retry: false` |
| Blocked tool reply | code `tool_response_blocked`, 502 | `x-should-retry: false` |
| Anthropic dialect | `{"type":"error","error":{"type","message"}}` | On Messages paths, or when `anthropic-version` was sent |
| Google dialect | `gemini_formats.error_body` | Provider details are never shown |

Error types by status: 401 `authentication_error`, 403 `permission_error`, 404 `not_found_error`, 413 `request_too_large`, 429 `rate_limit_error`, other 4xx `invalid_request_error`, 5xx `api_error`.

## 11. The request pipeline

This order is part of the contract. Changing it changes which error a client sees and what it is charged. From `standalone.py:627-755` and `standalone_dispatch.py:73-190`.

1. Match the route. Assign the request ID.
2. Authenticate from headers alone. Check the operation grant.
3. Require a team if teams are configured.
4. Compaction and input counting: refuse extra headers, queries and marked retries.
5. Read the body within its limit and parse it.
6. Leased grants: look the key up again. Any difference is 403.
7. Google routes: convert to Chat.
8. Find the alias. Unknown and forbidden are the same 404.
9. `messages_via_chat`: check the Chat grant, then convert.
10. Tool permissions on the request.
11. Family rules (`require_supported`).
12. Stored responses leave the pipeline here.
13. Remove `source` and `trace_id`. Convert signed Gemini history.
14. Pools: refuse provider-side session state.
15. Refuse operator fields in the body.
16. Idempotency claim, or replay with a fresh tool check.
17. Take the concurrency slot.
18. Prepare and size the request, then pick a replica. Direct routes prepare here too.
19. Local caches. A hit still passes admission.
20. Admit: minutes, then budget.
21. Send.
22. Read the reply, settle, then check tools on the reply.
23. Convert to the client's format and write.
24. Release the replica, the slot and the claim, in that order.

A pool with `retry_on_429` repeats steps 18, 20 and 21 once, with its own reservation. The first hold stays pending.

```rust
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: Vec<(String, Bytes)>,
    pub body: Bytes,
    pub peer: std::net::SocketAddr,
}
pub trait ResponseWriter: Send {
    fn buffered<'a>(&'a mut self, status: u16, headers: Vec<(String, String)>, body: Bytes) -> BoxFuture<'a, Result<(), Gone>>;
    fn start<'a>(&'a mut self, status: u16, headers: Vec<(String, String)>) -> BoxFuture<'a, Result<(), Gone>>;
    /// Written to the socket before it returns. No batching.
    fn chunk<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), Gone>>;
    fn end<'a>(&'a mut self) -> BoxFuture<'a, Result<(), Gone>>;
    /// Resolves when the client disconnects.
    fn gone<'a>(&'a mut self) -> BoxFuture<'a, ()>;
}
/// The client left. Not an error to report.
pub struct Gone;
pub trait Handler: Send + Sync {
    fn handle<'a>(&'a self, req: HttpRequest, out: &'a mut dyn ResponseWriter) -> BoxFuture<'a, ()>;
}
```

### The migration bridge

While Python exists, one function decides who serves a request. It runs after authentication and before anything is held.

```rust
pub enum Owner { Native, Python { reason: &'static str } }
/// `None` keeps everything native. Removed in the last wave.
pub trait Fallback: Send + Sync {
    fn owner(&self, op: Operation, alias: &str, stream: bool, req: &JsonText) -> Owner;
    /// Forward the untouched request over the private Unix socket.
    fn forward<'a>(&'a self, req: HttpRequest, out: &'a mut dyn ResponseWriter) -> BoxFuture<'a, ()>;
}
```

Rules for the bridge:

- A request is handed over whole, before a slot, a minute or a budget is taken.
- Limits, pools and caches kept in memory belong to one half. An alias that shares any of them with a Python-only alias stays in Python.
- After native has reserved, only `conclude` may involve Python, as in `../blood/hybrid/python/backend.py`. Python then settles the same attempt and sends nothing.
- `reason` is counted in a metric. The migration is finished when that metric stays at zero.

## 12. What differs in Blood

Based on `../blood/gate`, `../blood/hybrid` and the Blood 0.0.25 guides. The module split, tables, fixtures and rules above stay the same.

| Topic | Rust | Blood |
| --- | --- | --- |
| TLS | `rustls` | `pkg/tls` calls itself early, unaudited and not for production. A production build needs OpenSSL or `aws-lc` through FFI. **This blocks Blood today** |
| Waiting | `async` tasks on tokio | No async. The prototype runs one event loop per thread with callbacks. `BoxFuture` methods become a start call and a completion call, as in `hybrid/front/app/src/hooks.blood` |
| Trait objects | `Box<dyn Translator>` | Stored closures can't capture. Use an enum of translators with one `match` per method |
| One finish per reservation | `#[must_use]`, `self` by value, a log line on drop | Linear types. Make `Reservation` and `Lease` non-discardable, and the compiler refuses to lose them. This is stronger than Rust |
| Errors | `Result<T, GatewayError>` | `fails { GatewayError }` with the same fields |
| Shared state | `Mutex`, atomics | `std.sync.Shared` and `Mutex`. Each thread also needs its own SQLite handle |
| SQLite | `rusqlite` bundled | FFI to the C library. Keep the same C library so file locks behave the same beside Python |
| Tooling | Mature | Pre-release compiler, builds only in the `blooddev` image so far |
