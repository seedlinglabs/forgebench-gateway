//! Keeps keys, private names and encrypted reasoning out of everything a client or log can see.

use crate::json::{self, is_count};
use gw_types::{ErrorKind, GatewayError, Secret, Value};
use std::collections::HashSet;
use std::fmt;

const HIDDEN: &str = "***";

/// `text` without the secrets and anything that looks like a key.
pub(crate) fn mask(text: &str, secrets: &[Secret]) -> String {
    gw_types::mask(text, secrets.iter().map(Secret::expose))
}

/// Member names that clients read in a failed reply. A short deployment or host name can be a
/// part of one, so they stay.
const PROTOCOL: [&str; 34] = [
    "annotations",
    "arguments",
    "background",
    "call_id",
    "code",
    "content",
    "created_at",
    "details",
    "error",
    "id",
    "incomplete_details",
    "input_tokens",
    "input_tokens_details",
    "instructions",
    "item",
    "max_output_tokens",
    "message",
    "metadata",
    "model",
    "name",
    "object",
    "output",
    "output_tokens",
    "param",
    "reason",
    "reasoning",
    "response",
    "role",
    "sequence_number",
    "status",
    "text",
    "total_tokens",
    "type",
    "usage",
];

/// Mask the member names of one object. No name appears twice afterwards.
pub(crate) fn mask_names(members: &mut [(String, Value)], secrets: &[Secret]) {
    hide_names(members, |name| Some(mask(name, secrets)).filter(|masked| masked != name));
}

/// Give names a new text where `hide` has one, with a number if another member has it already.
fn hide_names(members: &mut [(String, Value)], hide: impl Fn(&str) -> Option<String>) {
    let hidden = |(at, (name, _)): (usize, &(String, Value))| {
        (!PROTOCOL.contains(&&**name)).then(|| hide(name)).flatten().map(|masked| (at, masked))
    };
    let hidden: Vec<(usize, String)> = members.iter().enumerate().filter_map(hidden).collect();
    if hidden.is_empty() {
        return;
    }
    let changed: HashSet<usize> = hidden.iter().map(|(at, _)| *at).collect();
    let kept = members.iter().enumerate().filter(|(at, _)| !changed.contains(at));
    let mut taken: HashSet<String> = kept.map(|(_, (name, _))| name.clone()).collect();
    let mut count = 1;
    for (at, masked) in hidden {
        let mut name = masked.clone();
        while !taken.insert(name.clone()) {
            count += 1;
            name = format!("{masked} {count}");
        }
        if let Some(member) = members.get_mut(at) {
            member.0 = name;
        }
    }
}

/// Mask every string in a value, member names too.
pub(crate) fn mask_value(value: &mut Value, secrets: &[Secret]) {
    match value {
        Value::String(text) => *text = mask(text, secrets),
        Value::Array(items) => items.iter_mut().for_each(|item| mask_value(item, secrets)),
        Value::Object(members) => {
            mask_names(members, secrets);
            members.iter_mut().for_each(|(_, member)| mask_value(member, secrets));
        }
        _ => {}
    }
}

/// Length of the pieces a payload is cut into for [`Encrypted::shares`].
const PIECE: usize = 16;

/// The encrypted payloads of one request, and what to say instead of a provider's message.
///
/// Providers quote what they could not decrypt. Whoever holds the payload can replay the hidden
/// reasoning, so it must not reach logs or other people.
#[derive(Clone, Default)]
pub(crate) struct Encrypted {
    values: Vec<String>,
    /// Aligned pieces of all payloads. A shared run of 31 bytes always holds one.
    pieces: HashSet<[u8; PIECE]>,
    message: &'static str,
}

impl fmt::Debug for Encrypted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Encrypted({} values)", self.values.len())
    }
}

impl Encrypted {
    /// `None` without any payload.
    pub fn new(values: Vec<String>, message: &'static str) -> Option<Self> {
        (!values.is_empty()).then(|| Self { values, pieces: HashSet::new(), message })
    }

    /// Cut the payloads only when a provider reports a failure.
    fn index(&mut self) {
        if self.pieces.is_empty() {
            let pieces = self.values.iter().flat_map(|value| value.as_bytes().chunks_exact(PIECE));
            self.pieces = pieces.filter_map(|piece| piece.try_into().ok()).collect();
        }
    }

    /// Whether the text and a payload have a long run in common, such as a shortened quote.
    fn shares(&self, text: &str) -> bool {
        text.as_bytes()
            .windows(PIECE)
            .any(|w| <[u8; PIECE]>::try_from(w).is_ok_and(|piece| self.pieces.contains(&piece)))
    }

    /// Whether the text holds a payload or a long run of one. A payload shorter than a piece is
    /// no ciphertext, and can be a word of the protocol.
    fn quotes(&self, text: &str) -> bool {
        self.values.iter().any(|value| value.len() >= PIECE && text.contains(&**value))
            || self.shares(text)
    }

    fn hide(&self, text: &mut String) {
        for value in &self.values {
            // An empty string is part of every payload, but there is nothing to hide.
            if !text.is_empty() && value.contains(&**text) {
                HIDDEN.clone_into(text);
                return;
            }
            if text.contains(&**value) {
                *text = text.replace(&**value, HIDDEN);
            }
        }
        if self.shares(text) {
            HIDDEN.clone_into(text);
        }
    }

    /// Remove diagnostics from a failed reply or event. Its type, status and usage stay.
    pub fn withhold(&mut self, value: &mut Value) {
        self.index();
        self.clean(value);
    }

