//! `ledger valkey`, `ledger month` and `ledger report`: the shared ledger in Valkey. Replaces
//! `reconcile_valkey_policy.py`, `valkey_policy.py` and the use of `valkey_report.py`.

use crate::args::{Need, Opt, Stop, Word, any, parse_all};
use crate::request::{Answer, Fields, Refused, amount, dumps, is_blank, is_hex, object};
use crate::{Env, Io};
use gw_store_valkey_limits::{Reply as LimitReply, Script as LimitScript, ScriptError, Scripts};
use gw_store_valkey_money::{
    Attempt, CalendarBudget, CalendarReport, Client, Endpoint, Limits, Lost, MonthError, Reply,
    Script, Snapshot, TAG, Transport, UtcDay, provision_month, read_calendar_report, seal_month,
    system_clock, validate_namespace,
};
use gw_types::{BoxFuture, JsonText, Units, Value};
use std::ffi::OsString;
use std::future::Future;
use std::sync::Arc;

pub(crate) const HELP: &str = r#"Inspect or settle one existing standalone Valkey expense with all its original caps.

Stop writers, back up the primary and pipe a private JSON record on stdin.
Set FORGEBENCH_GATEWAY_VALKEY_URL to the primary in the environment.
The operator must independently verify and preserve the final spend evidence.
The command never initializes or resets missing state and never ages out claims.

Use pending with {"namespace":"NAME","month":"YYYY-MM"} to list unsettled
records. Pass the returned cursor until it is "0". Pipe one record to inspect,
or add "actual", "evidence" and "reference" and pipe it to apply.

A record with "allowance": true holds money for many calls of one client, not
for one call. Settle every other record first.
Then apply the total spend of the calls it covered that have no record of their
own. The worker's log names the allowance with its known spend and lists calls
that are not included. After a crash without a log, use your own usage records.
Leave it pending if you cannot establish the exact total. It never covers calls
that were admitted without it."#;

const ALLOWANCE: &str = "This hold is a worker's allowance for many calls, not one call. It is left \
over from a crash, or from a shutdown without Valkey. Settle all other records first. Then apply \
the total spend of its calls that have no record of their own: the known spend in the worker's log \
plus the calls that the log says it does not include. Run this command with --help for details.";

const MONTH_FIELD: &str = "budget:month:v1";
/// The largest amount in a ledger.
const EXACT: u64 = (1 << 53) - 1;

pub(crate) fn connect(env: Env<'_>, budget_only: bool) -> Answer<Client> {
    Ok(Client::new(Endpoint::from_env(env, budget_only)?)?)
}

/// Run one command's requests. Each has a time limit of its own.
pub(crate) fn block_on<T>(work: impl Future<Output = Answer<T>>) -> Answer<T> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let answer = runtime.block_on(work);
    // A lookup of the host name can outlive its time limit. Don't wait for it.
    runtime.shutdown_background();
    answer
}

/// Lets the stores of `gw-store-valkey-limits` use this client.
pub(crate) struct Shared<T>(pub T);

impl<T: Transport> Scripts for Shared<T> {
    fn run<'a>(
        &'a self,
        script: &'a LimitScript,
        keys: &'a [String],
        args: &'a [String],
    ) -> BoxFuture<'a, Result<LimitReply, ScriptError>> {
        Box::pin(async move {
            let bytes = |parts: &'a [String]| -> Vec<&'a [u8]> {
                parts.iter().map(String::as_bytes).collect()
            };
            let script = Script::new(script.source);
            match script.eval(&self.0, &bytes(keys), &bytes(args)).await {
                Ok(reply) => translate(reply),
                Err(Lost) => Err(ScriptError::Lost),
            }
        })
    }
}

fn translate(reply: Reply) -> Result<LimitReply, ScriptError> {
    Ok(match reply {
        Reply::Int(n) => LimitReply::Int(n),
        Reply::Text(text) => LimitReply::Text(text),
        Reply::Nil => LimitReply::Nil,
        Reply::List(items) => {
            LimitReply::List(items.into_iter().map(translate).collect::<Result<_, _>>()?)
        }
        Reply::Error(_) => return Err(ScriptError::Refused("Valkey refused the script".into())),
    })
}

