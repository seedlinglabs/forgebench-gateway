//! `check`: load the configuration and open every store it names, without serving.
//!
//! It creates what Python's `--check` creates: a first budget ledger and minute database. In
//! Valkey it only reads.

use crate::args::{Need, Opt, Stop, Word, any, parse_all};
use crate::request::{Answer, Refused};
use crate::valkey::{block_on, call, month_marker, read_month};
use crate::{Env, Io, Verify, paths};
use bytes::Bytes;
use gw_policy_config::{
    BudgetLocation, Config, KeySource, MinuteLocation, ReplayConfig, Route, SlotLocation,
    ValkeyAddress, messages,
};
use gw_store_local::{MinuteLimits, SlotDirectory, SqliteMinutes};
use gw_store_sqlite::{KeyRegistry, LedgerError, prepare_budget_db};
use gw_store_valkey_limits::{
    Bounds, MinuteConfig, Reply as LimitReply, Script, ScriptError, Scripts, SlotConfig,
    ValkeyMinutes, ValkeySlots,
};
use gw_store_valkey_money::{
    Address, Client, Endpoint, Reply, Transport, URL_FIELD, UtcDay, system_clock,
};
use gw_types::{BoxFuture, JsonText, SystemClock, Value};
use rusqlite::{Connection, OpenFlags};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

const HELP: &str = "\
usage: forgebench-gateway check [--against-python [--python PATH]]

Load the configuration, open every configured store and exit before serving.
Managed policies may initialize local storage. Nothing in Valkey changes.

  --against-python   Also load it with the Python gateway and compare the result.
  --python PATH      The interpreter that has the Python gateway. Default: python3";

/// Fingerprints that both gateways must agree on, because they share stores.
#[derive(Default)]
struct Fingerprints {
    minutes: Option<String>,
    slots: Option<String>,
    replay: Option<String>,
}

pub(crate) fn run(args: &[OsString], io: &mut Io<'_>, verify: Option<Verify>) -> u8 {
    let options = [
        Opt { name: "--against-python", value: None, need: Need::Optional },
        Opt { name: "--python", value: Some(any), need: Need::Optional },
    ];
    let line = match parse_all(args, &options, &Word::None) {
        Ok(line) if line.has("--python") && !line.has("--against-python") => Err(Stop::Misused),
        other => other,
    };
    let line = match line {
        Ok(line) => line,
        Err(Stop::Help) => return io.answer(HELP),
        Err(Stop::Misused) => {
            return io.misuse("unexpected arguments. Use --help for details.");
        }
    };
    let loaded = load(io.env);
    let mut problems = Vec::new();
    let mut prints = Fingerprints::default();
    let config = match loaded {
        Err(problem) => {
            problems.push(problem);
            None
        }
        Ok(config) => {
            for notice in &config.notices {
                io.note(notice);
            }
            match open_local(&config, io, verify.is_none()) {
                Err(problem) => problems.push(problem),
                Ok(()) => {
                    for line in config.budget.iter().flat_map(|budget| budget.describe_holds()) {
                        io.note(&line);
                    }
                    problems.extend(check_valkey(&config, &mut prints));
                    if let Some(verify) = verify {
                        problems.extend(verify(&config, &mut |line| io.note(line)));
                    }
                }
            }
            Some(config)
        }
    };
    for problem in &problems {
        io.note(&format!("Gateway not started: {problem}"));
    }
    let mut code = if problems.is_empty() {
        io.answer("Gateway configuration loaded.")
    } else {
        crate::FAILED
    };
    if line.has("--against-python") {
        let python = line.value("--python").unwrap_or("python3".as_ref());
        let first = problems.first().map(String::as_str);
        code = code.max(compare(python, config.as_ref(), &prints, first, io));
    }
    code
}

fn load(env: Env<'_>) -> Result<Config, String> {
    // A setting that isn't UTF-8 must not pass for one that isn't set.
    let unreadable = RefCell::new(None);
    let config = gw_policy_config::load(&|name| {
        let value = env(name);
        if value.is_none() && std::env::var_os(name).is_some_and(|value| value.to_str().is_none()) {
            unreadable.borrow_mut().get_or_insert_with(|| name.to_owned());
        }
        value
    });
    match unreadable.take() {
        Some(name) => Err(format!("{name} must be valid UTF-8")),
        None => config.map_err(|error| error.0),
    }
}

