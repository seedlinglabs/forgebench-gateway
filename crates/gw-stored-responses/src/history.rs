//! One finished text turn, kept encrypted so that a follow-up can repeat it. Ports
//! `stored_history.py`. Nothing here looks up a record or sends a request.

use crate::contract::{self, TEXT_MODELS};
use crate::json::{
    absent_or, absent_or_false, encode, exactly, int, is_empty_list, is_handle, none, only, single,
    text,
};
use gw_types::{JsonText, Value};

const MAX_TEXT: usize = 16 * 1024;
const MAX_HISTORY: usize = 32 * 1024;
const MAX_OUTPUT: i128 = 4096;
const VERSION: &str = "text-v1";

/// Not blank, not too long, and nothing in it has to be hidden.
fn checked<'a>(value: Option<&'a Value>, secrets: &[&str]) -> Option<&'a str> {
    let words = value?.as_str()?;
    // Python's `strip` also removes the four separators.
    let blank = words.chars().all(|c| c.is_whitespace() || matches!(c, '\x1c'..='\x1f'));
    (!blank && words.len() <= MAX_TEXT && contract::is_safe(words, secrets)).then_some(words)
}

/// The instructions and the one question of a request that a follow-up can repeat.
fn turn<'a>(body: &'a Value, secrets: &[&str]) -> Option<(Option<&'a str>, &'a str)> {
    const FIELDS: [&str; 9] = [
        "model",
        "input",
        "instructions",
        "store",
        "max_output_tokens",
        "stream",
        "background",
        "service_tier",
        "truncation",
    ];
    let plain = only(body, &FIELDS)
        && body.get("store").and_then(Value::as_bool) == Some(true)
        && absent_or_false(body, "stream")
        && absent_or_false(body, "background")
        && absent_or(body, "service_tier", "default")
        && absent_or(body, "truncation", "disabled")
        && int(body.get("max_output_tokens")).is_some_and(|n| (16..=MAX_OUTPUT).contains(&n));
    if !plain {
        return None;
    }
    let instructions = match body.get("instructions") {
        Some(_) => Some(checked(body.get("instructions"), secrets)?),
        None => None,
    };
    let mut value = body.get("input");
    if value?.as_array().is_some() {
        let item = single(value)?;
        if !only(item, &["role", "type", "content"])
            || !absent_or(item, "type", "message")
            || text(item, "role") != Some("user")
        {
            return None;
        }
        value = item.get("content");
        if value?.as_array().is_some() {
            let part = single(value)?;
            if !exactly(part, &["type", "text"]) || text(part, "type") != Some("input_text") {
                return None;
            }
            value = part.get("text");
        }
    }
    Some((instructions, checked(value, secrets)?))
}

fn pack(model: &str, instructions: Option<&str>, question: &str, answer: &str) -> Option<String> {
    let encoded = encode(&Value::Array(vec![
        VERSION.into(),
        model.into(),
        instructions.map_or(Value::Null, Value::from),
        question.into(),
        answer.into(),
    ]))?;
    (encoded.len() <= MAX_HISTORY).then_some(encoded)
}

/// The turn of a request and its accepted reply, or `None` if it can't be repeated exactly.
/// `sent` is the encoded request, `answer` the text the client gets.
pub(crate) fn capture(
    wire: &Value,
    sent: &str,
    data: &Value,
    public: &Value,
    key: &str,
) -> Option<String> {
    let model = text(wire, "model").filter(|model| TEXT_MODELS.contains(model))?;
    let usage = data.get("usage")?.get("output_tokens_details")?;
    let same_instructions = match (data.get("instructions"), wire.get("instructions")) {
        (None | Some(Value::Null), None) => true,
        (data, wire) => data == wire,
    };
    if sent.len() > 2 * MAX_HISTORY
        || text(data, "model") != Some(model)
        || text(data, "status") != Some("completed")
        || !none(data.get("error"))
        || !none(data.get("incomplete_details"))
        || !same_instructions
        || !none(data.get("reasoning"))
        || int(usage.get("reasoning_tokens")) != Some(0)
        || !data.get("tools").is_none_or(is_empty_list)
    {
        return None;
    }
    let secrets = [key, text(data, "id")?];
    let (instructions, question) = turn(wire, &secrets)?;
    let item = single(data.get("output"))?;
    if text(item, "type") != Some("message")
        || text(item, "status") != Some("completed")
        || !none(item.get("phase"))
        || text(item, "role") != Some("assistant")
    {
        return None;
    }
    let part = single(item.get("content"))?;
    let answer = checked(part.get("text"), &secrets)?;
    if text(part, "type") != Some("output_text") || answer_of(public) != Some(answer) {
        return None;
    }
    pack(model, instructions, question, answer)
}

