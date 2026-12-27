//! What the provider says about a job, and what of that is believed. Ported from `_snapshot` and
//! `public` in `standalone_batch_jobs.py`.

use crate::batches::pricing::{TERMINAL, completed, count};
use crate::batches::{Job, Phase};
use crate::error::{EVIDENCE, Error, INVALID, Result, evidence, valid};
use crate::files::input::Endpoint;
use crate::text::{get, is_model, is_remote, object, only, same};
use bytes::Bytes;
use gw_types::{JsonText, Value};

const INTENT: &str = "forgebench_batch_intent";
const ACTIVE: [&str; 4] = ["validating", "in_progress", "finalizing", "cancelling"];
const TIMES: [&str; 9] = [
    "created_at",
    "expires_at",
    "in_progress_at",
    "finalizing_at",
    "cancelling_at",
    "cancelled_at",
    "completed_at",
    "failed_at",
    "expired_at",
];
const TOTALS: [&str; 5] =
    ["input_tokens", "output_tokens", "prompt_tokens", "completion_tokens", "total_tokens"];
const MAX_TOKENS: u64 = (1 << 31) - 1;

/// A client's request for a batch.
#[derive(Debug)]
pub(crate) struct Submission {
    pub file: String,
    pub endpoint: String,
    pub metadata: Option<Value>,
}

impl Submission {
    pub fn read(raw: Bytes) -> Result<Self> {
        let body = JsonText::client(raw).map_err(|_| INVALID)?.value();
        valid(only(&body, &["input_file_id", "endpoint", "completion_window", "metadata"]))?;
        let text = |name: &str| body.get(name).and_then(Value::as_str).ok_or(INVALID);
        let (file, endpoint) = (text("input_file_id")?, text("endpoint")?);
        // OpenAI's. No route here has the last two, which is found out after the file.
        let known = ["/v1/completions", "/v1/responses"].contains(&endpoint);
        valid(is_remote(file, "file-") && (known || Endpoint::read(endpoint).is_some()))?;
        valid(text("completion_window")? == "24h")?;
        let metadata = get(&body, "metadata").cloned();
        if let Some(metadata) = &metadata {
            // One of OpenAI's sixteen places is ours.
            let members = metadata.as_object().filter(|m| m.len() < 16).ok_or(INVALID)?;
            valid(members.iter().all(|(name, value)| {
                (1..=64).contains(&name.chars().count())
                    && name != INTENT
                    && value.as_str().is_some_and(|value| value.chars().count() <= 512)
            }))?;
        }
        Ok(Self { file: file.to_owned(), endpoint: endpoint.to_owned(), metadata })
    }
}

/// The client's metadata and the marker of this submission.
pub(crate) fn metadata(job: &Job) -> Value {
    let mut all = job.metadata.clone().unwrap_or_else(|| object([]));
    all.set(INTENT, job.marker.as_str().into());
    all
}

/// The body of the one POST.
pub(crate) fn creation(job: &Job) -> Value {
    object([
        ("metadata", metadata(job)),
        ("input_file_id", job.input_remote.as_str().into()),
        ("endpoint", job.binding().get("endpoint").cloned().unwrap_or(Value::Null)),
        ("completion_window", "24h".into()),
    ])
}

fn order(status: Option<&str>) -> Option<usize> {
    ACTIVE.iter().position(|known| Some(*known) == status)
}