/// Files on this host, in the order in which Python opens them. The first failure ends it, as in
/// Python, so that a broken setup creates nothing more.
fn open_local(config: &Config, io: &mut Io<'_>, alone: bool) -> Result<(), String> {
    if let KeySource::Sqlite(path) = &config.auth.source {
        KeyRegistry::open(path, false).map_err(|_| messages::KEY_DB.to_owned())?;
    }
    if let Some(BudgetLocation::Sqlite { path, ledger_id }) =
        config.budget.as_ref().map(|b| &b.store)
    {
        prepare_budget_db(path, ledger_id.as_deref()).map_err(|error| match error {
            LedgerError::Invalid(why) => why.to_owned(),
            _ => messages::BUDGET_DB.to_owned(),
        })?;
    }
    if alone && (config.managed.stored.is_some() || config.managed.batches.is_some()) {
        io.note(
            "Not checked: the encryption keys and tables of stored_responses and managed_batches.",
        );
    }
    if let Some(slots) = &config.limits.concurrency
        && let SlotLocation::Directory(directory) = &slots.store
    {
        let (clients, teams) = (slots.clients.as_ref(), slots.teams.as_ref());
        let found = SlotDirectory::read(directory, clients, teams, &slots.membership);
        io.note(found.map_err(|error| error.0)?.notice());
    }
    if let Some(minutes) = &config.limits.minutes
        && let MinuteLocation::Sqlite(path) = &minutes.store
    {
        let limits = MinuteLimits {
            clients: minutes.clients.clone(),
            client_models: minutes.client_models.clone(),
            teams: minutes.teams.clone(),
            team_models: minutes.team_models.clone(),
            membership: minutes.membership.clone(),
        };
        SqliteMinutes::open(path, &limits, Arc::new(SystemClock::new()), Arc::new(|_| {}))
            .map_err(|_| messages::MINUTES_DB.to_owned())?;
    }
    if let Some(ReplayConfig::Sqlite(path)) = &config.limits.replay {
        check_replay(path).map_err(|Refused| {
            "Unable to open idempotency_db. Check file permissions and that this gateway created \
             it."
            .to_owned()
        })?;
    }
    Ok(())
}

/// The first claim creates this file, so a missing one is fine. Python doesn't look at it before
/// that claim, and then refuses every request with an idempotency key.
fn check_replay(path: &Path) -> Answer<()> {
    match paths::is_private_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Ok(true) => {}
        _ => return Err(Refused),
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let db = Connection::open_with_flags(path, flags)?;
    db.pragma_update(None, "trusted_schema", false)?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == 0 {
        // Python and this gateway fill in an empty file.
        let used = db.prepare("SELECT 1 FROM sqlite_master LIMIT 1")?.exists([])?;
        return if used { Err(Refused) } else { Ok(()) };
    }
    let expected = gw_store_local::ReplayCapacity::default();
    let saved: (i64, i64) =
        db.query_row("SELECT entries, bytes FROM replay_config WHERE id=1", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    let same = u64::try_from(saved.0) == Ok(expected.entries)
        && u64::try_from(saved.1) == Ok(expected.bytes);
    if version == 1 && same { Ok(()) } else { Err(Refused) }
}

/// The stores need something to run scripts on. Here they only compute their fingerprints.
struct Nothing;
impl Scripts for Nothing {
    fn run<'a>(
        &'a self,
        _: &'a Script,
        _: &'a [String],
        _: &'a [String],
    ) -> BoxFuture<'a, Result<LimitReply, ScriptError>> {
        Box::pin(async { Err(ScriptError::Lost) })
    }
}

fn endpoint(config: &gw_policy_config::ValkeyConfig) -> Endpoint {
    let address = match &config.address {
        ValkeyAddress::Tcp { host, port, tls } => {
            Address::Tcp { host: host.clone(), port: *port, tls: *tls }
        }
        ValkeyAddress::Unix { path } => Address::Unix(path.to_string_lossy().into_owned()),
    };
    Endpoint {
        address,
        username: config.username.as_ref().map(|name| name.expose().to_owned()),
        password: config.password.clone(),
        database: config.database,
    }
}

