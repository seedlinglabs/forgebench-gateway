//! `ledger`: spending limits, replay claims and slots. Replaces `provision_budget`,
//! `valkey_policy` and the `reconcile_*` modules.

use crate::args::{Need, Opt, Stop, Word, any, parse_all};
use crate::request::{Answer, Fields, Refused, count, dumps, object, units};
use crate::{Batches, Env, Io, paths, replay, slots, stored, valkey};
use gw_store_sqlite::{LedgerError, ScopeCap, provision_budget_db, reconcile};
use gw_types::Value;
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;

const USAGE: &str = "\
usage: forgebench-gateway ledger COMMAND ...

Create and close:
  provision --db PATH                          New SQLite ledger. Prints its budget_ledger_id.
  month provision --namespace NAME --month YYYY-MM   New month in Valkey. Prints its key.
  month seal --namespace NAME --month YYYY-MM        Close an elapsed, settled month.

Read:
  report --namespace NAME --day YYYY-MM-DD     Balances in Valkey as JSON.

Reconcile, with one JSON object on stdin:
  sqlite {pending,inspect,apply}   Attempts of the gateway's SQLite ledger.
  scope {inspect,apply}            One old reservation in one SQLite scope.
  stored {inspect,apply}           Attempts of stored responses.
  batches {inspect,release,bind,refresh,abandon,deletes}   Batches, with the gateway's settings.
  valkey {pending,inspect,apply}   Attempts and allowances in Valkey.
  replay {inspect}                 Idempotency claims in SQLite.
  slots {pending,release}          Concurrency tickets in Valkey.

Add --help to a command for its input and for what you must verify first.";

const SQLITE: &str = r#"Offline discovery and reconciliation of standalone spend policy attempts.

Use pending with {"path":"/absolute/spend.db"} to find ordinary holds.
Pass the returned cursor with the same path until the cursor is null.
Results exclude managed operations and pre-group ledger entries.

Stop all workers and back up the database. For inspect, pipe a private JSON object on stdin.
    {"path":"/absolute/spend.db","attempt":"<attempt ID>","estimate":100000}

For apply, add "actual", "evidence" and "reference" to the same object.
Use "exact_spend" for positive spend in the original unit and
"confirmed_non_spend" for zero. Verify the charge independently and keep
the opaque record ID and supporting evidence privately. Use only non-secret
identifiers. Pending holds stay in place until explicitly settled. Inspect
may include a provider and request ID for a pending attempt. Keep that
lookup private and verify the charge separately before applying it.

This command requires the original group binding recorded at admission.
For older entries, use "ledger scope" with independently verified scope
and spend evidence for each exact reservation."#;

const SCOPE: &str = r#"Offline operator tool. Stop all workers and back up the database first.

For inspect, pipe one private JSON object on stdin.
    {"path":"/absolute/budget.db","scope":"client/period/unit","limit":100}
Returns pending count and total held. Add "attempt" and "estimate" together
to check one exact reservation against your private dispatch records.

For apply, supply all five fields plus "actual", "evidence" and "reference".
Use evidence "exact_spend" for positive integer spend in the original unit,
or "confirmed_non_spend" for zero only. Verify the exact attempt and final
charge independently. Age, timeout and missing usage are insufficient.
Reference is a nonempty opaque record ID. Keep the evidence and audit trail
externally. This tool checks the attestation, cannot verify its truth, and
never prints identifiers or persists the reference. Never include secrets.
Identical settlements succeed again. Conflicts fail without changing spend.
Use "ledger sqlite" for atomic settlement of standalone policy attempts."#;

const BATCHES: &str = r#"Resolve batch holds with the settings and policy of the gateway.

Pipe one private JSON object on stdin. Every command needs the policy's ledger_id.
    inspect   {"ledger_id":"<ID>","after":0}   Batches that aren't done. Page with "next".
    release   {"ledger_id":"<ID>","attempt":"<attempt ID>"}   Refund a batch that was never sent.
    bind      add "provider_id"   Attach the provider's batch, if it carries this batch's marker.
    refresh   {"ledger_id":"<ID>","attempt":"<attempt ID>"}   Ask the provider about one batch.
    abandon   add "evidence":"confirmed_non_submission"   Refund a batch whose submission got lost.
    deletes   {"ledger_id":"<ID>"}   Find out how deletions ended whose answer was lost.

