//! Messages and token counts at Anthropic itself.
//!
//! The provider speaks the client's format, so every request is the client's own text with
//! another model name, and every stream is the provider's with the alias put back in its first
//! event.

use crate::alias::Alias;
use crate::hide::{Errors, hidden, reports};
use crate::json::{Kind, Node, parse, quoted, strict};
use crate::sizing::Scan;
use crate::{encoding, headers, sizing};
use bytes::Bytes;
use gw_types::{
    ApiRequest, AuthStyle, Body, BufferedReply, ErrorKind, Family, GatewayError, JsonText,
    Operation, Outbound, Outcome, Prepared, Proof, PyStyle, ReplyHead, ReplyReader, Secret, Splice,
    StreamStage, Target, Translator, Value, py_dumps,
};
use gw_wire::observe::{Ending, Evidence, UsageObserver, buffered, usage_value};
use gw_wire::text::string_end;
use std::sync::Arc;

pub(crate) const FAMILY: Family = Family("anthropic");
const API_BASE: &str = "https://api.anthropic.com";

/// Native `/v1/messages` or `/v1/messages/count_tokens`.
#[derive(Clone, Copy, Debug)]
pub struct AnthropicMessages {
    counting: bool,
}

impl AnthropicMessages {
    /// `POST /v1/messages`.
    pub const MESSAGES: Self = Self { counting: false };
    /// `POST /v1/messages/count_tokens`.
    pub const COUNT_TOKENS: Self = Self { counting: true };

    /// Reads the reply to a request that the caller prepared itself. `alias` is the name that the
    /// client used if it differs from the one that the provider was sent.
    pub fn reader(&self, model: &str, alias: Option<&str>, key: Secret) -> Box<dyn ReplyReader> {
        Box::new(NativeReply {
            op: if self.counting { Operation::CountTokens } else { Operation::Messages },
            family: FAMILY,
            rename: alias.is_some_and(|alias| alias != model),
            alias: alias.unwrap_or(model).into(),
            key,
        })
    }
}

/// The checks that Python makes for every Messages request, whatever the provider.
pub(crate) fn validate(req: &ApiRequest, scan: &Scan) -> Result<(), GatewayError> {
    let bytes = req.text.bytes();
    let member = |name: &str| req.text.member(name).and_then(|span| bytes.get(span));
    // The scan refuses elements that aren't objects, but not an empty list.
    let filled = |raw: &[u8]| {
        raw.get(1..).and_then(|rest| rest.trim_ascii_start().first()).is_some_and(|c| *c != b']')
    };
    let messages = member("messages")
        .is_some_and(|raw| if scan.plain() { filled(raw) } else { is_list_of_objects(raw) });
    if !messages {
        return Err(GatewayError::unsupported("Expected messages"));
    }
    let stream = match member("stream") {
        None | Some(b"false") => false,
        Some(b"true") => true,
        Some(_) => return Err(GatewayError::unsupported("Invalid stream option")),
    };
    if stream != req.stream || (stream && req.op != Operation::Messages) {
        return Err(GatewayError::unsupported("Invalid stream option"));
    }
    Ok(())
}

/// Checked JSON: an array that isn't empty and holds only objects. Nothing inside is read.
fn is_list_of_objects(raw: &[u8]) -> bool {
    let (mut depth, mut at, mut found, mut fresh) = (0_usize, 0, false, false);
    while let Some(c) = raw.get(at) {
        at += 1;
        match c {
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            b'"' => {
                let Some(end) = string_end(raw, at).filter(|_| depth > 1) else {
                    return false;
                };
                at = end.quote + 1;
            }
            b'[' if depth == 0 => (depth, fresh) = (1, true),
            b'{' if depth == 1 && fresh => (depth, fresh, found) = (2, false, true),
            b'{' | b'[' if depth > 1 => depth += 1,
            b'}' | b']' if depth > 0 => depth -= 1,
            b',' if depth == 1 => fresh = true,
            _ if depth > 1 => {}
            _ => return false,
        }
    }
    found
}