/// Every problem that a reader can find in the shared stores.
fn check_valkey(config: &Config, prints: &mut Fingerprints) -> Vec<String> {
    let Some(address) = &config.valkey else { return vec![] };
    let mut problems = Vec::new();
    let mut expected = Vec::new();
    let nothing: Arc<dyn Scripts> = Arc::new(Nothing);
    if let Some(minutes) = &config.limits.minutes
        && let MinuteLocation::Valkey { namespace } = &minutes.store
    {
        match ValkeyMinutes::new(nothing.clone(), namespace, minute_config(minutes)) {
            Ok(store) => {
                prints.minutes = Some(store.policy().to_owned());
                expected.push(("minutes", namespace, store.policy().to_owned()));
            }
            Err(error) => problems.push(error.0.to_owned()),
        }
    }
    if let Some(slots) = &config.limits.concurrency
        && let SlotLocation::Valkey { namespace } = &slots.store
    {
        let caps = SlotConfig {
            clients: slots.clients.clone(),
            teams: slots.teams.clone(),
            membership: slots.membership.clone(),
        };
        match ValkeySlots::new(nothing, namespace, caps) {
            Ok(store) => {
                prints.slots = Some(store.policy().to_owned());
                expected.push(("slots", namespace, store.policy().to_owned()));
            }
            Err(error) => problems.push(error.0.to_owned()),
        }
    }
    if let Some(ReplayConfig::Valkey { namespace, max_entries, max_replay_bytes }) =
        &config.limits.replay
    {
        // Entries, bytes, and the two lifetimes in milliseconds.
        let policy = format!("{max_entries}:{max_replay_bytes}:86400000:3600000");
        prints.replay = Some(policy.clone());
        expected.push(("idempotency", namespace, policy));
    }
    let budget = match config.budget.as_ref().map(|budget| &budget.store) {
        Some(BudgetLocation::Valkey { namespace, .. }) => Some(namespace),
        _ => None,
    };
    let client = match Client::new(endpoint(address)) {
        Ok(client) => client,
        Err(error) => {
            problems.push(format!("{error}. Check {URL_FIELD}."));
            return problems;
        }
    };
    let found = block_on(async {
        let mut found = Vec::new();
        match call(&client, &[&["PING"]]).await {
            Ok(Reply::Text(_)) => {}
            Ok(_) => return Ok(vec![format!("Valkey refuses commands. Check {URL_FIELD}.")]),
            Err(Refused) => {
                return Ok(vec![format!(
                    "Cannot reach or sign in to Valkey. Check {URL_FIELD}, the server and its \
                     certificate."
                )]);
            }
        }
        for (kind, namespace, policy) in &expected {
            match stored_policy(&client, kind, namespace).await {
                Ok(saved) if saved.iter().all(|saved| saved == policy) => {}
                Ok(_) => found.push(format!(
                    "{} was first used with other limits. Restore them, or drain all workers and \
                     use a new namespace.",
                    field(kind)
                )),
                Err(Refused) => {
                    found.push(format!("Valkey holds damaged state for {}.", field(kind)));
                }
            }
        }
        if let Some(namespace) = budget {
            let month = UtcDay::at(system_clock()()).month();
            let key = format!("{namespace}:month:{month}");
            match read_month(&client, &key, None).await.and_then(|read| month_marker(&key, &read)) {
                Ok(Some(_)) => {}
                Ok(None) => found.push(format!("The budget month {month} is sealed.")),
                Err(Refused) => found.push(format!(
                    "The budget month {month} is not provisioned, or its state is damaged. For a \
                     new month, run \"ledger month provision\"."
                )),
            }
        }
        Ok(found)
    });
    problems.extend(found.unwrap_or_default());
    problems
}

fn field(kind: &str) -> &'static str {
    match kind {
        "minutes" => "valkey_limits_namespace",
        "slots" => "valkey_concurrency_namespace",
        _ => "valkey_idempotency_namespace",
    }
}

fn minute_config(minutes: &gw_policy_config::MinuteConfig) -> MinuteConfig {
    let bounds = |b: &gw_types::Bounds| Bounds { rpm: b.rpm, tpm: b.tpm };
    fn map<K: Ord + Clone, A, B>(from: &BTreeMap<K, A>, to: impl Fn(&A) -> B) -> BTreeMap<K, B> {
        from.iter().map(|(key, value)| (key.clone(), to(value))).collect()
    }
    MinuteConfig {
        clients: minutes.clients.as_ref().map(|limits| map(limits, bounds)),
        client_models: map(&minutes.client_models, bounds),
        teams: minutes.teams.as_ref().map(|limits| map(limits, bounds)).unwrap_or_default(),
        team_models: map(&minutes.team_models, bounds),
        membership: minutes.membership.clone(),
    }
}