A "dispatched" batch may be running at the provider. Look there for its metadata
forgebench_batch_intent first. If you find the batch, use bind. Only if the provider has no record
of it, use abandon. A claim younger than ten minutes is refused, because its request may still be
on the way. For a claim made by Python that time begins with the first abandon.
Run deletes only while no gateway deletes a file. No command submits or cancels a batch."#;

/// Python: `reconcile_batches.py`. `abandon` and `deletes` are new.
fn batches(args: &[OsString], io: &mut Io<'_>, tool: Option<Batches>) -> u8 {
    const ACTIONS: [&str; 6] = ["inspect", "release", "bind", "refresh", "abandon", "deletes"];
    let action = match args {
        [only] => only.to_str().unwrap_or_default(),
        _ => "",
    };
    if action == "-h" || action == "--help" {
        let usage = format!("usage: forgebench-gateway ledger batches {{{}}}", ACTIONS.join(","));
        return io.answer(&format!("{usage} < request.json\n\n{BATCHES}"));
    }
    if io.terminal || !ACTIONS.contains(&action) {
        let first = "inspect, release, bind, refresh, abandon";
        return io.misuse(&format!("Expected {first} or deletes and a JSON object on stdin"));
    }
    let Some(tool) = tool else {
        return io.fail("This build has no provider client. Use the gateway's own binary.");
    };
    let mut input = Vec::new();
    let read = (&mut *io.stdin).take(4097).read_to_end(&mut input);
    let answer = read.ok().filter(|_| input.len() <= 4096);
    match answer.and_then(|_| tool(action, &input, io.env)) {
        Some(text) => io.answer(&text),
        None => io.fail("Unable to verify the batch or access the original ledger"),
    }
}

pub(crate) fn run(args: &[OsString], io: &mut Io<'_>, host: Option<Batches>) -> u8 {
    let (command, rest) = match args.split_first() {
        Some((command, rest)) => (command.to_str().unwrap_or_default(), rest),
        None => return io.misuse(USAGE),
    };
    let both = &["inspect", "apply"][..];
    let all = &["pending", "inspect", "apply"][..];
    match command {
        "-h" | "--help" if rest.is_empty() => io.answer(USAGE),
        "provision" => provision(rest, io),
        "month" => valkey::month(rest, io),
        "report" => valkey::report(rest, io),
        "sqlite" => reconcile_with(rest, io, command, SQLITE, all, sqlite),
        "scope" => reconcile_with(rest, io, command, SCOPE, both, scope),
        "stored" => reconcile_with(rest, io, command, stored::HELP, both, stored::run),
        "batches" => batches(rest, io, host),
        "valkey" => reconcile_with(rest, io, command, valkey::HELP, all, valkey::run),
        "replay" => reconcile_with(rest, io, command, replay::HELP, &["inspect"], replay::run),
        "slots" => {
            reconcile_with(rest, io, command, slots::HELP, &["pending", "release"], slots::run)
        }
        _ => io.misuse("Unexpected ledger command. Use --help for details."),
    }
}

