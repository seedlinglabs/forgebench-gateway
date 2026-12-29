//! Complete replies: the client's model name, `reasoning_content`, and the proof for settlement.

use crate::pyjson::{Cursor, NONFINITE, REPEATED, Read, SURROGATE, utf8_message};
use crate::pytext::str_of;
use bytes::Bytes;
use gw_types::{
    BufferedReply, Family, GatewayError, JsonText, Operation, PyStyle, Value, mask, py_dumps,
};
use gw_wire::contract::violation_error;
use gw_wire::observe;
use std::borrow::Cow;
use std::ops::Range;

type Check<'a> = Cursor<'a, true>;

/// A price some hosts report. The gateway charges by its own rates.
const FOREIGN_COST: &str = "_studio_response_cost_usd";

/// Cuts and insertions in one text.
#[derive(Default)]
pub(crate) struct Edits<'e>(Vec<(Range<usize>, Cow<'e, [u8]>)>);

impl<'e> Edits<'e> {
    pub fn replace(&mut self, span: Range<usize>, with: impl Into<Cow<'e, [u8]>>) {
        self.0.push((span, with.into()));
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn write(&mut self, text: &[u8], out: &mut Vec<u8>) {
        self.0.sort_by_key(|(span, _)| span.start);
        let mut from = 0;
        for (span, with) in &self.0 {
            out.extend_from_slice(text.get(from..span.start).unwrap_or_default());
            out.extend_from_slice(with);
            from = span.end;
        }
        out.extend_from_slice(text.get(from..).unwrap_or_default());
    }
}

/// Where the members of an object are, so that one can be cut out with its comma.
#[derive(Default, Clone, Copy)]
pub(crate) struct Previous {
    end: Option<usize>,
}

impl Previous {
    /// The cut for a member that starts at `key` and ends at the cursor. The object's first
    /// member takes the comma after it.
    pub fn cut<const CHECK: bool>(self, key: usize, c: &Cursor<'_, CHECK>) -> Range<usize> {
        let end = c.at;
        if let Some(before) = self.end {
            return before..end;
        }
        let mut next = Cursor::<CHECK>::from(c.text(), end);
        next.space();
        if next.peek() == b',' {
            next.at += 1;
            next.space();
            return key..next.at;
        }
        key..end
    }

