//! Commands for an operator, ported from `reconcile_batches.py`. `gw-cli` reads the standard
//! input and prints the result.
//!
//! | Command | Input besides `ledger_id` | Effect |
//! | --- | --- | --- |
//! | `inspect` | `after`, optional | Lists jobs that aren't done, 20 at a time |
//! | `release` | `attempt` | Returns the money of a job that was never sent |
//! | `bind` | `attempt`, `provider_id` | Attaches the provider's job, if it carries the job's marker |
//! | `refresh` | `attempt` | Asks the provider about one job, and settles it if it ended |
//! | `abandon` | `attempt`, `evidence` | Returns the money of a dispatched job that never arrived |
//! | `deletes` | nothing | Finds out how deletions ended whose answer was lost |
//!
//! None of them submits, cancels or lists anything at the provider. The last two are new:
//!
//! - `abandon` is for a crash between the claim and the POST. Nothing on this side can tell it from
//!   a crash right after the POST. Look for `forgebench_batch_intent` in the provider's project
//!   first. If the job is there, use `bind`. Only if it isn't, pass
//!   `"evidence": "confirmed_non_submission"`. A claim younger than ten minutes or twice the
//!   longest timeout is refused with a conflict, because its POST may still be on the way. For a
//!   claim that Python made, that time begins with the first `abandon`. Look again after it.
//! - `deletes` must run while no gateway is deleting a file.

use crate::batches::Phase;
use crate::batches::exchange::{Step, blocking};
use crate::error::{Error, Result};
use crate::service::Batches;
use crate::text::{exactly, is_remote, object, only};
use gw_types::{JsonText, Units, Value};

/// The names of the commands.
pub const COMMANDS: [&str; 6] = ["inspect", "release", "bind", "refresh", "abandon", "deletes"];
const PAGE: usize = 20;

/// Run one command. `input` is the JSON object from the standard input.
pub async fn run(service: &Batches, command: &str, input: &[u8]) -> Result<Value> {
    let wrong = Error::Refused(400, None);
    if input.len() > 4096 {
        return Err(wrong);
    }
    let input = JsonText::client(input.to_vec().into()).map_err(|_| wrong.clone())?.value();
    let text = |name: &str| input.get(name).and_then(Value::as_str).map(str::to_owned);
    let store = service.store().clone();
    if text("ledger_id").as_deref() != Some(store.ledger_id()) {
        return Err(wrong);
    }
    if command == "inspect" {
        let after = match input.get("after") {
            None => 0,
            Some(after) => {
                after.as_u64().and_then(|n| i64::try_from(n).ok()).ok_or(wrong.clone())?
            }
        };
        if !only(&input, &["ledger_id", "after"]) {
            return Err(wrong);
        }
        let jobs = blocking(move || store.unfinished(after, PAGE + 1)).await?;
        let mut list = Vec::new();
        for (_, job) in jobs.iter().take(PAGE) {
            let Units(estimate) = job.estimate()?;
            list.push(object([
                ("attempt", job.attempt.as_str().into()),
                ("stage", job.phase.name().into()),
                ("estimate", u64::try_from(estimate).map_err(|_| Error::Failed)?.into()),
            ]));
        }
        let next = if jobs.len() > PAGE { jobs.get(PAGE - 1).map(|(at, _)| *at) } else { None };
        return Ok(object([
            ("unresolved", list.into()),
            ("next", next.map_or(Value::Null, Value::from)),
        ]));
    }
    if command == "deletes" {
        if !exactly(&input, &["ledger_id"]) {
            return Err(wrong);
        }
        let (mut deleted, mut restored, mut unknown) = (0u64, 0u64, 0u64);
        let mut after = 0;
        loop {
            let own = store.clone();
            let page = blocking(move || own.deleting(after, 100)).await?;
            let Some((last, _)) = page.last() else { break };
            after = *last;
            for (_, file) in page {
                let gone = match file {
                    Ok(file) => service.finish_delete(file).await,
                    Err(error) => Err(error),
                };
                match gone {
                    Ok(true) => deleted += 1,
                    Ok(false) => restored += 1,
                    Err(_) => unknown += 1,
                }
            }
        }
        return Ok(object([
            ("deleted", deleted.into()),
            ("restored", restored.into()),
            ("unknown", unknown.into()),
        ]));
    }
    let names: &[&str] = match command {
        "bind" => &["ledger_id", "attempt", "provider_id"],
        "abandon" => &["ledger_id", "attempt", "evidence"],
        "release" | "refresh" => &["ledger_id", "attempt"],
        _ => return Err(wrong),
    };
    if !exactly(&input, names) {
        return Err(wrong);
    }
    let attempt = text("attempt").ok_or(wrong.clone())?;
    let own = store.clone();
    let job = blocking(move || own.attempt(&attempt)).await?;
    let stage = |name: &str| object([("stage", name.into())]);
    if command == "release" {
        blocking(move || store.release_pending(&job)).await?;
        return Ok(stage("released"));
    }
    if command == "abandon" {
        if text("evidence").as_deref() != Some("confirmed_non_submission") {
            return Err(wrong);
        }
        let quiet = service.quiet_seconds();
        if !blocking(move || store.release_dispatched(&job, quiet)).await? {
            return Err(Error::Conflict);
        }
        return Ok(stage("released"));
    }
    let remote = text("provider_id");
    let step = match (command, &remote, job.phase) {
        ("bind", Some(id), Phase::Dispatched) if is_remote(id, "batch_") => Step::Bind(id),
        ("refresh", None, Phase::Live | Phase::Reporting) => Step::Refresh,
        _ => return Err(wrong),
    };
    Ok(stage(service.ask(job, step).await?.phase.name()))
}