type Tool = fn(&str, Fields, Env<'_>) -> Answer<Value>;

/// `reconcile_budget._run_cli`: one action, one JSON object in, one out.
fn reconcile_with(
    args: &[OsString],
    io: &mut Io<'_>,
    name: &str,
    help: &str,
    actions: &[&str],
    tool: Tool,
) -> u8 {
    let action = match args {
        [only] => only.to_str().unwrap_or_default(),
        _ => "",
    };
    if action == "-h" || action == "--help" {
        let actions = actions.join(",");
        let usage = format!("usage: forgebench-gateway ledger {name} {{{actions}}} < request.json");
        return io.answer(&format!("{usage}\n\n{help}"));
    }
    if io.terminal || !actions.contains(&action) {
        let actions = actions.join(" or ");
        return io.misuse(&format!("Expected {actions} and a JSON object on stdin"));
    }
    let answer = Fields::read(io.stdin).and_then(|fields| tool(action, fields, io.env));
    match answer.and_then(|answer| dumps(&answer)) {
        Ok(text) => io.answer(&text),
        // What went wrong can repeat the input, so Python doesn't say it either.
        Err(Refused) => io.fail("Request rejected or database unavailable"),
    }
}

fn provision(args: &[OsString], io: &mut Io<'_>) -> u8 {
    const HELP: &str = "\
usage: forgebench-gateway ledger provision --db PATH

Create a new standalone ledger offline and print the policy's budget_ledger_id.

  --db PATH   New absolute path in a private state directory";
    let options = [Opt { name: "--db", value: Some(any), need: Need::Required }];
    let line = match parse_all(args, &options, &Word::None) {
        Ok(line) => line,
        Err(Stop::Help) => return io.answer(HELP),
        Err(Stop::Misused) => return io.misuse(HELP),
    };
    let create = |path: &Path| -> Result<String, LedgerError> {
        if path.to_str().is_none_or(|path| !path.starts_with('/')) {
            return Err(LedgerError::Invalid("Expected an absolute path"));
        }
        let path = paths::tidy(path);
        if !paths::is_private_directory(paths::parent(&path))? {
            return Err(LedgerError::Invalid("Expected a private directory"));
        }
        provision_budget_db(&path)
    };
    match create(line.value("--db").unwrap_or_default().as_ref()) {
        Ok(id) => io.answer(&id),
        Err(_) => {
            io.fail("Cannot provision budget. Check the private directory and existing state.")
        }
    }
}

/// Python: `reconcile_policy.py`.
fn sqlite(action: &str, mut fields: Fields, _: Env<'_>) -> Answer<Value> {
    let path = fields.path()?;
    if action == "pending" {
        let cursor = if fields.is_empty() { String::new() } else { fields.text("cursor")? };
        fields.end()?;
        let page = reconcile::pending(&path, &cursor)?;
        let record = |found: reconcile::Pending| {
            object([("attempt", found.attempt.into()), ("estimate", units(found.estimate))])
        };
        return Ok(object([
            ("records", page.records.into_iter().map(record).collect::<Vec<_>>().into()),
            ("conflicts", count(page.conflicts)),
            ("cursor", page.cursor.map_or(Value::Null, Value::from)),
        ]));
    }
    let settlement = if action == "apply" { Some(settlement(&mut fields)?) } else { None };
    let (attempt, estimate) = fields.hold()?;
    let report = match settlement {
        Some(settlement) => reconcile::apply(&path, &attempt, estimate, settlement)?,
        None => reconcile::inspect(&path, &attempt, estimate)?,
    };
    let mut answer = object([
        ("status", if report.pending > 0 { "pending" } else { "settled" }.into()),
        ("scopes", count(report.scopes)),
        ("pending", count(report.pending)),
    ]);
    if let Some((provider, id)) = report.provider_request {
        answer.set("provider", provider.into());
        answer.set("provider_request_id", id.into());
    }
    if report.operation_owned {
        answer.set("operation_owned", true.into());
    }
    Ok(answer)
}

fn settlement(fields: &mut Fields) -> Answer<reconcile::Settlement> {
    let actual = fields.settlement()?;
    // The text and the amount were checked together above.
    let evidence = match actual.0 {
        0 => reconcile::Evidence::ConfirmedNonSpend,
        _ => reconcile::Evidence::ExactSpend,
    };
    Ok(reconcile::Settlement::new(actual, evidence, "checked")?)
}

/// Python: `reconcile_budget.py`.
fn scope(action: &str, mut fields: Fields, _: Env<'_>) -> Answer<Value> {
    let path = fields.path()?;
    let scope = ScopeCap { scope: fields.text("scope")?, cap: fields.amount("limit")? };
    if action == "apply" {
        let settlement = settlement(&mut fields)?;
        let (attempt, estimate) = fields.hold()?;
        reconcile::apply_scope(&path, &scope, &attempt, estimate, settlement)?;
        return Ok(object([("status", "settled".into())]));
    }
    if fields.is_empty() {
        let report = reconcile::inspect_scope(&path, &scope)?;
        return Ok(object([("pending", count(report.pending)), ("held", units(report.held))]));
    }
    let (attempt, estimate) = fields.hold()?;
    let pending = reconcile::inspect_scope_attempt(&path, &scope, &attempt, estimate)?;
    Ok(object([("status", if pending { "pending" } else { "settled" }.into())]))
}
