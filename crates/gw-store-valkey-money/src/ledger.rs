//! The calendar budget of `valkey_budget.py`: same scripts, keys, fields and attempt IDs.
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use sha1::{Digest, Sha1};

use crate::Clock;
use crate::client::{Lost, Transport};
use crate::date::{UtcDay, month_days};
use crate::resp::{Reply, put_bulk, put_count};
use crate::running::Running;
use gw_types::text::is_blank;
use gw_types::{Shortage, Units};

/// The Python source text, byte for byte. Its SHA-1 names it on the server.
pub const BUDGET_SCRIPT: &str = include_str!("scripts/budget.lua");
pub const SPLIT_SCRIPT: &str = include_str!("scripts/split.lua");
/// Two lines of the budget script that refuse, and what runs in their place here: the same refusal
/// with its reason. All else is Python's text, so both languages keep one ledger by one rule.
const REFUSES: &str = "    if exceeded then return 'exceeded' end\n";
const REFUSAL: &str = include_str!("scripts/refusal.lua");
pub(crate) const CHECKS: &str = "if redis.call('PTTL', key) ~= -1 then return 'unavailable' end\n";
pub(crate) const DAY: &str = include_str!("scripts/day.lua");
/// The largest amount, limit or cumulative spend: 2^53 - 1.
pub const MAX: u64 = (1 << 53) - 1;

/// A Lua script and the SHA-1 that names it on the server.
pub struct Script {
    source: &'static str,
    digest: String,
}

impl Script {
    pub fn new(source: &'static str) -> Self {
        Self {
            source,
            digest: Sha1::digest(source.as_bytes()).iter().map(|b| format!("{b:02x}")).collect(),
        }
    }

    /// Start an EVALSHA. The caller appends the key count, the keys and the arguments, and
    /// `parts` counts all of those.
    fn start(&self, parts: usize, room: usize) -> Command {
        let mut out = Vec::with_capacity(96 + room);
        put_count(&mut out, b'*', 2 + parts);
        put_bulk(&mut out, b"EVALSHA");
        put_bulk(&mut out, self.digest.as_bytes());
        let head = out.len();
        (out, head)
    }

    /// Run it on the primary, for the other stores that share the connection. A server error
    /// is [`Reply::Error`].
    pub async fn eval(
        &self,
        transport: &dyn Transport,
        keys: &[&[u8]],
        args: &[&[u8]],
    ) -> Result<Reply, Lost> {
        let parts = 1 + keys.len() + args.len();
        let mut command =
            self.start(parts, keys.iter().chain(args).map(|part| part.len() + 16).sum());
        put_bulk(&mut command.0, itoa::Buffer::new().format(keys.len()).as_bytes());
        for part in keys.iter().chain(args) {
            put_bulk(&mut command.0, part);
        }
        self.send(transport, parts, command).await
    }

    async fn run(
        &self,
        transport: &dyn Transport,
        parts: usize,
        command: Command,
    ) -> Result<Reply, MoneyError> {
        match self.send(transport, parts, command).await {
            Ok(Reply::Error(_)) | Err(Lost) => Err(MoneyError::Unavailable),
            Ok(reply) => Ok(reply),
        }
    }

    /// NOSCRIPT proves that the script did not run. Nothing else is ever sent again.
    async fn send(
        &self,
        transport: &dyn Transport,
        parts: usize,
        command: Command,
    ) -> Result<Reply, Lost> {
        let (payload, head) = command;
        let mut reply = transport.send(&payload, 1).await;
        if matches!(&reply, Ok(Reply::Error(error)) if error.starts_with(b"NOSCRIPT")) {
            let mut full = Vec::with_capacity(self.source.len() + payload.len());
            put_count(&mut full, b'*', 2 + parts);
            put_bulk(&mut full, b"EVAL");
            put_bulk(&mut full, self.source.as_bytes());
            full.extend_from_slice(&payload[head..]);
            reply = transport.send(&full, 1).await;
        }
        reply
    }
}

/// An EVALSHA and where its key count starts.
type Command = (Vec<u8>, usize);

