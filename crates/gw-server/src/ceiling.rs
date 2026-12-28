//! Lowers the output limit that a client asks for, where the operator set `limit_output_tokens`.
//!
//! A budget holds the longest reply that a request allows. With a lower limit in the request
//! itself the hold is smaller, and the provider still enforces it.

use bytes::Bytes;
use gw_types::{ApiRequest, JsonText, Operation, Value};
use std::ops::Range;

/// The least that Anthropic accepts as a thinking budget.
const LEAST_THINKING: u64 = 1024;

/// The request with an output limit of at most `most` for each reply. `None` if it already has
/// one, or can't have one. An invalid limit stays, for the translator to refuse.
pub(crate) fn lowered(req: &ApiRequest, most: u64) -> Option<ApiRequest> {
    let names: &[&str] = match req.op {
        Operation::Chat => &["max_tokens", "max_completion_tokens"],
        Operation::Messages => &["max_tokens"],
        Operation::Responses => &["max_output_tokens"],
        _ => return None,
    };
    let text = &req.text;
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let (mut limited, mut empty) = (false, None);
    for name in names {
        let Some(span) = text.member(name) else { continue };
        match text.value_at(span.clone())? {
            Value::Null => empty = Some(span),
            value => {
                limited = true;
                if number(&value).is_some_and(|asked| asked > most) {
                    edits.push((span, most.to_string()));
                }
            }
        }
    }
    if !limited {
        match empty {
            Some(span) => edits.push((span, most.to_string())),
            None => {
                // First in the object. The other members follow.
                let start = text.root().start + 1;
                let comma = if text.members().len() == 0 { "" } else { "," };
                let member = format!("\"{}\":{most}{comma}", names.first()?);
                edits.push((start..start, member));
            }
        }
    }
    if req.op == Operation::Messages
        && let Some(span) = text.member("thinking")
        && let Some(members) = text.members_at(span)
        && let Some((_, span)) = members.into_iter().find(|(name, _)| name == "budget_tokens")
        && let Some(budget) = text.value_at(span.clone()).as_ref().and_then(number)
        && budget >= most
    {
        // It must stay below the limit, or Anthropic refuses the request.
        edits.push((span, most.saturating_sub(1).max(LEAST_THINKING).to_string()));
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(span, _)| span.start);
    let raw = text.bytes();
    let mut out = Vec::with_capacity(raw.len() + 40);
    let mut at = 0;
    for (span, new) in edits {
        out.extend_from_slice(raw.get(at..span.start)?);
        out.extend_from_slice(new.as_bytes());
        at = span.end;
    }
    out.extend_from_slice(raw.get(at..)?);
    let text = JsonText::client(Bytes::from(out)).ok()?;
    Some(ApiRequest { text, ..req.clone() })
}

/// A positive integer. One beyond 64 bits is larger than any limit.
fn number(value: &Value) -> Option<u64> {
    let number = value.as_number().filter(|n| n.is_int() && !n.as_str().starts_with('-'))?;
    Some(number.as_u64().unwrap_or(u64::MAX)).filter(|n| *n > 0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn change(op: Operation, body: &str) -> Option<String> {
        let text = JsonText::client(body.to_owned().into()).unwrap();
        let req = ApiRequest {
            op,
            alias: "a".into(),
            stream: false,
            text,
            upload: None,
            headers: Vec::new(),
        };
        lowered(&req, 2000).map(|req| String::from_utf8(req.text.bytes().to_vec()).unwrap())
    }

    #[test]
    fn a_limit_is_lowered_or_added_and_never_raised() {
        let chat = |body: &str| change(Operation::Chat, body);
        assert_eq!(chat(r#"{"max_tokens":2000,"a":1}"#), None);
        assert_eq!(chat(r#"{"max_tokens":5}"#), None);
        assert_eq!(chat(r#"{"max_tokens": 2001 }"#).unwrap(), r#"{"max_tokens": 2000 }"#);
        assert_eq!(
            chat(r#"{"max_completion_tokens":99999999999999999999999}"#).unwrap(),
            r#"{"max_completion_tokens":2000}"#
        );
        assert_eq!(chat(r#" {"a":1}"#).unwrap(), r#" {"max_tokens":2000,"a":1}"#);
        assert_eq!(chat("{}").unwrap(), r#"{"max_tokens":2000}"#);
        assert_eq!(chat(r#"{"max_tokens":null}"#).unwrap(), r#"{"max_tokens":2000}"#);
        // Refused later, in the words of the translator.
        for wrong in [r#"{"max_tokens":0}"#, r#"{"max_tokens":-5}"#, r#"{"max_tokens":"9000"}"#] {
            assert_eq!(chat(wrong), None);
        }
        assert_eq!(
            change(Operation::Responses, r#"{"input":"x"}"#).unwrap(),
            r#"{"max_output_tokens":2000,"input":"x"}"#
        );
        assert_eq!(change(Operation::Compact, r#"{"input":"x"}"#), None);
    }

    #[test]
    fn a_thinking_budget_stays_below_the_limit() {
        let messages = |body: &str| change(Operation::Messages, body);
        assert_eq!(
            messages(r#"{"thinking":{"type":"enabled","budget_tokens":31999},"max_tokens":32000}"#)
                .unwrap(),
            r#"{"thinking":{"type":"enabled","budget_tokens":1999},"max_tokens":2000}"#
        );
        assert_eq!(
            messages(r#"{"thinking":{"type":"adaptive"},"max_tokens":32000}"#).unwrap(),
            r#"{"thinking":{"type":"adaptive"},"max_tokens":2000}"#
        );
    }
}