/// Check the provider's answer against the submission and against everything it said before.
/// Returns what is kept of it and whether the job ended.
pub(crate) fn snapshot(
    job: &Job,
    data: &Value,
    key: &str,
    expected: Option<&str>,
) -> Result<(Value, bool)> {
    let text = |name: &str| data.get(name).and_then(Value::as_str);
    let binding = job.binding();
    let requests = binding.get("ids").and_then(Value::as_array).ok_or(EVIDENCE)?.len();
    let endpoint = binding.get("endpoint").and_then(Value::as_str).ok_or(EVIDENCE)?;
    let id = text("id").filter(|id| is_remote(id, "batch_")).ok_or(EVIDENCE)?;
    evidence(
        text("object") == Some("batch")
            && expected.is_none_or(|expected| expected == id)
            && !id.contains(key)
            && data.get("metadata").is_some_and(|sent| same(sent, &metadata(job)))
            && text("input_file_id") == Some(&job.input_remote)
            && text("completion_window") == Some("24h")
            && text("endpoint") == Some(endpoint),
    )?;
    let none = object([]);
    let previous = job.snapshot.as_ref().unwrap_or(&none);
    let status = text("status").ok_or(EVIDENCE)?;
    let terminal = TERMINAL.contains(&status);
    evidence(terminal || order(Some(status)).is_some())?;
    if !terminal && job.snapshot.is_some() {
        let before = order(previous.get("status").and_then(Value::as_str)).ok_or(EVIDENCE)?;
        evidence(order(Some(status)).is_some_and(|now| now >= before))?;
    }
    let mut kept =
        object([("id", id.into()), ("endpoint", endpoint.into()), ("status", status.into())]);
    if let Some(model) = get(data, "model") {
        let upstream = job.quote.get("upstream").and_then(Value::as_str).ok_or(EVIDENCE)?;
        evidence(model.as_str().is_some_and(|model| is_model(model, upstream)))?;
        kept.set("model", model.clone());
    }
    let created = count(data.get("created_at"))?;
    for name in TIMES {
        let Some(stamp) = get(data, name) else { continue };
        let time = count(Some(stamp))?;
        evidence(time > 0 && time < 1 << 63 && time >= created)?;
        evidence(previous.get(name).is_none_or(|before| before == stamp))?;
        kept.set(name, stamp.clone());
    }
    let mut seen = vec![job.input_remote.as_str()];
    for name in ["output_file_id", "error_file_id"] {
        let value = get(data, name);
        if let Some(before) = get(previous, name) {
            evidence(value == Some(before))?;
        }
        let Some(value) = value else { continue };
        let file = value.as_str().filter(|file| is_remote(file, "file-")).ok_or(EVIDENCE)?;
        evidence(!seen.contains(&file) && !file.contains(key))?;
        seen.push(file);
        kept.set(name, value.clone());
    }
    let prior = get(previous, "request_counts");
    let counts = get(data, "request_counts");
    if counts.is_some() || prior.is_some() {
        let mut current = object([]);
        let mut numbers = [0; 3];
        for (slot, name) in numbers.iter_mut().zip(["total", "completed", "failed"]) {
            let value = count(counts.and_then(|counts| counts.get(name)))?;
            let before = prior.map_or(Ok(0), |prior| count(prior.get(name)))?;
            evidence(before <= value && usize::try_from(value).is_ok_and(|n| n <= requests))?;
            *slot = value;
            current.set(name, value.into());
        }
        evidence(numbers[1] + numbers[2] <= numbers[0])?;
        kept.set("request_counts", current);
    }
    if let Some(usage) = get(data, "usage") {
        evidence(usage.as_object().is_some())?;
        let mut totals = object([]);
        for name in TOTALS {
            if let Some(value) = usage.get(name) {
                let value = count(Some(value))?;
                evidence(value <= MAX_TOKENS)?;
                totals.set(name, value.into());
            }
        }
        // While a job runs, its usage is only a lower bound. The two public details come from
        // the last answer.
        if let Some(public) = public_usage(Some(usage)).filter(|_| terminal) {
            for name in ["input_tokens_details", "output_tokens_details"] {
                totals.set(name, public.get(name).cloned().unwrap_or(Value::Null));
            }
        }
        kept.set("usage", totals);
    }
    // What was used once stays used, whatever later answers leave out.
    let mut floor = previous.get("usage_floor").cloned().unwrap_or_else(|| object([]));
    let usage = previous.get("usage").and_then(Value::as_object).unwrap_or_default();
    for (name, value) in usage {
        let (value, before) =
            (count(Some(value))?, floor.get(name).map_or(Ok(0), |v| count(Some(v)))?);
        floor.set(name, value.max(before).into());
    }
    if floor.as_object().is_some_and(|floor| !floor.is_empty()) {
        kept.set("usage_floor", floor);
    }
    if terminal {
        completed(&kept, requests)?;
    }
    Ok((kept, terminal))
}