static BUDGET: LazyLock<Script> = LazyLock::new(|| {
    // Once per process, and it stays for all of its life.
    let native = BUDGET_SCRIPT.replacen(REFUSES, REFUSAL, 1).replacen(CHECKS, DAY, 1);
    Script::new(Box::leak(native.into_boxed_str()))
});
static SPLIT: LazyLock<Script> = LazyLock::new(|| Script::new(SPLIT_SCRIPT));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoneyError {
    /// Certain: a limit has too little left and nothing was held.
    Exceeded(Shortage),
    /// The attempt exists with other terms or another final amount. Its hold is unchanged.
    Conflict,
    /// Certain: the ledger has no such attempt.
    Missing,
    /// The committed spend would pass 2^53 - 1. The hold stays.
    Overflow,
    /// The script may or may not have run. Send nothing to a provider and refund nothing.
    Unavailable,
    /// Refused here. Nothing was sent.
    Invalid(&'static str),
    /// Certain: nothing was held, only because the ID names another UTC day than the store's clock,
    /// which is here in seconds since 1970.
    WrongDay(u64),
}
impl fmt::Display for MoneyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Exceeded(_) => "Gateway budget exceeded",
            Self::Conflict => "Budget attempt already has other terms",
            Self::Missing => "Budget attempt not found",
            Self::Overflow => "Valkey budget committed spend exceeds exact integer range",
            Self::Unavailable => "Gateway budget unavailable",
            Self::Invalid(what) => what,
            Self::WrongDay(_) => "Budget attempt names another day",
        })
    }
}
impl std::error::Error for MoneyError {}

const TOO_LARGE: MoneyError =
    MoneyError::Invalid("Valkey budget amount exceeds exact integer range");

/// One billable send. Its ID starts with the UTC day it was admitted on.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Attempt {
    pub id: String,
    pub estimate: u64,
}

/// Caps by trusted scope name, such as `client:alex` or `team:design`.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Limits {
    pub daily: Vec<(String, u64)>,
    pub monthly: Vec<(String, u64)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Snapshot {
    pub limit: u64,
    pub committed: u64,
    pub held: u64,
}
impl Snapshot {
    /// Negative after an overage.
    pub fn remaining(self) -> i64 {
        // Each amount is at most 2^53 - 1.
        self.limit as i64 - self.committed as i64 - self.held as i64
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RequestId {
    pub provider: String,
    pub id: String,
}
impl RequestId {
    /// The IDs `budget_evidence.valid_id` accepts.
    pub fn new(provider: &str, id: &str) -> Option<Self> {
        let digit = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        let base58 = |b: u8| b.is_ascii_alphanumeric() && !b"0IOl".contains(&b);
        let valid = match provider {
            "openai" => id
                .strip_prefix("req_")
                .is_some_and(|rest| rest.len() == 32 && rest.bytes().all(digit)),
            "anthropic" => id
                .strip_prefix("req_01")
                .is_some_and(|rest| rest.len() == 22 && rest.bytes().all(base58)),
            _ => false,
        };
        valid.then(|| Self { provider: provider.into(), id: id.into() })
    }
}

/// Encoded arguments that stay the same for one set of limits on one UTC day.
pub(crate) struct Day {
    day: UtcDay,
    label: String,
    pub month: String,
    /// The names of the scopes in the ledger.
    pub fields: Vec<String>,
    /// Key count, key and window, for the budget script.
    head: Vec<u8>,
    key: Vec<u8>,
    terms: Vec<u8>,
    scopes: Vec<u8>,
    count: usize,
}

/// Match Python's `json.dumps` for a string.
fn dump(out: &mut Vec<u8>, text: &str) {
    out.push(b'"');
    for c in text.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            '\u{8}' => out.extend_from_slice(b"\\b"),
            '\u{c}' => out.extend_from_slice(b"\\f"),
            ' '..='~' => out.push(c as u8),
            _ => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    out.extend_from_slice(format!("\\u{unit:04x}").as_bytes());
                }
            }
        }
    }
    out.push(b'"');
}

pub(crate) fn month_key(namespace: &str, month: &str) -> String {
    format!("{namespace}:month:{month}")
}

fn window(out: &mut Vec<u8>, key: &str, first: UtcDay, last: UtcDay) {
    put_bulk(out, b"1");
    put_bulk(out, key.as_bytes());
    put_bulk(out, b"month");
    put_bulk(out, (first.days() * 86400).to_string().as_bytes());
    put_bulk(out, ((last.days() + 1) * 86400).to_string().as_bytes());
}