/// Send commands together. With several, wrap them in `MULTI` and `EXEC`.
pub(crate) async fn call(client: &dyn Transport, commands: &[&[&str]]) -> Answer<Reply> {
    let mut payload = Vec::new();
    for parts in commands {
        payload.extend_from_slice(format!("*{}\r\n", parts.len()).as_bytes());
        for part in *parts {
            payload.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
            payload.extend_from_slice(part.as_bytes());
            payload.extend_from_slice(b"\r\n");
        }
    }
    Ok(client.send(&payload, commands.len()).await?)
}

/// A whole number from 0 in its one valid decimal form.
fn integer(text: &[u8], most: u64) -> Answer<u64> {
    let text = std::str::from_utf8(text).map_err(|_| Refused)?;
    let value: u64 = text.parse().map_err(|_| Refused)?;
    if value <= most && value.to_string() == text { Ok(value) } else { Err(Refused) }
}

fn small(value: Units) -> Answer<u64> {
    u64::try_from(value.0).ok().filter(|value| *value <= EXACT).ok_or(Refused)
}

/// Unsettled attempts of a month, or `None` for a sealed one. An error means that the month was
/// never provisioned or is damaged.
pub(crate) fn month_marker(key: &str, replies: &[Reply]) -> Answer<Option<u64>> {
    let [Reply::Int(-1), Reply::Int(size), Reply::Text(marker), ..] = replies else {
        return Err(Refused);
    };
    let at = marker.iter().position(|b| *b == b':').ok_or(Refused)?;
    let (state, identity) = marker.split_at(at);
    let pending = if state == b"sealed" { None } else { Some(integer(state, EXACT)?) };
    let size = u64::try_from(*size).map_err(|_| Refused)?;
    if pending.unwrap_or(0) >= size || identity != format!(":{size}:{key}").as_bytes() {
        return Err(Refused);
    }
    Ok(pending)
}

/// Read a month's state and, with a cursor, one page of its attempts.
pub(crate) async fn read_month(
    client: &dyn Transport,
    key: &str,
    cursor: Option<&str>,
) -> Answer<Vec<Reply>> {
    let (ttl, size, marker) = (["PTTL", key], ["HLEN", key], ["HGET", key, MONTH_FIELD]);
    let scan = ["HSCAN", key, cursor.unwrap_or("0"), "MATCH", "a:*", "COUNT", "128"];
    let mut commands: Vec<&[&str]> = vec![&["MULTI"], &ttl, &size, &marker];
    if cursor.is_some() {
        commands.push(&scan);
    }
    commands.push(&["EXEC"]);
    match call(client, &commands).await? {
        Reply::List(replies) => Ok(replies),
        _ => Err(Refused),
    }
}

/// Caps by owner, such as `client:alex`. At most one client and one team, as at admission.
fn limits(fields: &mut Fields) -> Answer<Limits> {
    let mut caps = |name: &str| -> Answer<Vec<(String, u64)>> {
        let Value::Object(caps) = fields.need(name)? else { return Err(Refused) };
        caps.into_iter().map(|(owner, cap)| Ok((owner, small(amount(&cap)?)?))).collect()
    };
    let limits = Limits { daily: caps("daily")?, monthly: caps("monthly")? };
    check_owners(&limits)?;
    Ok(limits)
}

fn check_owners(limits: &Limits) -> Answer<()> {
    let mut owners: Vec<&str> =
        limits.daily.iter().chain(&limits.monthly).map(|(owner, _)| owner.as_str()).collect();
    owners.sort_unstable();
    owners.dedup();
    let kind = |name: &&str| name.split_once(':').map(|(kind, _)| kind.to_owned());
    let kinds: Vec<_> = owners.iter().map(kind).collect();
    let valid = |owner: &&str| match owner.split_once(':') {
        Some(("client" | "team", id)) => !is_blank(id) && !id.contains('\0'),
        _ => false,
    };
    let distinct = kinds.windows(2).all(|pair| pair.first() != pair.last());
    if owners.is_empty() || !owners.iter().all(valid) || !distinct { Err(Refused) } else { Ok(()) }
}

/// `YYYY-MM:DD:HEX32`
fn is_attempt(text: &str) -> bool {
    let digits = |text: Option<&str>| text.is_some_and(|t| t.bytes().all(|b| b.is_ascii_digit()));
    text.len() == 43
        && text.is_ascii()
        && digits(text.get(..4))
        && text.get(4..5) == Some("-")
        && digits(text.get(5..7))
        && text.get(7..8) == Some(":")
        && digits(text.get(8..10))
        && text.get(10..11) == Some(":")
        && is_hex(text.get(11..).unwrap_or_default(), 32)
}