    fn clean(&self, value: &mut Value) {
        match value {
            Value::Object(members) => {
                hide_names(members, |name| self.quotes(name).then(|| HIDDEN.to_owned()));
                for (name, member) in members {
                    match (&**name, &mut *member) {
                        ("metadata", _) => *member = Value::Object(Vec::new()),
                        ("message", Value::String(text)) => self.message.clone_into(text),
                        // Settlement and stream handling read these words, and a short one can be
                        // a part of a payload by chance.
                        ("type" | "status" | "object", Value::String(text)) => {
                            if self.quotes(text) {
                                HIDDEN.clone_into(text);
                            }
                        }
                        _ => self.clean(member),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.clean(item)),
            Value::String(text) => self.hide(text),
            _ => {}
        }
    }

    /// Whether these bytes of a failed event quote a payload.
    pub fn quoted_in(&mut self, bytes: &[u8]) -> bool {
        self.index();
        self.quotes(&String::from_utf8_lossy(bytes))
    }

    /// Keep the status, retry delay and identifiers of a provider's error, not its message.
    pub fn withhold_error(&mut self, mut error: GatewayError) -> GatewayError {
        if error.kind != ErrorKind::Provider {
            return error;
        }
        self.index();
        let safe = |field: &String| {
            !self.values.iter().any(|value| value.contains(&**field) || field.contains(&**value))
                && !self.shares(field)
        };
        error.code = error.code.take().filter(safe);
        error.provider_type = error.provider_type.take().filter(safe);
        error.upstream_id = error.upstream_id.take().filter(|id| safe(&id.to_string()));
        self.message.clone_into(&mut error.message);
        error.unmetered_429 = false;
        error
    }
}

/// Whether a reply reports a failure, by its status or its error.
pub(crate) fn failed(response: &Value) -> bool {
    json::text(response, "status") == Some("failed") || json::some(response.get("error"))
}

pub(crate) fn failed_event(event: &Value) -> bool {
    is_failure(json::text(event, "type").unwrap_or_default()) || json::some(event.get("error"))
}

pub(crate) fn is_failure(kind: &str) -> bool {
    matches!(kind, "error" | "response.error" | "response.failed")
}

/// Put the public alias in, and mask a failed reply. Diagnostics can be anywhere in one, so only
/// known protocol words are exempt.
pub(crate) fn rewrite(response: &mut Value, alias: &str, secrets: &[Secret], failed_event: bool) {
    let mask_all = failed_event || failed(response);
    let Value::Object(members) = response else { return };
    if mask_all {
        mask_names(members, secrets);
    }
    for (name, value) in members {
        let word = value.as_str().unwrap_or_default();
        match &**name {
            "model" => *value = alias.into(),
            "object" if word == "response" => {}
            "status" if matches!(word, "failed" | "completed" | "incomplete" | "in_progress") => {}
            _ if mask_all && !is_count(value) => mask_value(value, secrets),
            _ => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn masks_like_python() {
        let secrets = [Secret::new("key-1"), Secret::new("host")];
        for (text, expected) in [
            ("key-1 at host", "*** at ***"),
            ("x sk-abcdefgh. xsk-abcdefgh", "x ***. xsk-abcdefgh"),
            ("bEaReR \u{a0} abcdefgh.i, x", "Bearer ***, x"),
            ("Bearer sk-1234567890", "Bearer ***"),
            ("Bearer short", "Bearer short"),
            ("(AIzaaaaaaaaaaaaaaaaaaaaaaa)", "(***)"),
        ] {
            assert_eq!(mask(text, &secrets), expected);
        }
    }

    #[test]
    fn member_names_are_masked_and_stay_apart() {
        let text = r#"{"code":1,"a key-1":2,"b key-1":3,"key-1":4,"***":5,"x":{"key-1":6}}"#;
        let mut value = gw_types::JsonText::client(text.into()).unwrap().value();
        // The last one is a deployment that is named like a member.
        mask_value(&mut value, &[Secret::new("key-1"), Secret::new("code")]);
        let shown = json::encode(&value).unwrap();
        let want = r#"{"code":1,"a ***":2,"b ***":3,"*** 2":4,"***":5,"x":{"***":6}}"#;
        assert_eq!(shown, want);
        let payload = "0123456789abcdefghijklmnopqrstuvwxyz";
        let mut encrypted = Encrypted::new(vec![payload.into()], "hidden").unwrap();
        let mut value = Value::Object(vec![(format!("bad {payload}"), Value::Null)]);
        encrypted.withhold(&mut value);
        assert_eq!(json::encode(&value).unwrap(), r#"{"***":null}"#);
    }

    #[test]
    fn a_shortened_quote_is_found() {
        let payload: String = (0..200u32).map(|i| char::from(b'a' + (i * i % 23) as u8)).collect();
        let mut encrypted = Encrypted::new(vec![payload.clone()], "hidden").unwrap();
        for from in 0..40 {
            let quote = format!("bad item {}...", &payload[from..from + 31]);
            let mut value = Value::Object(vec![("param".into(), Value::from(&*quote))]);
            encrypted.withhold(&mut value);
            assert_eq!(json::text(&value, "param"), Some("***"));
            let mut error = GatewayError::provider(400, &*quote);
            error.code = Some(payload[from..from + 31].into());
            let error = encrypted.withhold_error(error);
            assert_eq!((&*error.message, error.code), ("hidden", None));
        }
        assert!(!format!("{encrypted:?}").contains(&payload[..8]));
    }
}
