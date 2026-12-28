//! Talking to the provider about one job. Ported from `standalone_batch_jobs.py`.
//!
//! Each POST needs a claim that is already in the database. Everything else is a GET, which can
//! be repeated by any process at any time.

use crate::batches::evidence::{above_floor, creation, is_batch, snapshot};
use crate::batches::output::{MAX_BYTES, Projected, Tally, project};
use crate::batches::pricing::Quote;
use crate::batches::{Job, Phase, result_id};
use crate::error::{EVIDENCE, Error, Result, evidence};
use crate::files::{File, upstream};
use crate::http::{Ask, Http, METADATA, Method, attempt, exchange as send, object as reply_object};
use crate::room::Room;
use crate::service::Route;
use crate::store::BatchStore;
use crate::text::{digest, object};
use bytes::Bytes;
use gw_types::{PyStyle, Sent, Units, Value, py_dumps};
use std::sync::Arc;

/// Run blocking work. It finishes even if the caller stops waiting.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await.unwrap_or(Err(Error::Failed))
}

/// What to ask the provider.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Step<'a> {
    /// The one submission. Needs a dispatched job.
    Create,
    /// The one cancel request. Needs its claim.
    Cancel,
    /// How the job is doing.
    Refresh,
    /// The same for a job whose ID an operator found.
    Bind(&'a str),
}

pub(crate) struct Failure {
    pub error: Error,
    /// The provider client proved that no byte of the request left.
    pub unsent: bool,
    /// The provider's ID of the job is stored, so whatever failed later, polling goes on.
    pub observed: bool,
    /// The provider was too busy for the submission and took nothing. For the log.
    pub busy: Option<String>,
}
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self { error, unsent: false, observed: false, busy: None }
    }
}

/// One request about a job, and then whatever its answer makes possible.
pub(crate) async fn exchange(
    store: &Arc<BatchStore>,
    http: &dyn Http,
    route: &Route,
    job: Job,
    step: Step<'_>,
    room: Option<&Room>,
) -> std::result::Result<Job, Failure> {
    if job.route != route.binding {
        return Err(Error::Unavailable.into());
    }
    match job.phase {
        Phase::Done => return Ok(job),
        Phase::Reporting => return Ok(reconcile(store, http, route, job, room).await?),
        _ => {}
    }
    let known = match step {
        Step::Bind(id) if job.remote.is_none() => Some(id.to_owned()),
        _ => job.remote.clone(),
    };
    let allowed = match step {
        Step::Create => job.phase == Phase::Dispatched && known.is_none(),
        Step::Cancel => job.phase == Phase::Live && job.cancel_sent && known.is_some(),
        Step::Refresh | Step::Bind(_) => known.is_some(),
    };
    if !allowed {
        return Err(Error::Conflict.into());
    }
    const BATCHES: &str = "/v1/batches";
    let path = match (&known, step) {
        (None, _) => BATCHES.to_owned(),
        (Some(id), Step::Cancel) => format!("{BATCHES}/{id}/cancel"),
        (Some(id), _) => format!("{BATCHES}/{id}"),
    };
    let mut ask = Ask::get(&path, METADATA);
    if matches!(step, Step::Create | Step::Cancel) {
        ask.method = Method::Post;
        ask.mime = Some("application/json".to_owned());
    }
    if step == Step::Create {
        let body = py_dumps(&creation(&job), PyStyle::Compact).map_err(|_| Error::Failed)?;
        ask.body = body.into();
    }
    let cx = attempt(&route.target);
    let answer = send(http, &route.target, &cx, ask).await;
    let answer = answer.map_err(|error| {
        let unsent = cx.sent() == Sent::No;
        let busy = (step == Step::Create && cx.turned_away()).then(|| {
            let id = cx.upstream_id().unwrap_or_else(|| "unknown".to_owned());
            // `status` is what the client sees, a 502.
            let status =
                if let Error::Provider(status) = &error { *status } else { error.status() };
            format!("The provider was too busy. Status {status}, its request {id}")
        });
        Failure { error, unsent, observed: false, busy }
    })?;
    let data = reply_object(&answer)?;
    evidence(is_batch(&data))?;
    let (seen, terminal) = snapshot(&job, &data, route.target.key.expose(), known.as_deref())?;
    let own = store.clone();
    let fresh = blocking(move || own.observe(&job, seen, terminal)).await?;
    if !terminal {
        return Ok(fresh);
    }
    let settled = reconcile(store, http, route, fresh, room).await;
    settled.map_err(|error| Failure { observed: true, ..error.into() })
}