/// The client's text with the provider's name for the model.
pub(crate) fn with_model(text: &JsonText, model: &str) -> Result<Body, GatewayError> {
    let span = text.member("model").ok_or_else(|| GatewayError::unsupported("Expected a model"))?;
    let mut body = Splice::new(text.bytes().clone());
    body.replace(span, quoted(model).into());
    Ok(Body::Spliced(body))
}

impl Translator for AnthropicMessages {
    fn supports(&self, model: &str) -> bool {
        !model.is_empty() && model == model.trim_matches(gw_types::text::is_space)
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let path = match (req.op, self.counting) {
            (Operation::Messages, false) => "/v1/messages",
            (Operation::CountTokens, true) => "/v1/messages/count_tokens",
            _ => return Err(GatewayError::unsupported("Unsupported provider operation")),
        };
        let scan = Scan::native(req);
        validate(req, &scan)?;
        let needs = (!self.counting).then_some((&req.text, scan.plain()));
        Ok(Prepared {
            out: Outbound {
                url: format!("{API_BASE}{path}"),
                headers: headers::native(&req.headers, needs)?,
                auth: AuthStyle::XApiKey,
                body: with_model(&req.text, &target.model)?,
            },
            call: sizing::native(req, target, scan)?,
            reply: Box::new(NativeReply {
                op: req.op,
                family: target.family,
                rename: *req.alias != *target.model,
                alias: req.alias.clone(),
                key: target.key.clone(),
            }),
        })
    }

    fn recover(&self, error: &GatewayError, sent: &[u8]) -> Option<Bytes> {
        // Another deployment signed the block, or it has no text.
        let text = error.message.to_lowercase();
        let refused = !self.counting
            && error.kind == ErrorKind::Provider
            && error.status == Some(400)
            && text.contains("thinking")
            && (text.contains("signature") || text.contains("must contain thinking"));
        if refused { without_thinking(sent) } else { None }
    }
}

/// The body without its `thinking` directive and without old thinking blocks. A message that
/// held nothing else is left out. All that stays keeps its exact text.
fn without_thinking(sent: &[u8]) -> Option<Bytes> {
    let root = strict(sent)?;
    let mut out = Vec::with_capacity(sent.len());
    out.push(b'{');
    for member in root.object()?.iter().filter(|m| *m.name != *b"thinking") {
        separate(&mut out);
        out.extend_from_slice(member.raw_name);
        out.push(b':');
        let Some(messages) = member.value.array().filter(|_| *member.name == *b"messages") else {
            out.extend_from_slice(member.value.raw);
            continue;
        };
        out.push(b'[');
        for message in messages {
            let content = message.object().zip(message.get("content").and_then(|c| c.array()));
            let Some((members, blocks)) = content else {
                separate(&mut out);
                out.extend_from_slice(message.raw);
                continue;
            };
            let kept: Vec<_> = blocks
                .iter()
                .filter(|block| {
                    let kind = block.get("type");
                    !kind.is_some_and(|k| k.is("thinking") || k.is("redacted_thinking"))
                })
                .collect();
            if kept.len() == blocks.len() {
                separate(&mut out);
                out.extend_from_slice(message.raw);
            } else if !kept.is_empty() {
                separate(&mut out);
                out.push(b'{');
                for member in members {
                    separate(&mut out);
                    out.extend_from_slice(member.raw_name);
                    out.push(b':');
                    if *member.name != *b"content" {
                        out.extend_from_slice(member.value.raw);
                        continue;
                    }
                    out.push(b'[');
                    for block in &kept {
                        separate(&mut out);
                        out.extend_from_slice(block.raw);
                    }
                    out.push(b']');
                }
                out.push(b'}');
            }
        }
        out.push(b']');
    }
    out.push(b'}');
    Some(out.into())
}