fn is_allowance(attempt: &str) -> bool {
    attempt.get(11..).is_some_and(|rest| rest.starts_with(TAG))
}

fn namespace(fields: &mut Fields) -> Answer<String> {
    let name = fields.text("namespace")?;
    if validate_namespace(&name) { Ok(name) } else { Err(Refused) }
}

fn is_month(text: &str) -> bool {
    text.len() == 7 && UtcDay::parse(&format!("{text}-01")).is_some()
}

pub(crate) fn run(action: &str, mut fields: Fields, env: Env<'_>) -> Answer<Value> {
    if action == "pending" {
        return pending(fields, env);
    }
    let namespace = namespace(&mut fields)?;
    let limits = limits(&mut fields)?;
    let actual = match action {
        "apply" => Some(small(fields.settlement()?)?),
        _ => None,
    };
    let claimed = fields.take("allowance");
    let (id, estimate) = fields.hold()?;
    let attempt = Attempt { id, estimate: small(estimate)? };
    let allowance = is_allowance(&attempt.id);
    let claim_ok = claimed.is_none_or(|claimed| match truth(&claimed) {
        Some(claimed) => !claimed || allowance,
        None => false,
    });
    if !is_attempt(&attempt.id) || !claim_ok {
        return Err(Refused);
    }
    let client = connect(env, true)?;
    block_on(async {
        let ledger = CalendarBudget::new(Arc::new(client), &namespace, limits, system_clock())?;
        if let Some(actual) = actual {
            // One script compares the attempt, estimate, scopes, caps and any earlier charge.
            ledger.settle(&attempt, Some(actual)).await?;
            return Ok(object([("status", "settled".into())]));
        }
        let (actual, request) = ledger.inspect_request(&attempt).await?;
        if let Some(actual) = actual {
            return Ok(object([("status", "settled".into()), ("actual", actual.into())]));
        }
        let mut answer = object([("status", "pending".into())]);
        if let Some(request) = request {
            answer.set("provider", request.provider.into());
            answer.set("provider_request_id", request.id.into());
        }
        if allowance {
            answer.set("allowance", true.into());
            answer.set("note", ALLOWANCE.into());
        }
        Ok(answer)
    })
}

/// Python compares with `==`, so 1 and 1.0 are true there too.
fn truth(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::Number(number) if number.as_f64() == 0.0 => Some(false),
        Value::Number(number) if number.as_f64() == 1.0 => Some(true),
        _ => None,
    }
}

fn pending(mut fields: Fields, env: Env<'_>) -> Answer<Value> {
    let namespace = namespace(&mut fields)?;
    let month = fields.text("month")?;
    let cursor = match fields.take("cursor") {
        None => "0".to_owned(),
        Some(Value::String(cursor)) => cursor,
        Some(_) => return Err(Refused),
    };
    fields.end()?;
    if !is_month(&month) {
        return Err(Refused);
    }
    let start = integer(cursor.as_bytes(), u64::MAX)?;
    let key = format!("{namespace}:month:{month}");
    let client: Arc<dyn Transport> = Arc::new(connect(env, true)?);
    block_on(async {
        let replies = read_month(&*client, &key, Some(&cursor)).await?;
        let count = month_marker(&key, &replies)?.unwrap_or(0);
        let [_, _, _, Reply::List(page)] = &replies[..] else { return Err(Refused) };
        let [Reply::Text(next), Reply::List(entries)] = &page[..] else { return Err(Refused) };
        let next = integer(next, u64::MAX)?;
        let mut records: Vec<Value> = Vec::new();
        let mut seen: Vec<&[u8]> = Vec::new();
        let mut any_allowance = false;
        for entry in entries.chunks(2) {
            let [Reply::Text(field), Reply::Text(value)] = entry else { return Err(Refused) };
            // A scan can return a field twice.
            if !value.starts_with(b":") || seen.contains(&field.as_slice()) {
                continue;
            }
            seen.push(field);
            let (record, allowance) =
                record(&client, &namespace, &month, &key, field, value).await?;
            any_allowance |= allowance;
            records.push(record);
        }
        let found = records.len() as u64;
        if found > count || (start == 0 && next == 0 && found != count) {
            return Err(Refused);
        }
        let mut answer = object([
            ("cursor", next.to_string().into()),
            ("pending", count.into()),
            ("records", records.into()),
        ]);
        if any_allowance {
            answer.set("note", ALLOWANCE.into());
        }
        Ok(answer)
    })
}