/// The settled totals are at least what the provider reported while the job ran.
pub(crate) fn above_floor(snapshot: &Value, prompt: u64, completion: u64) -> Result<()> {
    let Some(floor) = get(snapshot, "usage_floor") else { return Ok(()) };
    let totals = [prompt, completion, prompt, completion, prompt + completion];
    for (name, total) in TOTALS.into_iter().zip(totals) {
        evidence(floor.get(name).map_or(Ok(0), |value| count(Some(value)))? <= total)?;
    }
    Ok(())
}

/// Complete usage in OpenAI's form, or nothing. A part of it would only mislead.
fn public_usage(usage: Option<&Value>) -> Option<Value> {
    let usage = usage?;
    usage.as_object()?;
    let whole = |value: Option<&Value>| count(value).ok();
    let mut public = object([]);
    let mut sum = 0u64;
    for (name, alias, detail) in [
        ("input_tokens", "prompt_tokens", "cached_tokens"),
        ("output_tokens", "completion_tokens", "reasoning_tokens"),
    ] {
        let total = whole(usage.get(name).or_else(|| usage.get(alias)))?;
        let mut part = None;
        for field in [name, alias] {
            if usage.get(field).is_some_and(|value| whole(Some(value)) != Some(total)) {
                return None;
            }
            if let Some(details) = usage.get(&format!("{field}_details")) {
                let value = whole(details.get(detail)).filter(|value| *value <= total)?;
                if part.is_some_and(|part| part != value) {
                    return None;
                }
                part = Some(value);
            }
        }
        public.set(name, total.into());
        public.set(&format!("{name}_details"), object([(detail, part?.into())]));
        sum = sum.checked_add(total)?;
    }
    if whole(usage.get("total_tokens")) != Some(sum) {
        return None;
    }
    public.set("total_tokens", sum.into());
    Some(public)
}

/// The batch object of OpenAI's API, with the client's own IDs.
pub(crate) fn public(job: &Job) -> Result<Value> {
    let observed = job.snapshot.as_ref().ok_or(Error::Unavailable)?;
    let done = job.phase == Phase::Done;
    let mut result = object([]);
    for name in TIMES {
        // Before the settlement nobody may see that the job ended.
        let end = name.strip_suffix("_at").is_some_and(|status| TERMINAL.contains(&status));
        if let Some(stamp) = observed.get(name).filter(|_| done || !end) {
            result.set(name, stamp.clone());
        }
    }
    let text = |value: &Option<String>| value.as_deref().map_or(Value::Null, Value::from);
    let known = |value: Option<&Value>| value.cloned().unwrap_or(Value::Null);
    let status = if job.phase == Phase::Reporting {
        "finalizing".into()
    } else {
        known(observed.get("status"))
    };
    for (name, value) in [
        ("id", job.handle.as_str().into()),
        ("object", "batch".into()),
        ("endpoint", known(job.binding().get("endpoint"))),
        ("input_file_id", job.input_handle.as_str().into()),
        ("output_file_id", text(&job.output)),
        ("error_file_id", text(&job.errors)),
        ("completion_window", "24h".into()),
        ("request_counts", known(observed.get("request_counts"))),
        ("metadata", known(job.metadata.as_ref())),
        ("status", status),
    ] {
        result.set(name, value);
    }
    if let Some(usage) = public_usage(observed.get("usage")).filter(|_| done) {
        result.set("usage", usage);
    }
    Ok(result)
}

/// The answer is one batch object without an error.
pub(crate) fn is_batch(data: &Value) -> bool {
    data.get("object").and_then(Value::as_str) == Some("batch")
        && data.get("id").and_then(Value::as_str).is_some_and(|id| is_remote(id, "batch_"))
        && data.get("error").is_none()
}
