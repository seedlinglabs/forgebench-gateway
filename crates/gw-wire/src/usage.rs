//! Token counters as providers report them, and what they are worth as evidence.
//!
//! Counters in a stream are cumulative. Never add successive snapshots.

use crate::scan::{some, truthy};
use gw_types::{TokenUsage, Value};

/// Normalised counters, for metering. Only an observer decides whether they are proof.
///
/// `prompt` includes cache reads and writes on every wire format.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[allow(missing_docs)]
pub struct Counts {
    pub prompt: u64,
    pub completion: u64,
    /// `Some(0)` means the provider reported zero, `None` that it reported nothing.
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    /// The part of `cache_write` that is kept for an hour, or at OpenAI for 12 hours.
    pub cache_write_1h: Option<u64>,
    /// `None` also for zero.
    pub reasoning: Option<u64>,
}

impl From<Counts> for TokenUsage {
    fn from(c: Counts) -> Self {
        Self {
            prompt: c.prompt,
            completion: c.completion,
            cache_read: c.cache_read,
            cache_write: c.cache_write,
            cache_write_long: c.cache_write_1h,
            reasoning: c.reasoning,
            searches: None,
        }
    }
}

/// How long the cache writes of a verified Messages reply are kept.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum CacheSplit {
    /// The provider sent no split. That is different from a malformed one.
    Absent,
    Split {
        five_minutes: u64,
        one_hour: u64,
    },
}

/// Counters inside a verified Responses snapshot. `None` means the provider left it out.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[allow(missing_docs)]
pub struct ResponsesDetails {
    pub cached: Option<u64>,
    pub reasoning: Option<u64>,
}

const READ: &str = "cache_read_input_tokens";
const WRITE: &str = "cache_creation_input_tokens";
const FIVE: &str = "ephemeral_5m_input_tokens";
const HOUR: &str = "ephemeral_1h_input_tokens";

/// A count Python would accept: an integer that is not negative, and here also not above
/// `u64::MAX`.
fn count(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

/// A count that may be absent, which means zero.
fn count_or_zero(value: Option<&Value>) -> Option<u64> {
    if value.is_none() { Some(0) } else { count(value) }
}

/// `harness_wire._int`: floats are cut, everything unusable is zero. Never use it as proof.
fn loose(value: Option<&Value>) -> u64 {
    match value.and_then(Value::as_number) {
        // The cast saturates and turns negative values into zero.
        Some(n) if !n.is_int() => n.as_f64() as u64,
        Some(n) => n.as_u64().unwrap_or(0),
        None => 0,
    }
}

fn object(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| v.as_object().is_some())
}

/// Usage of a Messages body, or of the merged snapshots of a stream. `usage` is the object
/// itself. `None` if nothing was counted.
pub fn anthropic_usage(usage: &Value) -> Option<Counts> {
    let usage = object(Some(usage))?;
    let (cache_read, cache_write) = (count(usage.get(READ)), count(usage.get(WRITE)));
    let prompt = loose(usage.get("input_tokens"))
        .checked_add(cache_read.unwrap_or(0))?
        .checked_add(cache_write.unwrap_or(0))?;
    let completion = loose(usage.get("output_tokens"));
    prompt.checked_add(completion).filter(|&total| total > 0)?;
    let reasoning = object(usage.get("output_tokens_details")).map_or(0, |details| {
        let thinking = details.get("thinking_tokens");
        loose(if truthy(thinking) { thinking } else { details.get("reasoning_tokens") })
    });
    let hour = object(usage.get("cache_creation")).and_then(|c| c.get(HOUR));
    Some(Counts {
        prompt,
        completion,
        cache_read,
        cache_write,
        cache_write_1h: hour.map(|n| count(Some(n)).unwrap_or(0)),
        reasoning: Some(reasoning).filter(|&n| n > 0),
    })
}