fn answer_of(public: &Value) -> Option<&str> {
    let first = public.get("output")?.as_array()?.first()?;
    text(first.get("content")?.as_array()?.first()?, "text")
}

/// A stored turn and the question that follows it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Replay {
    model: String,
    instructions: Option<String>,
    question: String,
    answer: String,
    next_instructions: Option<String>,
    followup: String,
    maximum: u64,
}

fn message(role: &str, content: &str) -> Value {
    Value::Object(vec![("role".into(), role.into()), ("content".into(), content.into())])
}

impl Replay {
    fn turns(&self) -> Vec<Value> {
        vec![
            message("user", &self.question),
            message("assistant", &self.answer),
            message("user", &self.followup),
        ]
    }

    /// The whole follow-up as a request of its own. Earlier instructions are reviewed, but the
    /// next turn doesn't inherit them.
    pub fn body(&self) -> Value {
        let mut members: Vec<(String, Value)> = vec![
            ("model".into(), format!("openai-{}", self.model).into()),
            ("store".into(), true.into()),
            ("max_output_tokens".into(), self.maximum.into()),
        ];
        if let Some(next) = &self.next_instructions {
            members.push(("instructions".into(), next.as_str().into()));
        }
        members.push(("input".into(), self.turns().into()));
        Value::Object(members)
    }

    /// Everything a review has to see. With a reply, its text too. `None` if that has another
    /// shape than one plain text.
    pub fn messages(&self, reply: Option<&Value>) -> Option<Vec<Value>> {
        let system = [&self.instructions, &self.next_instructions];
        let mut all: Vec<Value> =
            system.into_iter().flatten().map(|text| message("system", text)).collect();
        all.extend(self.turns());
        if let Some(reply) = reply {
            let item = single(reply.get("output"))?;
            let part = single(item.get("content"))?;
            if text(item, "type") != Some("message") {
                return None;
            }
            all.push(message("assistant", checked(part.get("text"), &[])?));
        }
        Some(all)
    }

    pub fn prompt_ceiling(&self) -> Option<u64> {
        contract::prompt_ceiling(&self.messages(None)?, &self.body())
    }
}

/// The handle that a request continues, if it has the right form.
pub(crate) fn parent_handle(body: &Value) -> Option<&str> {
    text(body, "previous_response_id").filter(|handle| is_handle(handle))
}

/// Join a follow-up with the turn from the encrypted record. Never guesses a missing part.
pub(crate) fn expand(body: &Value, model: &str, history: Option<&str>) -> Option<Replay> {
    let history = history.filter(|text| text.len() <= MAX_HISTORY)?;
    if !TEXT_MODELS.contains(&model) {
        return None;
    }
    let mut child = body.clone();
    child.remove("previous_response_id")?;
    let (next_instructions, followup) = turn(&child, &[])?;
    let stored = JsonText::client(history.to_owned().into()).ok()?.value();
    let [version, original, instructions, question, answer] = stored.as_array()? else {
        return None;
    };
    let instructions = match instructions {
        Value::Null => None,
        value => Some(checked(Some(value), &[])?),
    };
    let (question, answer) = (checked(Some(question), &[])?, checked(Some(answer), &[])?);
    if version.as_str() != Some(VERSION)
        || original.as_str() != Some(model)
        || pack(model, instructions, question, answer)? != history
    {
        return None;
    }
    Some(Replay {
        model: model.into(),
        instructions: instructions.map(Into::into),
        question: question.into(),
        answer: answer.into(),
        next_instructions: next_instructions.map(Into::into),
        followup: followup.into(),
        maximum: u64::try_from(int(child.get("max_output_tokens"))?).ok()?,
    })
}