/// A comma, unless a container was just opened.
fn separate(out: &mut Vec<u8>) {
    if !matches!(out.last(), Some(b'{' | b'[')) {
        out.push(b',');
    }
}

struct NativeReply {
    op: Operation,
    family: Family,
    /// The provider's name differs from the alias.
    rename: bool,
    alias: Arc<str>,
    key: Secret,
}

impl ReplyReader for NativeReply {
    fn buffered(
        self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        let refuse = |why: String| {
            GatewayError::reply_rejected(format!("non-JSON response from the provider: {why}"))
        };
        let text = encoding::decode(&body).map_err(refuse)?;
        let parsed = parse(&text).map_err(|problem| refuse(problem.message(&text)))?;
        let root = &parsed.root;

        let usage = root.get("usage").and_then(|usage| usage_value(usage.raw));
        let ran = |block: &&Node<'_>| block.get("type").is_some_and(|t| t.is("server_tool_use"));
        let ran = root.get("content").and_then(Node::array).unwrap_or_default().iter().find(ran);
        let ran = ran.map(|_| {
            let kind = ("type".to_owned(), "server_tool_use".into());
            ("content".to_owned(), Value::Array(vec![Value::Object(vec![kind])]))
        });
        let seen = usage.map(|usage| ("usage".to_owned(), usage)).into_iter().chain(ran).collect();
        let outcome =
            buffered(self.op, self.family, &Value::Object(seen)).outcome(Some(head.status));
        if parsed.odd || std::str::from_utf8(&text).is_err() {
            // The provider may bill it all the same.
            return Err(GatewayError {
                proof: outcome.proof,
                ..GatewayError::reply_rejected("Upstream response could not be encoded as JSON")
            });
        }
        // An error inside a success, or something that is no message at all.
        if (root.object().is_none() || reports(root))
            && let Some(mut value) = hidden(root, self.key.expose())
        {
            if value.get("model").is_some() {
                value.set("model", (*self.alias).into());
            } else if value.as_object().is_none() {
                value = Value::Object(vec![("data".to_owned(), value)]);
            }
            // Depth and numbers were checked, so this can't fail.
            let body = py_dumps(&value, PyStyle::CompactUnicode).unwrap_or_default().into();
            let (status, mime) = (head.status, "application/json");
            return Ok(BufferedReply { status, mime, body, outcome });
        }
        let alias = quoted(&self.alias);
        let mut out = Vec::with_capacity(text.len() + alias.len() + 16);
        match &root.kind {
            Kind::Object(members) if parsed.repeated => {
                // Readers disagree on a repeated name, so send each one once.
                out.push(b'{');
                for member in members {
                    separate(&mut out);
                    out.extend_from_slice(member.raw_name);
                    out.push(b':');
                    if *member.name == *b"model" {
                        out.extend_from_slice(&alias);
                    } else {
                        member.value.write(&mut out);
                    }
                }
                out.push(b'}');
            }
            Kind::Object(_) => match root.get("model") {
                Some(model) => {
                    out.extend_from_slice(&text[..model.at]);
                    out.extend_from_slice(&alias);
                    out.extend_from_slice(&text[model.at + model.raw.len()..]);
                }
                None => out.extend_from_slice(&text),
            },
            _ => {
                out.extend_from_slice(b"{\"data\":");
                root.write(&mut out);
                out.push(b'}');
            }
        }
        let (status, mime) = (head.status, "application/json");
        Ok(BufferedReply { status, mime, body: out.into(), outcome })
    }

    fn stream(self: Box<Self>, _: &ReplyHead) -> Box<dyn StreamStage> {
        let usage = Usage::new(self.family);
        let alias = self.rename.then(|| Alias::new(quoted(&self.alias)));
        Box::new(NativeStream { alias, errors: Errors::new(self.key), usage })
    }
}

/// The usage observer of a Messages stream, and what it concluded.
pub(crate) struct Usage {
    observer: Option<UsageObserver>,
    outcome: Option<Outcome>,
}