/// `anthropic_usage`, except that verified zeros stay zeros instead of meaning "no usage".
pub(crate) fn message_usage(usage: Option<&Value>, verified: bool) -> Option<Counts> {
    let usage = usage?;
    let zero =
        || ["input_tokens", "output_tokens", READ, WRITE].iter().all(|k| !truthy(usage.get(k)));
    anthropic_usage(usage).or_else(|| (verified && zero()).then(Counts::default))
}

pub(crate) fn valid_message_input(usage: &Value) -> bool {
    count(usage.get("input_tokens")).is_some()
        && count_or_zero(usage.get(READ)).is_some()
        && count_or_zero(usage.get(WRITE)).is_some()
}

/// True if a buffered Messages body reports valid input and output counters.
pub(crate) fn valid_message(usage: &Value) -> bool {
    valid_message_input(usage) && count(usage.get("output_tokens")).is_some()
}

/// `None` if the split is malformed or does not add up.
pub(crate) fn cache_split(usage: &Value) -> Option<CacheSplit> {
    let Some(mix) = usage.get("cache_creation") else { return Some(CacheSplit::Absent) };
    if mix.as_object()?.iter().any(|(key, _)| key != FIVE && key != HOUR) {
        return None;
    }
    let (five_minutes, one_hour) = (count_or_zero(mix.get(FIVE))?, count_or_zero(mix.get(HOUR))?);
    let total = count_or_zero(usage.get(WRITE))?;
    (five_minutes.checked_add(one_hour) == Some(total))
        .then_some(CacheSplit::Split { five_minutes, one_hour })
}

/// Usage of a Responses body or terminal event. `None` for any other event, or if nothing
/// was counted.
pub fn responses_usage(event: &Value) -> Option<Counts> {
    if let Some(kind) = event.get("type")
        && !matches!(
            kind.as_str(),
            Some("response.completed" | "response.incomplete" | "response.failed")
        )
    {
        return None;
    }
    let inner = event.get("response").and_then(|r| object(r.get("usage")));
    let usage = inner.or_else(|| object(event.get("usage")))?;
    let prompt = loose(usage.get("input_tokens"));
    let completion = loose(usage.get("output_tokens"));
    prompt.checked_add(completion).filter(|&total| total > 0)?;
    let detail = |side, key| object(usage.get(side)).and_then(|d| d.get(key));
    let cached = count(detail("input_tokens_details", "cached_tokens"));
    let (cache_write, cache_write_1h) = openai_writes(usage.get("input_tokens_details"));
    let reasoning = loose(detail("output_tokens_details", "reasoning_tokens"));
    Some(Counts {
        prompt,
        completion,
        cache_read: cached.map(|n| n.min(prompt)),
        cache_write,
        cache_write_1h,
        reasoning: Some(reasoning).filter(|&n| n > 0),
    })
}

/// Tokens that OpenAI wrote to its cache, and the part that it keeps for 12 hours.
fn openai_writes(details: Option<&Value>) -> (Option<u64>, Option<u64>) {
    let details = object(details);
    let written = count(details.and_then(|d| d.get("cache_write_tokens")));
    let split = object(details.and_then(|d| d.get("cache_write_tokens_details")));
    (written, count(split.and_then(|s| s.get("ttl_12h_tokens"))))
}

/// Whether the cache counts fit into the input and each other.
pub(crate) fn writes_add_up(details: Option<&Value>, prompt: Option<u64>) -> bool {
    let Some(details) = object(details) else { return true };
    let part = |name: &str| count_or_zero(details.get(name));
    let (Some(read), Some(written)) = (part("cached_tokens"), part("cache_write_tokens")) else {
        return false;
    };
    let split = details.get("cache_write_tokens_details").is_none_or(|split| {
        let half = |name: &str| count_or_zero(split.get(name));
        let both = half("ttl_30m_tokens").zip(half("ttl_12h_tokens"));
        split.as_object().is_some() && both.and_then(|(a, b)| a.checked_add(b)) == Some(written)
    });
    split && read.checked_add(written) <= prompt.or(Some(0))
}