/// One unsettled attempt in the form that `inspect` and `apply` take, and whether it is an
/// allowance.
async fn record(
    client: &Arc<dyn Transport>,
    namespace: &str,
    month: &str,
    key: &str,
    field: &[u8],
    value: &[u8],
) -> Answer<(Value, bool)> {
    let id = field.get(2..).and_then(|id| std::str::from_utf8(id).ok()).ok_or(Refused)?;
    if !is_attempt(id) || !id.starts_with(&format!("{month}:")) {
        return Err(Refused);
    }
    let day = UtcDay::of_attempt(id).ok_or(Refused)?.iso();
    let value = std::str::from_utf8(value).map_err(|_| Refused)?;
    let (estimate, names) = value.get(1..).and_then(|v| v.split_once(':')).ok_or(Refused)?;
    let estimate = integer(estimate.as_bytes(), EXACT)?;
    let names = JsonText::provider(bytes::Bytes::copy_from_slice(names.as_bytes()))?.value();
    let names: Vec<&str> = names
        .as_array()
        .ok_or(Refused)?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()
        .ok_or(Refused)?;
    if !(1..=4).contains(&names.len()) {
        return Err(Refused);
    }
    let scopes: Vec<String> = names.iter().map(|name| format!("s:{name}")).collect();
    let mut read = vec!["HMGET", key];
    read.extend(scopes.iter().map(String::as_str));
    let Reply::List(balances) = call(&**client, &[&read]).await? else { return Err(Refused) };
    if balances.len() != names.len() {
        return Err(Refused);
    }
    let mut limits = Limits::default();
    for (name, balance) in names.iter().zip(&balances) {
        let Reply::Text(balance) = balance else { return Err(Refused) };
        let cap = balance.split(|b| *b == b':').next().unwrap_or_default();
        let (period, owner) = name.split_once(':').ok_or(Refused)?;
        let caps = match period {
            _ if period == day => &mut limits.daily,
            _ if period == month => &mut limits.monthly,
            _ => return Err(Refused),
        };
        if caps.iter().any(|(known, _)| known == owner) {
            return Err(Refused);
        }
        caps.push((owner.to_owned(), integer(cap, EXACT)?));
    }
    check_owners(&limits)?;
    let caps = |caps: &[(String, u64)]| {
        Value::Object(caps.iter().map(|(owner, cap)| (owner.clone(), (*cap).into())).collect())
    };
    let mut record = object([
        ("namespace", namespace.into()),
        ("attempt", id.into()),
        ("estimate", estimate.into()),
        ("daily", caps(&limits.daily)),
        ("monthly", caps(&limits.monthly)),
    ]);
    let ledger = CalendarBudget::new(client.clone(), namespace, limits, system_clock())?;
    // Offer it only if the ledger still holds exactly this group and estimate.
    if ledger.inspect(&Attempt { id: id.to_owned(), estimate }).await?.is_some() {
        return Err(Refused);
    }
    let allowance = is_allowance(id);
    if allowance {
        record.set("allowance", true.into());
    }
    Ok((record, allowance))
}

const NAMESPACE: Opt = Opt { name: "--namespace", value: Some(any), need: Need::Required };