impl Day {
    fn new(namespace: &str, limits: &Limits, day: UtcDay) -> Self {
        let (iso, month) = (day.iso(), day.month());
        let named = |period: &str, caps: &[(String, u64)]| -> Vec<(String, u64)> {
            caps.iter().map(|(scope, limit)| (format!("{period}:{scope}"), *limit)).collect()
        };
        let mut caps = named(&iso, &limits.daily);
        caps.extend(named(&month, &limits.monthly));
        let (mut scopes, mut fields) = (vec![], vec![]);
        for (name, limit) in &caps {
            fields.push(format!("s:{name}"));
            put_bulk(&mut scopes, format!("s:{name}").as_bytes());
            put_bulk(&mut scopes, limit.to_string().as_bytes());
        }
        // Bind an attempt to its exact scope set regardless of order. UTF-8 sorts by code point.
        let count = caps.len();
        caps.sort();
        let mut terms = vec![b'['];
        for (i, (name, _)) in caps.iter().enumerate() {
            if i > 0 {
                terms.push(b',');
            }
            dump(&mut terms, name);
        }
        terms.push(b']');
        let key = month_key(namespace, &month);
        let mut head = vec![];
        window(&mut head, &key, day, day);
        Self {
            day,
            label: day.label(),
            month,
            fields,
            head,
            key: key.into_bytes(),
            terms,
            scopes,
            count,
        }
    }

    /// The five window parts, the operation with four arguments, the terms and the scopes.
    fn parts(&self) -> usize {
        10 + 2 * self.count
    }

    fn command(&self, op: &str, attempt: &str, estimate: u64, third: &[u8]) -> Command {
        let room = 128
            + self.head.len()
            + attempt.len()
            + third.len()
            + self.terms.len()
            + self.scopes.len();
        let mut out = BUDGET.start(self.parts(), room);
        let buffer = &mut out.0;
        buffer.extend_from_slice(&self.head);
        put_bulk(buffer, op.as_bytes());
        put_attempt(buffer, attempt);
        put_bulk(buffer, itoa::Buffer::new().format(estimate).as_bytes());
        put_bulk(buffer, third);
        put_bulk(buffer, &self.terms);
        buffer.extend_from_slice(&self.scopes);
        out
    }
}

fn put_attempt(out: &mut Vec<u8>, attempt: &str) {
    put_count(out, b'$', 2 + attempt.len());
    out.extend_from_slice(b"a:");
    out.extend_from_slice(attempt.as_bytes());
    out.extend_from_slice(b"\r\n");
}

/// Budgets of one set of scopes. An attempt's own ID selects its month, so settlement works
/// after midnight. Each new month must be provisioned before its first request.
pub struct CalendarBudget {
    transport: Arc<dyn Transport>,
    namespace: String,
    limits: Limits,
    clock: Clock,
    /// Around midnight two days are in use. Never holds a balance or a decision.
    days: Mutex<Vec<Arc<Day>>>,
    running: Option<Arc<Running>>,
}

impl CalendarBudget {
    pub fn new(
        transport: Arc<dyn Transport>,
        namespace: &str,
        limits: Limits,
        clock: Clock,
    ) -> Result<Self, MoneyError> {
        let all = || limits.daily.iter().chain(&limits.monthly);
        if is_blank(namespace) || all().any(|(scope, _)| is_blank(scope)) {
            return Err(MoneyError::Invalid("Expected a nonempty ledger or scope name"));
        }
        // Bound script work and stay well within Lua's unpack stack limit.
        if !(1..=64).contains(&all().count()) {
            return Err(MoneyError::Invalid("Expected 1 to 64 budget scopes"));
        }
        if all().any(|(_, limit)| *limit > MAX) {
            return Err(TOO_LARGE);
        }
        for caps in [&limits.daily, &limits.monthly] {
            let mut names: Vec<&str> = caps.iter().map(|(scope, _)| scope.as_str()).collect();
            names.sort_unstable();
            if names.windows(2).any(|pair| pair[0] == pair[1]) {
                return Err(MoneyError::Invalid(
                    "Expected distinct budget scopes within each period",
                ));
            }
        }
        Ok(Self {
            transport,
            namespace: namespace.into(),
            limits,
            clock,
            days: Mutex::default(),
            running: None,
        })
    }