/// Whether a Responses snapshot is consistent enough to charge. `kind` is the event type.
/// Checks the raw values, before absent counters become zeros.
pub fn verified_response_usage(response: &Value, kind: &str) -> bool {
    if response.as_object().is_none() {
        return false;
    }
    let status = response.get("status").map_or(Some("completed"), Value::as_str);
    let (error, details) = (some(response.get("error")), some(response.get("incomplete_details")));
    let consistent = match kind {
        "response.failed" => {
            status == Some("failed") && object(error).is_some() && details.is_none()
        }
        "response.incomplete" => status == Some("incomplete") && error.is_none(),
        "response.completed" => status == Some("completed") && error.is_none() && details.is_none(),
        _ => false,
    };
    let sum = || {
        let usage = object(response.get("usage"))?;
        let sum = count(usage.get("input_tokens"))?.checked_add(count(usage.get("output_tokens"))?);
        let total = usage.get("total_tokens").map_or(sum, Value::as_u64);
        sum.filter(|&n| n > 0 && total == sum)
    };
    consistent && sum().is_some()
}

/// Cached and reasoning tokens of a verified snapshot. `None` if one of them is impossible.
pub(crate) fn responses_details(usage: &Value) -> Option<ResponsesDetails> {
    let read = |side: &str, details: &str, key: &str| -> Option<Option<u64>> {
        let Some(details) = usage.get(details) else { return Some(None) };
        let Some(value) = object(Some(details))?.get(key) else { return Some(None) };
        count(Some(value)).filter(|&n| Some(n) <= count(usage.get(side))).map(Some)
    };
    if !writes_add_up(usage.get("input_tokens_details"), count(usage.get("input_tokens"))) {
        return None;
    }
    Some(ResponsesDetails {
        cached: read("input_tokens", "input_tokens_details", "cached_tokens")?,
        reasoning: read("output_tokens", "output_tokens_details", "reasoning_tokens")?,
    })
}

/// The rule for a final Chat report: a usage-only event whose counters add up.
pub(crate) fn final_chat_usage(event: &Value, usage: &Value) -> bool {
    let sum = || {
        let prompt = count(usage.get("prompt_tokens"))?;
        prompt.checked_add(count(usage.get("completion_tokens"))?)
    };
    event.get("choices").and_then(Value::as_array).is_some_and(<[Value]>::is_empty)
        && sum().is_some_and(|n| n > 0 && count(usage.get("total_tokens")) == Some(n))
}

/// Chat usage in the only form that may be charged, from `text_pricing.py`: two valid
/// counters and, if present, their exact sum.
pub(crate) fn chat_counts(usage: &Value) -> Option<Counts> {
    let prompt = count(usage.get("prompt_tokens"))?;
    let completion = count(usage.get("completion_tokens"))?;
    let sum = prompt.checked_add(completion)?;
    if usage.get("total_tokens").is_some_and(|t| t.as_u64() != Some(sum)) {
        return None;
    }
    let detail = |side, key, most| {
        count(object(usage.get(side)).and_then(|d| d.get(key))).filter(|&n| n <= most)
    };
    let inputs = usage.get("prompt_tokens_details");
    let fits = writes_add_up(inputs, Some(prompt));
    let (written, long) = openai_writes(inputs.filter(|_| fits));
    Some(Counts {
        prompt,
        completion,
        // Anthropic's names, beside or instead of OpenAI's. Of two write counts the higher one is
        // believed, and numbers that contradict each other earn no lower price.
        cache_read: detail("prompt_tokens_details", "cached_tokens", prompt)
            .or_else(|| count(usage.get(READ)))
            .filter(|_| fits),
        cache_write: written.max(count(usage.get(WRITE))).filter(|_| fits),
        cache_write_1h: long,
        reasoning: detail("completion_tokens_details", "reasoning_tokens", completion),
    })
}