struct Proof {
    file: File,
    projected: Projected,
}

/// Download one result file and check it. Only its measures stay in memory.
async fn proof(
    http: &dyn Http,
    route: &Route,
    job: &Arc<Job>,
    kind: &'static str,
    room: Option<&Room>,
) -> Result<Proof> {
    let snapshot = job.snapshot.as_ref().ok_or(EVIDENCE)?;
    let remote = result_id(snapshot, kind).ok_or(EVIDENCE)?;
    let (created, size) = upstream::describe(http, &route.target, remote, "batch_output").await?;
    evidence(size > 0 && size <= MAX_BYTES as u64)?;
    // The poller settles one job at a time and needs no room.
    let _memory = match room {
        Some(room) => Some(room.wait(u32::try_from(size / 1024 + 1).map_err(|_| EVIDENCE)?).await?),
        None => None,
    };
    let raw = upstream::content(http, &route.target, remote, size, MAX_BYTES).await?;
    let (own, remote) = (job.clone(), remote.to_owned());
    blocking(move || {
        let projected = project(&raw, kind, &Quote::read(&own.quote)?, false)?;
        let contract = object([
            ("kind", kind.into()),
            ("model", own.binding().get("model").cloned().ok_or(EVIDENCE)?),
            ("quote", own.quote.clone()),
            ("digest", digest(&raw).into()),
        ]);
        let file = File {
            handle: File::new_handle(),
            owner: own.owner.clone(),
            route: own.route.clone(),
            upstream: remote,
            created,
            size: u64::try_from(projected.size).map_err(|_| EVIDENCE)?,
            wire_size: size,
            contract,
        };
        Ok(Proof { file, projected })
    })
    .await
}

/// Check the results of a job that ended, then charge it. Anyone can repeat this until it works:
/// the same job, results and quote give the same amount.
pub(crate) async fn reconcile(
    store: &Arc<BatchStore>,
    http: &dyn Http,
    route: &Route,
    job: Job,
    room: Option<&Room>,
) -> Result<Job> {
    if job.phase != Phase::Reporting || job.route != route.binding {
        return Err(Error::Conflict);
    }
    let job = Arc::new(job);
    let snapshot = job.snapshot.as_ref().ok_or(EVIDENCE)?;
    let counted = |name: &str| {
        let counts = snapshot.get("request_counts").and_then(|counts| counts.get(name));
        counts.and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or(EVIDENCE)
    };
    let mut files = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut tally: Option<Tally> = None;
    for (kind, count) in [("output", "completed"), ("error", "failed")] {
        if result_id(snapshot, kind).is_none() {
            continue;
        }
        let Proof { file, projected } = proof(http, route, &job, kind, room).await?;
        evidence(projected.ids.len() == counted(count)? && seen.is_disjoint(&projected.ids))?;
        seen.extend(projected.ids);
        files.push(file);
        if kind == "output" {
            tally = Some(projected.tally);
        }
    }
    let (own, job) = (store.clone(), job.clone());
    blocking(move || {
        let snapshot = job.snapshot.as_ref().ok_or(EVIDENCE)?;
        let (prompt, completion, cost) =
            Quote::read(&job.quote)?.settle(snapshot, tally.as_ref())?;
        above_floor(snapshot, prompt, completion)?;
        own.settle(&job, Units(cost.into()), &files)
    })
    .await
}

/// A result file for the client. The bytes must be those that were charged.
pub(crate) async fn result(http: &dyn Http, route: &Route, file: Arc<File>) -> Result<Vec<u8>> {
    let raw: Bytes =
        upstream::content(http, &route.target, &file.upstream, file.wire_size, MAX_BYTES).await?;
    blocking(move || {
        let known = file.contract.get("digest").and_then(Value::as_str);
        evidence(known == Some(&digest(&raw)))?;
        let quote = Quote::read(file.contract.get("quote").ok_or(EVIDENCE)?)?;
        let made = project(&raw, file.kind(), &quote, true)?;
        evidence(u64::try_from(made.size).is_ok_and(|size| size == file.size))?;
        Ok(made.data)
    })
    .await
}