/// `ledger month provision` and `ledger month seal`.
pub(crate) fn month(args: &[OsString], io: &mut Io<'_>) -> u8 {
    const HELP: &str = "\
usage: forgebench-gateway ledger month {provision,seal} --namespace NAME --month YYYY-MM

Manage a shared UTC spend month offline. Prints the month's key in Valkey.
Set FORGEBENCH_GATEWAY_VALKEY_URL to the primary in the environment.";
    let options = [NAMESPACE, Opt { name: "--month", value: Some(any), need: Need::Required }];
    let line = match parse_all(args, &options, &Word::Choice(&["provision", "seal"])) {
        Ok(line) => line,
        Err(Stop::Help) => return io.answer(HELP),
        Err(Stop::Misused) => return io.misuse(HELP),
    };
    let text = |name: &str| line.value(name).and_then(|value| value.to_str()).unwrap_or_default();
    let (namespace, month) = (text("--namespace"), text("--month"));
    let result = if validate_namespace(namespace) && is_month(month) {
        connect(io.env, true).and_then(|client| {
            block_on(async {
                Ok(match line.word.as_str() {
                    "provision" => provision_month(&client, namespace, month).await,
                    _ => seal_month(&client, namespace, month).await,
                })
            })
        })
    } else {
        Err(Refused)
    };
    match result {
        Ok(Ok(key)) => io.answer(&key),
        Ok(Err(MonthError::Exists)) => {
            io.fail("Budget month already exists. Leave its state intact.")
        }
        _ => io.fail(
            "Cannot manage budget month. Check the primary, namespace, dates and pending holds.",
        ),
    }
}

/// `ledger report`. Python offers this only as a function.
pub(crate) fn report(args: &[OsString], io: &mut Io<'_>) -> u8 {
    const HELP: &str = "\
usage: forgebench-gateway ledger report --namespace NAME --day YYYY-MM-DD
           [--daily SCOPE]... [--monthly SCOPE]...

Read balances of one UTC day and its month from Valkey, without changing them.
A scope is client:ID or team:ID. null means that it has no reservation yet, or
is misspelled. pending_attempts covers the whole month, with every scope.
Set FORGEBENCH_GATEWAY_VALKEY_URL to the primary in the environment.";
    let options = [
        NAMESPACE,
        Opt { name: "--day", value: Some(any), need: Need::Required },
        Opt { name: "--daily", value: Some(any), need: Need::Optional },
        Opt { name: "--monthly", value: Some(any), need: Need::Optional },
    ];
    let line = match parse_all(args, &options, &Word::None) {
        Ok(line) => line,
        Err(Stop::Help) => return io.answer(HELP),
        Err(Stop::Misused) => return io.misuse(HELP),
    };
    let text = |name: &str| line.value(name).and_then(|value| value.to_str()).ok_or(Refused);
    let names = |name: &str| -> Answer<Vec<String>> {
        line.all(name).map(|v| v.to_str().map(str::to_owned).ok_or(Refused)).collect()
    };
    let read = || -> Answer<String> {
        let (namespace, day) = (text("--namespace")?, text("--day")?);
        let day = UtcDay::parse(day).ok_or(Refused)?;
        let (daily, monthly) = (names("--daily")?, names("--monthly")?);
        if !validate_namespace(namespace) {
            return Err(Refused);
        }
        let client = connect(io.env, true)?;
        let report = block_on(async {
            Ok(read_calendar_report(&client, namespace, day, &daily, &monthly).await?)
        })?;
        dumps(&describe(&report))
    };
    match read() {
        Ok(text) => io.answer(&text),
        Err(Refused) => {
            io.fail("Cannot read budget month. Check the primary, namespace, day and scopes.")
        }
    }
}

fn describe(report: &CalendarReport) -> Value {
    let (seconds, micros) = report.observed_at;
    let day = UtcDay::from_days(seconds.div_euclid(86400)).map_or(String::new(), UtcDay::iso);
    let time = seconds.rem_euclid(86400);
    let (hour, minute, second) = (time / 3600, time / 60 % 60, time % 60);
    let fraction = if micros == 0 { String::new() } else { format!(".{micros:06}") };
    let observed = format!("{day}T{hour:02}:{minute:02}:{second:02}{fraction}+00:00");
    let balance = |found: &Option<Snapshot>| match found {
        None => Value::Null,
        Some(found) => object([
            ("limit", found.limit.into()),
            ("committed", found.committed.into()),
            ("held", found.held.into()),
            ("remaining", found.remaining().into()),
        ]),
    };
    let scopes = |found: &[(String, Option<Snapshot>)]| {
        Value::Object(found.iter().map(|(name, found)| (name.clone(), balance(found))).collect())
    };
    object([
        ("namespace", report.namespace.as_str().into()),
        ("day", report.day.iso().into()),
        ("observed_at", observed.into()),
        ("sealed", report.sealed.into()),
        ("pending_attempts", report.pending_attempts.into()),
        ("daily", scopes(&report.daily)),
        ("monthly", scopes(&report.monthly)),
    ])
}
