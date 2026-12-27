//! Keeps keys, private names and encrypted reasoning out of everything a client or log can see.

use crate::json::{self, is_count};
use gw_types::{ErrorKind, GatewayError, Secret, Value};
use std::collections::HashSet;
use std::fmt;

const HIDDEN: &str = "***";

/// `text` with each secret, in this order, and anything that looks like a key replaced.
pub(crate) fn mask(text: &str, secrets: &[Secret]) -> String {
    let mut text = text.to_owned();
    for secret in secrets.iter().map(Secret::expose).filter(|s| !s.is_empty()) {
        if text.contains(secret) {
            text = text.replace(secret, HIDDEN);
        }
    }
    let patterns: [(Find, &str); 3] = [
        (bearer, "Bearer ***"),
        (|s| key(s, "sk-", 8, |b| b == b'_' || b == b'-'), HIDDEN),
        (|s| key(s, "AIza", 20, |b| b == b'_' || b == b'-'), HIDDEN),
    ];
    for (find, with) in patterns {
        text = substitute(text, find, with);
    }
    text
}

/// The length of a match at the start of a text.
type Find = fn(&str) -> Option<usize>;

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Replace every match that starts at a word boundary.
fn substitute(text: String, find: Find, with: &str) -> String {
    let (mut out, mut copied, mut at, mut word) = (String::new(), 0, 0, false);
    while let Some(c) = text[at..].chars().next() {
        match if word || !matches!(c, 'B' | 'b' | 's' | 'A') { None } else { find(&text[at..]) } {
            Some(n) => {
                out.push_str(&text[copied..at]);
                out.push_str(with);
                at += n;
                copied = at;
                word = text[..at].chars().next_back().is_some_and(is_word);
            }
            None => {
                at += c.len_utf8();
                word = is_word(c);
            }
        }
    }
    if copied == 0 {
        return text;
    }
    out.push_str(&text[copied..]);
    out
}

fn key(text: &str, prefix: &str, least: usize, extra: fn(u8) -> bool) -> Option<usize> {
    let rest = text.strip_prefix(prefix)?.bytes();
    let n = rest.take_while(|b| b.is_ascii_alphanumeric() || extra(*b)).count();
    (n >= least).then_some(prefix.len() + n)
}

fn bearer(text: &str) -> Option<usize> {
    let (word, rest) = text.split_at_checked(6)?;
    let token = rest.trim_start_matches(json::is_space);
    if !word.eq_ignore_ascii_case("bearer") || token.len() == rest.len() {
        return None;
    }
    // Ignoring case, `[a-z]` of a Python pattern also matches these four.
    let part = |c: &char| {
        c.is_ascii_alphanumeric()
            || matches!(c, '.' | '_' | '~' | '+' | '/' | '=' | '-')
            || matches!(c, '\u{130}' | '\u{131}' | '\u{17f}' | '\u{212a}')
    };
    let (count, size) =
        token.chars().take_while(part).fold((0, 0), |(n, size), c| (n + 1, size + c.len_utf8()));
    (count >= 8).then_some(text.len() - token.len() + size)
}

/// Mask every string in a value. Keys stay.
pub(crate) fn mask_value(value: &mut Value, secrets: &[Secret]) {
    match value {
        Value::String(text) => *text = mask(text, secrets),
        Value::Array(items) => items.iter_mut().for_each(|item| mask_value(item, secrets)),
        Value::Object(members) => {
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