    /// Share which holds are running requests, for the reason of a refusal.
    pub(crate) fn sharing(self, running: Arc<Running>) -> Self {
        Self { running: Some(running), ..self }
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn today(&self) -> UtcDay {
        UtcDay::at((self.clock)())
    }

    pub(crate) fn attempt_on(day: UtcDay, tag: &str) -> String {
        let random = format!("{:032x}", rand::random::<u128>());
        format!("{}{tag}{}", day.label(), random.get(tag.len()..).unwrap_or(""))
    }

    fn day(&self, day: UtcDay) -> Arc<Day> {
        let mut days = self.days.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = days.iter().find(|known| known.day == day) {
            return known.clone();
        }
        let built = Arc::new(Day::new(&self.namespace, &self.limits, day));
        if days.len() == 2 {
            days.remove(0);
        }
        days.push(built.clone());
        built
    }

    /// The day an attempt was admitted on.
    fn original(&self, attempt: &str) -> Result<Arc<Day>, MoneyError> {
        {
            let days = self.days.lock().unwrap_or_else(PoisonError::into_inner);
            let known = |day: &&Arc<Day>| {
                attempt.strip_prefix(&*day.label).is_some_and(|rest| !is_blank(rest))
            };
            if let Some(day) = days.iter().find(known) {
                return Ok(day.clone());
            }
        }
        Ok(self.day(UtcDay::of_attempt(attempt).ok_or(MoneyError::Conflict)?))
    }

    async fn request(
        &self,
        op: &str,
        attempt: &Attempt,
        third: &[u8],
    ) -> Result<Vec<u8>, MoneyError> {
        let day = self.original(&attempt.id)?;
        if attempt.estimate > MAX {
            return Err(TOO_LARGE);
        }
        let command = day.command(op, &attempt.id, attempt.estimate, third);
        match BUDGET.run(&*self.transport, day.parts(), command).await? {
            Reply::Text(text) => match &text[..] {
                b"conflict" => Err(MoneyError::Conflict),
                b"missing" => Err(MoneyError::Missing),
                b"exceeded" => Err(MoneyError::Exceeded(Shortage::Spent)),
                b"busy" => Err(MoneyError::Exceeded(Shortage::Busy { own: false })),
                b"busy:own" => Err(MoneyError::Exceeded(Shortage::Busy { own: true })),
                [b'l', b'a', b'r', b'g', b'e', b':', budget @ ..] => match integer(budget) {
                    Some(budget) => Err(MoneyError::Exceeded(Shortage::TooLarge {
                        budget: Units(budget.into()),
                    })),
                    None => Err(MoneyError::Unavailable),
                },
                b"overflow" => Err(MoneyError::Overflow),
                [b'd', b'a', b'y', b':', now @ ..] => {
                    Err(integer(now).map_or(MoneyError::Unavailable, MoneyError::WrongDay))
                }
                _ => Ok(text),
            },
            _ => Err(MoneyError::Unavailable),
        }
    }

    /// Hold the estimate under every limit at once. `true` allows one send. `false` is a
    /// replay of an attempt that already exists with the same terms.
    pub async fn reserve(&self, attempt: &Attempt) -> Result<bool, MoneyError> {
        if let Some(running) = &self.running {
            running.asks(&attempt.id, attempt.estimate, &self.original(&attempt.id)?);
        }
        let reply = match self.request("reserve", attempt, b"").await {
            Ok(text) => match &text[..] {
                b"fresh" => Ok(true),
                b"replay" => Ok(false),
                _ => Err(MoneyError::Unavailable),
            },
            Err(error) => Err(error),
        };
        if let Some(running) = &self.running {
            match reply {
                Ok(true) => running.began(&attempt.id),
                // It may be held, until a settlement or `give_up` says otherwise.
                Err(MoneyError::Unavailable) => {}
                Err(MoneyError::Exceeded(_)) => {
                    running.ended(&attempt.id);
                    running.refused();
                }
                Ok(false) | Err(_) => running.ended(&attempt.id),
            }
        }
        reply
    }

    /// This hold will not be settled here. It counts as spent when a client asks whether to wait.
    pub async fn give_up(&self, attempt: &Attempt) {
        if let Some(running) = &self.running {
            running.gave_up(&attempt.id).await;
        }
    }

    /// Replace the hold with the exact spend. `None` leaves it pending and only checks that it
    /// exists. Repeating the same amount is harmless.
    pub async fn settle(&self, attempt: &Attempt, actual: Option<u64>) -> Result<(), MoneyError> {
        if actual.is_some_and(|actual| actual > MAX) {
            self.original(&attempt.id)?; // Python reports a malformed ID first.
            return Err(TOO_LARGE);
        }
        let mut buffer = itoa::Buffer::new();
        let known = actual.is_some();
        let actual = actual.map_or("", |actual| buffer.format(actual));
        let reply = match self.request("settle", attempt, actual.as_bytes()).await {
            Ok(text) if text == b"settled" => Ok(()),
            Ok(_) => Err(MoneyError::Unavailable),
            Err(error) => Err(error),
        };
        if let Some(running) =
            self.running.as_ref().filter(|_| known && reply != Err(MoneyError::Unavailable))
        {
            running.ended(&attempt.id);
        }
        reply
    }

    /// `None` means pending. Zero means verified no spend.
    pub async fn inspect(&self, attempt: &Attempt) -> Result<Option<u64>, MoneyError> {
        inspected(&self.request("inspect", attempt, b"").await?)
    }

    /// Attach a provider's request ID to a pending attempt, without changing any balance.
    pub async fn correlate(
        &self,
        attempt: &Attempt,
        request: &RequestId,
    ) -> Result<(), MoneyError> {
        let hint = format!("{}:{}", request.provider, request.id);
        inspected(&self.request("correlate", attempt, hint.as_bytes()).await?).map(|_| ())
    }

    /// Like `inspect`, with the provider's request ID if exactly one was ever attached.
    pub async fn inspect_request(
        &self,
        attempt: &Attempt,
    ) -> Result<(Option<u64>, Option<RequestId>), MoneyError> {
        let reply = self.request("lookup", attempt, b"").await?;
        if let Some(hint) = reply.strip_prefix(b"hint:") {
            let hint = String::from_utf8_lossy(hint);
            let (provider, id) = hint.split_once(':').unwrap_or((&hint, ""));
            return Ok((None, RequestId::new(provider, id)));
        }
        Ok((inspected(&reply)?, None))
    }

    /// Balances of a day and its month, daily limits first, each in the order given.
    pub async fn snapshots(&self, day: UtcDay) -> Result<Vec<Snapshot>, MoneyError> {
        let day = self.day(day);
        let mut command = BUDGET.start(day.parts(), day.head.len() + day.scopes.len() + 64);
        command.0.extend_from_slice(&day.head);
        for part in ["snapshots", "", "0", "", ""] {
            put_bulk(&mut command.0, part.as_bytes());
        }
        command.0.extend_from_slice(&day.scopes);
        let Reply::List(totals) = BUDGET.run(&*self.transport, day.parts(), command).await? else {
            return Err(MoneyError::Unavailable);
        };
        if totals.len() != 2 * day.count {
            return Err(MoneyError::Unavailable);
        }
        let amount = |reply: &Reply| match reply {
            Reply::Int(n) => u64::try_from(*n).ok().filter(|n| *n <= MAX),
            _ => None,
        };
        let limits = self.limits.daily.iter().chain(&self.limits.monthly);
        limits
            .zip(totals.chunks_exact(2))
            .map(|((_, limit), pair)| {
                let (committed, held) = (amount(&pair[0])?, amount(&pair[1])?);
                (held <= *limit).then_some(Snapshot { limit: *limit, committed, held })
            })
            .collect::<Option<_>>()
            .ok_or(MoneyError::Unavailable)
    }

    /// Settle `attempt` with its known spend and give each request its own hold instead, in one
    /// step. Repeat an unavailable call with identical arguments. Requests need unused IDs.
    /// Only for allowances and tests.
    #[doc(hidden)]
    pub async fn split(
        &self,
        attempt: &Attempt,
        spent: u64,
        requests: &[Attempt],
    ) -> Result<(), MoneyError> {
        let day = self.original(&attempt.id)?;
        if requests.iter().any(|request| !request.id.starts_with(&day.label)) {
            return Err(MoneyError::Conflict);
        }
        if attempt.estimate > MAX
            || spent > MAX
            || requests.iter().any(|request| request.estimate > MAX)
        {
            return Err(TOO_LARGE);
        }
        let mut buffer = itoa::Buffer::new();
        let parts = 7 + 2 * (day.count + requests.len());
        let mut command =
            SPLIT.start(parts, 256 + day.terms.len() + day.scopes.len() + 96 * requests.len());
        let out = &mut command.0;
        put_bulk(out, b"1");
        put_bulk(out, &day.key);
        put_attempt(out, &attempt.id);
        put_bulk(out, buffer.format(attempt.estimate).as_bytes());
        put_bulk(out, buffer.format(spent).as_bytes());
        put_bulk(out, &day.terms);
        put_bulk(out, buffer.format(day.count).as_bytes());
        out.extend_from_slice(&day.scopes);
        for request in requests {
            put_attempt(out, &request.id);
            put_bulk(out, buffer.format(request.estimate).as_bytes());
        }
        match SPLIT.run(&*self.transport, parts, command).await? {
            Reply::Text(text) => match &text[..] {
                b"settled" => {
                    if let Some(running) = &self.running {
                        for request in requests {
                            running.asks(&request.id, request.estimate, &day);
                            running.began(&request.id);
                        }
                        running.ended(&attempt.id);
                    }
                    Ok(())
                }
                b"missing" => Err(MoneyError::Missing),
                b"conflict" => Err(MoneyError::Conflict),
                b"overflow" => Err(MoneyError::Overflow),
                _ => Err(MoneyError::Unavailable),
            },
            _ => Err(MoneyError::Unavailable),
        }
    }
}

/// A canonical decimal below 2^53.
pub(crate) fn integer(raw: &[u8]) -> Option<u64> {
    if raw.is_empty() || raw.len() > 16 || (raw.len() > 1 && raw[0] == b'0') {
        return None;
    }
    let n = raw
        .iter()
        .try_fold(0u64, |n, b| b.is_ascii_digit().then(|| n * 10 + u64::from(b - b'0')))?;
    (n <= MAX).then_some(n)
}

fn inspected(reply: &[u8]) -> Result<Option<u64>, MoneyError> {
    if reply == b"pending" {
        return Ok(None);
    }
    reply.strip_prefix(b"actual:").and_then(integer).map(Some).ok_or(MoneyError::Unavailable)
}

/// Why an offline month operation did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonthError {
    /// Not `YYYY-MM`, or a blank namespace.
    Invalid,
    /// Provisioning: the month exists. Leave it alone.
    Exists,
    /// Sealing: attempts are still unresolved.
    Pending,
    /// Wrong time, damaged ledger, or a reply that was lost. It may have happened.
    Unavailable,
}