/// The fingerprints that a namespace already holds. None if it is unused.
async fn stored_policy(client: &dyn Transport, kind: &str, namespace: &str) -> Answer<Vec<String>> {
    let hex: String = namespace.bytes().map(|byte| format!("{byte:02x}")).collect();
    let prefix = format!("forgebench:{kind}:v1:{{{hex}}}");
    let text = |reply: Reply| match reply {
        Reply::Text(text) => String::from_utf8(text).map(Some).map_err(|_| Refused),
        Reply::Nil => Ok(None),
        _ => Err(Refused),
    };
    if kind == "slots" {
        let read = ["ZRANGEBYLEX", &prefix, "[g:", "(g;"];
        let Reply::List(found) = call(client, &[&read]).await? else { return Err(Refused) };
        let found = found.into_iter().map(|reply| {
            let policy = text(reply)?.ok_or(Refused)?;
            policy.strip_prefix("g:").map(str::to_owned).ok_or(Refused)
        });
        return found.collect();
    }
    let suffixes: &[&str] = if kind == "minutes" { &["active", "pending"] } else { &["markers"] };
    let mut found = Vec::new();
    for suffix in suffixes {
        let key = format!("{prefix}:{suffix}");
        let Some(policy) = text(call(client, &[&["HGET", &key, "policy"]]).await?)? else {
            continue;
        };
        // The active minute stands before its fingerprint.
        found.push(match (*suffix, policy.split_once(':')) {
            ("active", Some((_, policy))) => policy.to_owned(),
            ("active", None) => return Err(Refused),
            _ => policy,
        });
    }
    Ok(found)
}

/// Load the configuration with the Python gateway too, and print every difference.
fn compare(
    python: &std::ffi::OsStr,
    config: Option<&Config>,
    prints: &Fingerprints,
    problem: Option<&str>,
    io: &mut Io<'_>,
) -> u8 {
    // -P keeps the current directory out of the module path.
    let output = Command::new(python)
        .args(["-P", "-c", include_str!("against.py")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let answer = output.ok().filter(|output| output.status.success()).and_then(|output| {
        let last = output.stdout.trim_ascii().rsplit(|b| *b == b'\n').next()?.to_vec();
        Some(JsonText::provider(Bytes::from(last)).ok()?.value())
    });
    let Some(answer) = answer else {
        return io.fail("Not compared: the Python gateway could not run. Check --python.");
    };
    if answer.get("missing").is_some() {
        return io.fail("Not compared: the Python gateway is not installed for this interpreter.");
    }
    let theirs = answer.get("problem").and_then(Value::as_str);
    let mut differences = Vec::new();
    match (problem, theirs) {
        (None, Some("")) => differences.push("Python refuses this configuration.".to_owned()),
        (None, Some(why)) => differences.push(format!("Python refuses this configuration: {why}")),
        (Some(_), None) => differences.push("Python accepts this configuration.".to_owned()),
        (Some(ours), Some(why)) if !why.is_empty() && ours != why => {
            differences.push(format!("Python gives another reason: {why}"));
        }
        _ => {}
    }
    if let (Some(config), None) = (config, theirs) {
        if answer.get("routes") != Some(&routes(config)) {
            differences.push("Aliases, their order or their models differ.".to_owned());
        }
        let shared =
            [("minutes", &prints.minutes), ("slots", &prints.slots), ("replay", &prints.replay)];
        for (name, ours) in shared {
            // Without a Valkey connection there is still a fingerprint to compare.
            if answer.get(name).and_then(Value::as_str) != ours.as_deref() {
                differences.push(format!("The fingerprints for shared {name} differ."));
            }
        }
    }
    for difference in &differences {
        io.note(&format!("Differs from Python: {difference}"));
    }
    if differences.is_empty() {
        return io.answer("Python reads this configuration the same way.");
    }
    crate::FAILED
}

/// Aliases in order, each with the family and model of its targets.
fn routes(config: &Config) -> Value {
    let target = |target: &&gw_types::Target| -> Value {
        vec![Value::from(target.family.0), target.model.as_str().into()].into()
    };
    let route = |alias: &String| {
        let targets = config.routes.get(alias).map(Route::destinations).unwrap_or_default();
        let targets: Vec<Value> = targets.iter().map(target).collect();
        Value::Array(vec![alias.as_str().into(), targets.into()])
    };
    config.alias_order.iter().map(route).collect::<Vec<_>>().into()
}