impl Usage {
    pub fn new(family: Family) -> Self {
        Self { observer: UsageObserver::new(Operation::Messages, family), outcome: None }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Result<(), GatewayError> {
        self.observer.as_mut().map_or(Ok(()), |observer| observer.feed(chunk))
    }

    pub fn ended(&self) -> Option<Outcome> {
        self.outcome
    }

    /// Close the books. Later calls repeat the first answer.
    pub fn end(&mut self, ending: Ending) -> Outcome {
        if let Some(observer) = self.observer.take() {
            self.outcome = Some(observer.end(ending).outcome(Some(200)));
        }
        self.outcome.unwrap_or(Outcome {
            state: gw_types::State::Interrupted,
            status: Some(200),
            proof: Proof::Unknown,
        })
    }
}

struct NativeStream {
    alias: Option<Alias>,
    errors: Errors,
    usage: Usage,
}

impl StreamStage for NativeStream {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let from = out.len();
        match &mut self.alias {
            Some(alias) => {
                let mut renamed = Vec::with_capacity(chunk.len() + 64);
                if alias.feed(chunk, &mut renamed) {
                    self.alias = None;
                }
                self.errors.feed(&renamed, out)?;
            }
            None => self.errors.feed(chunk, out)?,
        }
        let seen = self.usage.feed(out.get(from..).unwrap_or_default());
        if seen.is_err() {
            out.truncate(from);
        }
        seen
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        if let Some(outcome) = self.usage.ended() {
            return Ok(outcome);
        }
        let mut tail = Vec::new();
        if let Some(alias) = self.alias.take() {
            self.errors.feed(&alias.finish(), &mut tail)?;
        }
        self.errors.finish(&mut tail);
        self.usage.feed(&tail)?;
        out.extend_from_slice(&tail);
        Ok(self.usage.end(Ending::Clean(Evidence::default())))
    }

    /// The connection is cut, as the client then sees that the reply is incomplete.
    fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {
        self.usage.end(Ending::Failed);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn lists_of_objects_are_told_from_anything_else() {
        for good in ["[{}]", r#"[ {"a":[1,"]\"",{}]} , {"b":-1.5e3} ]"#, r#"[{"\\":null}]"#] {
            assert!(is_list_of_objects(good.as_bytes()), "{good}");
        }
        for bad in ["[]", "{}", "null", "[1]", "[{},1]", "[[]]", "\"[{}]\"", "[{},\"x\"]", "[true]"]
        {
            assert!(!is_list_of_objects(bad.as_bytes()), "{bad}");
        }
    }

    #[test]
    fn old_thinking_is_removed_and_the_rest_is_not_touched() {
        let sent = br#"{"model":"m", "thinking":{"type":"enabled"},"messages":[ {"role":"user","content":"thinking"},{"role":"assistant","content":[{"type":"thinking","thinking":"x","signature":"s"}]},{"content":[{"type":"redacted_thinking","data":"d"},{"type":"text", "text":"\u00e9"}],"role":"assistant"},{"role":"user","content":[]}],"max_tokens":1.0}"#;
        let want = br#"{"model":"m","messages":[{"role":"user","content":"thinking"},{"content":[{"type":"text", "text":"\u00e9"}],"role":"assistant"},{"role":"user","content":[]}],"max_tokens":1.0}"#;
        assert_eq!(without_thinking(sent).unwrap(), &want[..]);
        let error = |status, message: &str| GatewayError::provider(status, message);
        let again = |e: &GatewayError| AnthropicMessages::MESSAGES.recover(e, sent).is_some();
        assert!(again(&error(400, "Invalid `Signature` in `thinking` block")));
        assert!(again(&error(400, "each block must contain thinking")));
        assert!(!again(&error(400, "invalid signature")));
        assert!(!again(&error(401, "Invalid signature in thinking block")));
        let refusal = error(400, "Invalid signature in thinking block");
        assert!(AnthropicMessages::COUNT_TOKENS.recover(&refusal, sent).is_none());
    }
}