    pub fn passed(&mut self, end: usize) {
        self.end = Some(end);
    }
}

/// What a message or delta says beside its content.
#[derive(Default, Clone)]
pub(crate) struct Said {
    /// It has a `reasoning` member.
    pub reasoning: bool,
    /// The copy of `reasoning` to insert, and where.
    pub copy: Option<(usize, Range<usize>)>,
    /// It calls a tool.
    pub calls: bool,
}

/// Read a message or a delta. The cursor stands at its value.
pub(crate) fn said(c: &mut Check<'_>) -> Read<Said> {
    let mut said = Said::default();
    if c.peek() != b'{' {
        c.skip()?;
        return Ok(said);
    }
    let (mut text, mut known) = (None, false);
    let (mut calls, mut call) = (false, false);
    c.object(|c, key| {
        match &*key.name {
            b"reasoning" => {
                let string = c.peek() == b'"';
                said.reasoning = true;
                text = Some(c.span()?).filter(|_| string);
            }
            b"reasoning_content" => {
                known = true;
                c.skip()?;
            }
            b"tool_calls" => calls = c.truthy()?,
            b"function_call" => call = c.truthy()?,
            _ => c.skip()?,
        }
        Ok(())
    })?;
    said.calls = calls || call;
    // Before the closing brace.
    said.copy = text.filter(|_| !known).map(|span| (c.at - 1, span));
    Ok(said)
}

/// `,"reasoning_content":` and the text.
pub(crate) fn copied(text: &str, span: &Range<usize>) -> Vec<u8> {
    let text = text.as_bytes().get(span.clone()).unwrap_or_default();
    [&b",\"reasoning_content\":"[..], text].concat()
}

/// A JSON string, non-ASCII kept.
pub(crate) fn quoted(text: &str) -> Vec<u8> {
    py_dumps(&text.into(), PyStyle::CompactUnicode).unwrap_or_default().into_bytes()
}

/// The status and text of an `error` that came with a 2xx status. Python's `_provider_error`.
pub(crate) fn provider_error(text: &str, span: Range<usize>) -> (u16, String) {
    let raw = text.get(span).unwrap_or_default();
    // Text that only Python reads, such as NaN, stays as it is.
    let Ok(error) = JsonText::provider(Bytes::copy_from_slice(raw.as_bytes())) else {
        return (502, raw.to_owned());
    };
    let error = error.value();
    let status = error.get("code").and_then(Value::as_u64).and_then(|c| u16::try_from(c).ok());
    let message = error.get("message").filter(|m| crate::tree::truthy(Some(m)));
    (status.filter(|c| (400..=599).contains(c)).unwrap_or(502), str_of(message.unwrap_or(&error)))
}

#[derive(Default)]
struct Facts {
    model: Option<Range<usize>>,
    error: Option<Range<usize>>,
    usage: Option<Range<usize>>,
    cost: Option<Range<usize>>,
    /// `choices` is there and not empty.
    choices: bool,
    said: Vec<Said>,
    empty: bool,
    end: usize,
}

fn read(c: &mut Check<'_>) -> Read<Option<Facts>> {
    c.space();
    if c.peek() != b'{' {
        c.skip()?;
        c.end()?;
        return Ok(None);
    }
    let mut facts = Facts { empty: true, ..Facts::default() };
    let mut previous = Previous::default();
    c.object(|c, key| {
        facts.empty = false;
        let seen = c.seen;
        match &*key.name {
            b"model" => {
                facts.model = Some(c.span()?);
                // It is replaced, whatever is in it.
                c.seen = seen;
            }
            b"error" => facts.error = Some(c.span()?),
            b"usage" => facts.usage = Some(c.span()?),
            b"choices" => {
                // The last one counts, if a reply has several.
                facts.said.clear();
                facts.choices = choices(c, &mut facts.said)?;
            }
            name => {
                c.skip()?;
                if name == FOREIGN_COST.as_bytes() {
                    facts.cost = Some(previous.cut(key.at, c));
                    c.seen = seen;
                }
            }
        }
        previous.passed(c.at);
        Ok(())
    })?;
    facts.end = c.at - 1;
    c.end()?;
    Ok(Some(facts))
}

fn choices(c: &mut Check<'_>, all: &mut Vec<Said>) -> Read<bool> {
    if c.peek() != b'[' {
        return c.truthy();
    }
    let mut any = false;
    c.array(|c| {
        any = true;
        if c.peek() != b'{' {
            return c.skip();
        }
        let mut last = None;
        c.object(|c, key| {
            if &*key.name == b"message" {
                last = Some(said(c)?);
                return Ok(());
            }
            c.skip()
        })?;
        all.extend(last);
        Ok(())
    })?;
    Ok(any)
}

/// The body with an escape for each surrogate that was encoded in three bytes. `None` if other
/// bytes are wrong too. The escape is always the same one, so that two never make a pair.
fn surrogates_escaped(mut body: &[u8]) -> Option<Bytes> {
    let mut out = Vec::with_capacity(body.len() + 64);
    while let Err(error) = std::str::from_utf8(body) {
        let (good, rest) = body.split_at_checked(error.valid_up_to())?;
        let [0xed, 0xa0..=0xbf, 0x80..=0xbf, rest @ ..] = rest else { return None };
        out.extend_from_slice(good);
        out.extend_from_slice(br"\udfff");
        body = rest;
    }
    out.extend_from_slice(body);
    Some(out.into())
}

/// Turn a complete 2xx reply into the client's.
pub(crate) fn buffered(
    body: &Bytes,
    family: Family,
    alias: &str,
    key: &str,
    tools: bool,
) -> Result<BufferedReply, GatewayError> {
    let not_json = |why: String| {
        GatewayError::reply_rejected(format!("non-JSON response from the provider: {why}"))
    };
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    let Ok(text) = simdutf8::basic::from_utf8(body) else {
        // Python decodes half a surrogate pair and only fails to send it on, so its usage counts.
        return Err(
            match surrogates_escaped(body).map(|b| buffered(&b, family, alias, key, tools)) {
                Some(Err(error)) => error,
                _ => not_json(utf8_message(body)),
            },
        );
    };
    let mut c = Check::new(text);
    let facts = read(&mut c).map_err(|fault| not_json(fault.message(text)))?.ok_or_else(|| {
        GatewayError::reply_rejected("the provider's response is not a JSON object")
    })?;
    if let Some(error) = facts.error.clone().filter(|_| !facts.choices) {
        let (status, message) = provider_error(text, error);
        return Err(GatewayError::provider(status, mask(&message, [key])));
    }

    let usage = facts.usage.clone();
    let usage = usage.and_then(|span| observe::usage_value(text.as_bytes().get(span)?));
    let report = Value::Object(usage.map(|u| ("usage".to_owned(), u)).into_iter().collect());
    let outcome = observe::buffered(Operation::Chat, family, &report).outcome(Some(200));
    // The provider did its work, so the usage counts even if the client can't have the reply.
    if !tools && facts.said.iter().any(|said| said.calls) {
        return Err(GatewayError { proof: outcome.proof, ..violation_error() });
    }
    let unusable = || GatewayError {
        proof: outcome.proof,
        ..GatewayError::reply_rejected("Upstream response could not be encoded as JSON")
    };
    if c.seen & (NONFINITE | SURROGATE) != 0 {
        return Err(unusable());
    }
    let out = if c.seen & REPEATED != 0 {
        rebuilt(body, alias, key).ok_or_else(unusable)?
    } else {
        spliced(text, &facts, alias, key)
    };
    Ok(BufferedReply { status: 200, mime: "application/json", body: out.into(), outcome })
}

/// An `error` that comes with choices goes on to the client, but without keys. `None` if it has
/// none. A value is masked by its texts, because an edit of its JSON could break an escape.
fn hidden(error: &Value, key: &str) -> Option<Value> {
    fn hide(value: &mut Value, key: &str) {
        match value {
            Value::String(text) => *text = mask(text, [key]),
            Value::Array(items) => items.iter_mut().for_each(|item| hide(item, key)),
            Value::Object(members) => {
                for (name, member) in members {
                    *name = mask(name, [key]);
                    hide(member, key);
                }
            }
            _ => {}
        }
    }
    let mut masked = error.clone();
    hide(&mut masked, key);
    (masked != *error).then_some(masked)
}

fn spliced(text: &str, facts: &Facts, alias: &str, key: &str) -> Vec<u8> {
    let mut edits = Edits::default();
    let alias = quoted(alias);
    match &facts.model {
        Some(span) => edits.replace(span.clone(), alias),
        None => {
            let only = facts.empty
                || facts.cost.as_ref().is_some_and(|cut| {
                    // The cost was the only member.
                    text.get(cut.end..facts.end).is_some_and(|rest| rest.trim().is_empty())
                        && text.get(..cut.start).is_some_and(|rest| rest.trim() == "{")
                });
            let comma = if only { "" } else { "," };
            let member = [comma.as_bytes(), b"\"model\":", &alias].concat();
            edits.replace(facts.end..facts.end, member);
        }
    }
    if let Some(cut) = &facts.cost {
        edits.replace(cut.clone(), Vec::new());
    }
    if let Some(span) = &facts.error
        && let Some(raw) = text.as_bytes().get(span.clone())
        && let Ok(error) = JsonText::provider(Bytes::copy_from_slice(raw))
        && let Some(hidden) = hidden(&error.value(), key)
    {
        edits.replace(
            span.clone(),
            py_dumps(&hidden, PyStyle::CompactUnicode).unwrap_or_default().into_bytes(),
        );
    }
    for (at, span) in facts.said.iter().filter_map(|said| said.copy.as_ref()) {
        edits.replace(*at..*at, copied(text, span));
    }
    let mut out = Vec::with_capacity(text.len() + 64);
    edits.write(text.as_bytes(), &mut out);
    out
}

/// Give a message or a delta its `reasoning_content`.
pub(crate) fn add_reasoning(holder: &mut Value) {
    if holder.get("reasoning_content").is_none()
        && let Some(text) = holder.get("reasoning").filter(|r| r.as_str().is_some()).cloned()
    {
        holder.set("reasoning_content", text);
    }
}

/// Call `edit` for the `name` member of each choice.
pub(crate) fn each_choice(reply: &mut Value, name: &str, mut edit: impl FnMut(&mut Value)) {
    let Value::Object(members) = reply else { return };
    let choices = members.iter_mut().find(|(key, _)| key == "choices");
    let Some((_, Value::Array(choices))) = choices else { return };
    for choice in choices {
        if let Value::Object(members) = choice
            && let Some((_, holder)) = members.iter_mut().find(|(key, _)| key == name)
        {
            edit(holder);
        }
    }
}

/// The same for a reply with repeated names. Python keeps the last of each, so the text can't
/// pass as it is: another reader could keep the first.
fn rebuilt(body: &[u8], alias: &str, key: &str) -> Option<Vec<u8>> {
    let mut reply = JsonText::provider(Bytes::copy_from_slice(body)).ok()?.value();
    reply.remove(FOREIGN_COST);
    reply.set("model", alias.into());
    each_choice(&mut reply, "message", add_reasoning);
    if let Some(error) = reply.get("error").and_then(|error| hidden(error, key)) {
        reply.set("error", error);
    }
    Some(py_dumps(&reply, PyStyle::CompactUnicode).ok()?.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gw_types::{Proof, TokenUsage};

    fn run(body: &str) -> Result<(String, Proof), GatewayError> {
        let reply = buffered(
            &Bytes::copy_from_slice(body.as_bytes()),
            Family("openai"),
            "alias",
            "secret-key",
            false,
        )?;
        Ok((String::from_utf8(reply.body.to_vec()).unwrap(), reply.outcome.proof))
    }

    #[test]
    fn only_three_things_change() {
        let (body, proof) = run(r#" {"_studio_response_cost_usd":1, "model": "gpt", "choices":[{"message":{"reasoning":"r\n"}},{"message":{"reasoning":"a","reasoning_content":null}}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}} "#).unwrap();
        assert_eq!(
            body,
            r#" {"model": "alias", "choices":[{"message":{"reasoning":"r\n","reasoning_content":"r\n"}},{"message":{"reasoning":"a","reasoning_content":null}}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}} "#
        );
        let usage = TokenUsage { prompt: 1, completion: 2, ..TokenUsage::default() };
        assert_eq!(proof, Proof::Final(usage));
        assert_eq!(run("{}").unwrap().0, r#"{"model":"alias"}"#);
        assert_eq!(run(r#"{"_studio_response_cost_usd":1 }"#).unwrap().0, r#"{ "model":"alias"}"#);
        assert_eq!(run(r#"{"a":1,"a":2}"#).unwrap().0, r#"{"a":2,"model":"alias"}"#);
    }

    #[test]
    fn errors_hide_the_key() {
        let error = run(r#"{"error":{"message":"bad secret-key","code":429}}"#).unwrap_err();
        assert_eq!((error.status, &*error.message), (Some(429), "bad ***"));
        assert_eq!(error.proof, Proof::Unknown);
        let error = run(r#"{"error":{"a":[true,null]},"choices":[]}"#).unwrap_err();
        assert_eq!((error.status, &*error.message), (Some(502), "{'a': [True, None]}"));
    }

    #[test]
    fn usage_of_an_unusable_reply_still_counts() {
        let text =
            r#"{"a":"\ud800","usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
        assert!(matches!(run(text).unwrap_err().proof, Proof::Final(_)));
        for odd in [r#""\ud800""#, "NaN", "-Infinity", r#"{"b":["\udfff"]}"#] {
            let usage = format!(r#"{{"prompt_tokens":1,"completion_tokens":2,"zz":{odd}}}"#);
            let error = run(&format!(r#"{{"usage":{usage}}}"#)).unwrap_err();
            assert!(matches!(error.proof, Proof::Final(_)), "{odd}");
        }
        // The same as three raw bytes, which are no UTF-8. Any other bad byte proves nothing.
        let raw = |id: &[u8]| {
            let usage = br#"","usage":{"prompt_tokens":1,"completion_tokens":2}}"#;
            let body = [br#"{"id":""#, id, usage].concat();
            let reply = buffered(&body.into(), Family("openai"), "a", "key", false);
            reply.unwrap_err()
        };
        assert!(matches!(raw(b"a\xed\xa0\x80\xed\xbf\xbf").proof, Proof::Final(_)));
        for bad in [&b"\xff"[..], b"\xed\xa0\x80\xff", b"\xed\xa0", b"\\\xed\xa0\x80"] {
            assert_eq!(raw(bad).proof, Proof::Unknown, "{bad:?}");
        }
        let none = r#"{"usage":{"prompt_tokens":1,"completion_tokens":NaN}}"#;
        assert_eq!(run(none).unwrap_err().proof, Proof::Unknown);
        let call = r#"{"choices":[{"message":{"tool_calls":[{}]}}]}"#;
        let error = run(call).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("upstream_contract_violation"));
        assert_eq!(error.proof, Proof::Unknown);
        let paid = r#"{"choices":[{"message":{"tool_calls":[{}]}}],"usage":{"prompt_tokens":5,"completion_tokens":3}}"#;
        let usage = TokenUsage { prompt: 5, completion: 3, ..TokenUsage::default() };
        assert_eq!(run(paid).unwrap_err().proof, Proof::Final(usage));
    }
}