async fn manage(
    transport: &dyn Transport,
    namespace: &str,
    month: &str,
    op: &str,
) -> Result<String, MonthError> {
    let (first, last) = month_days(month).ok_or(MonthError::Invalid)?;
    if is_blank(namespace) {
        return Err(MonthError::Invalid);
    }
    let key = month_key(namespace, month);
    let mut command = BUDGET.start(6, 128);
    window(&mut command.0, &key, first, last);
    put_bulk(&mut command.0, op.as_bytes());
    match BUDGET.run(transport, 6, command).await {
        Ok(Reply::Text(text)) => match (op, &text[..]) {
            ("provision", b"created") | ("seal", b"sealed") => Ok(key),
            (_, b"exists") => Err(MonthError::Exists),
            (_, b"pending") => Err(MonthError::Pending),
            _ => Err(MonthError::Unavailable),
        },
        _ => Err(MonthError::Unavailable),
    }
}

/// Create a never-used month once, offline. Returns the hash key. Never call it while serving,
/// and never again for a ledger that was lost.
pub async fn provision_month(
    transport: &dyn Transport,
    namespace: &str,
    month: &str,
) -> Result<String, MonthError> {
    manage(transport, namespace, month, "provision").await
}

/// Close an elapsed, fully settled month for archival. Repeating it is harmless.
pub async fn seal_month(
    transport: &dyn Transport,
    namespace: &str,
    month: &str,
) -> Result<String, MonthError> {
    manage(transport, namespace, month, "seal").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_pinned() {
        // tests/interop.py also compares them with the Python source.
        assert_eq!(Script::new(BUDGET_SCRIPT).digest, "b3edb688f56caad12928620d3039b0fb00db9932");
        assert_eq!(
            (BUDGET_SCRIPT.matches(REFUSES).count(), BUDGET_SCRIPT.matches(CHECKS).count()),
            (1, 1)
        );
        assert_eq!(
            BUDGET.source.replacen(REFUSAL, REFUSES, 1).replacen(DAY, CHECKS, 1),
            BUDGET_SCRIPT
        );
        assert_eq!(SPLIT.digest, "b5914be903ca03f48de3205aa3d5700bcc3762e6");
    }

    #[test]
    fn python_json() {
        let mut out = vec![];
        dump(&mut out, "a\"\\\u{1}\u{8}\u{c}\n\r\té😀\u{7f}");
        assert_eq!(out, br#""a\"\\\u0001\b\f\n\r\t\u00e9\ud83d\ude00\u007f""#);
    }

    #[test]
    fn integers() {
        assert_eq!(integer(b"9007199254740991"), Some(MAX));
        for bad in ["", "00", "01", "-1", "+1", "9007199254740992", "99999999999999999999", "1 "] {
            assert_eq!(integer(bad.as_bytes()), None, "{bad}");
        }
    }
}