/// Check raw Gemini counters of a text reply before they are normalised.
pub fn valid_gemini_text_usage(meta: &Value) -> bool {
    let check = || {
        let required = |key| count(meta.get(key));
        let optional = |key| count_or_zero(meta.get(key));
        let (prompt, total) = (required("promptTokenCount")?, required("totalTokenCount")?);
        let output = optional("candidatesTokenCount")?;
        let thoughts = optional("thoughtsTokenCount")?;
        let cached = optional("cachedContentTokenCount")?;
        let tools = optional("toolUsePromptTokenCount")?;
        let visible = prompt.checked_add(output)?;
        // Some replies already include reasoning in the candidate count.
        let adds_up = visible.checked_add(thoughts) == Some(total)
            || (thoughts <= output && visible == total);
        (prompt > 0 && tools == 0 && cached <= prompt && adds_up).then_some(())
    };
    check().is_some()
}

/// True if Search or Maps grounding was used. Its tool tokens are billed separately.
fn grounded(body: &Value) -> bool {
    let search = |meta: &Value| {
        truthy(meta.get("webSearchQueries"))
            || list(meta.get("groundingChunks")).iter().any(|c| some(c.get("maps")).is_some())
    };
    list(body.get("candidates")).iter().filter_map(|c| c.get("groundingMetadata")).any(search)
}

fn list(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).unwrap_or_default()
}

fn audio(parts: &Value) -> u64 {
    list(Some(parts))
        .iter()
        .filter(|p| p.get("modality").and_then(Value::as_str) == Some("AUDIO"))
        .fold(0, |sum, p| sum.saturating_add(count(p.get("tokenCount")).unwrap_or(0)))
}

/// Usage of a Gemini reply in the Chat format. For a stream, pass the assembled reply with
/// the grounding of earlier events. `None` if nothing was counted.
pub fn gemini_usage(body: &Value) -> Option<Value> {
    let meta = object(body.get("usageMetadata"))?;
    let tokens = |key| count(meta.get(key)).unwrap_or(0);
    let mut prompt = tokens("promptTokenCount");
    let tools = tokens("toolUsePromptTokenCount");
    let mut output = tokens("candidatesTokenCount");
    let thoughts = tokens("thoughtsTokenCount");
    let total = tokens("totalTokenCount");
    // Compare with the raw total before separately billed tool tokens are left out.
    let sum = prompt.checked_add(tools).and_then(|n| n.checked_add(output));
    if total == 0 || Some(total) != sum {
        output = output.checked_add(thoughts)?;
    }
    if !grounded(body) {
        prompt = prompt.checked_add(tools)?;
    }
    let total = if total > 0 { total } else { prompt.checked_add(output)? };
    if prompt == 0 && output == 0 {
        return None;
    }
    let (mut inputs, mut outputs) = (Value::Object(vec![]), Value::Object(vec![]));
    if let Some(n) = meta.get("cachedContentTokenCount") {
        inputs.set("cached_tokens", count(Some(n)).unwrap_or(0).into());
    }
    if let Some(parts) = meta.get("cacheTokensDetails") {
        inputs.set("cached_audio_tokens", audio(parts).into());
    }
    if let Some(parts) = meta.get("promptTokensDetails") {
        inputs.set("audio_tokens", audio(parts).into());
    }
    if let Some(parts) = meta.get("candidatesTokensDetails") {
        outputs.set("audio_tokens", audio(parts).into());
    }
    if tools > 0 {
        inputs.set("tool_use_tokens", tools.into());
    }
    if thoughts > 0 {
        outputs.set("reasoning_tokens", thoughts.into());
    }
    let mut usage = Value::Object(vec![
        ("prompt_tokens".into(), prompt.into()),
        ("completion_tokens".into(), output.into()),
        ("total_tokens".into(), total.into()),
    ]);
    for (key, details) in
        [("prompt_tokens_details", inputs), ("completion_tokens_details", outputs)]
    {
        if truthy(Some(&details)) {
            usage.set(key, details);
        }
    }
    Some(usage)
}
