//! `generateContent` replies to Chat completions, buffered and streamed.

mod stream;
mod usage;

use crate::json::{Bad, J, R, Str, parse, utf8, write_str};
use crate::mask::mask;
use bytes::Bytes;
use gw_types::{
    BufferedReply, GatewayError, Outcome, Proof, ReplyHead, ReplyReader, Secret, State, StreamStage,
};
use std::time::{SystemTime, UNIX_EPOCH};
use stream::Stream;
use usage::{Meta, grounded};

/// Finish reasons after which nothing of the reply may be shown.
const BLOCKED: [&str; 7] = [
    "SAFETY",
    "RECITATION",
    "BLOCKLIST",
    "PROHIBITED_CONTENT",
    "SPII",
    "IMAGE_SAFETY",
    "IMAGE_PROHIBITED_CONTENT",
];
/// Others that mean the same to a client.
const FILTERED: [&str; 6] =
    ["LANGUAGE", "OTHER", "NO_IMAGE", "IMAGE_RECITATION", "IMAGE_OTHER", "ESCALATION"];
/// Evidence of Google's own tools, and its place in a completion.
const METADATA: [(&str, &str); 4] = [
    ("groundingMetadata", "vertex_ai_grounding_metadata"),
    ("urlContextMetadata", "vertex_ai_url_context_metadata"),
    ("safetyRatings", "vertex_ai_safety_results"),
    ("citationMetadata", "vertex_ai_citation_metadata"),
];

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_secs())
}

/// Random lowercase hex, at most 32 digits.
fn hex(digits: usize) -> String {
    let mut text = format!("{:032x}", rand::random::<u128>());
    text.truncate(digits);
    text
}

/// `chatcmpl-` and a version 4 UUID.
fn completion_id() -> String {
    let n = rand::random::<u128>() & !(0xf << 76) & !(0x3 << 62) | 0x4 << 76 | 0x2 << 62;
    let h = format!("{n:032x}");
    format!("chatcmpl-{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Python's `reason in SET`, which raises for lists and objects.
fn among(reason: Option<&J<'_>>, sets: &[&[&str]]) -> R<bool> {
    match reason {
        Some(reason) if !reason.hashable() => Err(Bad),
        Some(J::Str(text)) => Ok(sets.iter().any(|set| set.iter().any(|name| text.is(name)))),
        _ => Ok(false),
    }
}

fn finish_reason(reason: Option<&J<'_>>, has_tools: bool) -> R<&'static str> {
    Ok(if has_tools {
        "tool_calls"
    } else if among(reason, &[&BLOCKED, &FILTERED])? {
        "content_filter"
    } else if reason.is_some_and(|reason| reason.is("MAX_TOKENS")) {
        "length"
    } else {
        "stop"
    })
}

/// `"blockReason" in (feedback or {})`
fn has_block_reason(body: &J<'_>) -> R<bool> {
    Ok(match body.full("promptFeedback")? {
        None => false,
        Some(J::Obj(members)) => members.iter().any(|(key, _)| key.raw() == "blockReason"),
        Some(J::Arr(items)) => items.iter().any(|item| item.is("blockReason")),
        Some(J::Str(text)) => text.decode().contains("blockReason"),
        Some(_) => return Err(Bad),
    })
}

/// `body.get(name) or []`, which must then be a list.
fn list<'j, 'a>(body: &'j J<'a>, name: &str) -> R<&'j [J<'a>]> {
    body.full(name)?.map_or(Ok(&[][..]), J::arr)
}

/// The parts of a candidate.
fn parts<'j, 'a>(candidate: &'j J<'a>) -> R<&'j [J<'a>]> {
    candidate.full("content")?.map_or(Ok(&[][..]), |content| list(content, "parts"))
}

struct ToolCall<'a> {
    id: J<'a>,
    name: J<'a>,
    /// JSON text.
    arguments: Str<'a>,
    signature: Option<J<'a>>,
}

/// The parts of one candidate, sorted for a Chat message.
#[derive(Default)]
struct Message<'a> {
    text: Vec<Str<'a>>,
    thoughts: Vec<(Str<'a>, Option<J<'a>>)>,
    signatures: Vec<J<'a>>,
    calls: Vec<ToolCall<'a>>,
}

impl<'a> Message<'a> {
    fn read(parts: &[J<'a>]) -> R<Self> {
        let mut message = Self::default();
        for part in parts {
            let signature = part.full("thoughtSignature")?;
            message.signatures.extend(signature.cloned());
            if let Some(text) = part.full("text")? {
                let text = text.str()?.clone();
                if part.full("thought")?.is_some() {
                    message.thoughts.push((text, signature.cloned()));
                } else {
                    message.text.push(text);
                }
            }
            if let Some(call) = part.get("functionCall")? {
                let id = match call.full("id")? {
                    Some(id) => id.clone(),
                    None => J::Str(Str::text(&format!("call_{}", hex(28)))),
                };
                let id = match signature {
                    Some(signature) => J::Str(Str::concat([
                        &id.display(),
                        &Str::lit("__thought__"),
                        &signature.display(),
                    ])),
                    None => id,
                };
                let mut arguments = String::new();
                let name = call.at("name")?.clone();
                call.at("args")?.dumped(&mut arguments);
                message.calls.push(ToolCall {
                    id,
                    name,
                    arguments: Str::escaped(arguments),
                    signature: signature.cloned(),
                });
            }
        }
        Ok(message)
    }

    /// Everything but the braces. A stream leaves out empty images and the thought blocks.
    fn write(&self, out: &mut String, role: bool, offset: u64, strict: bool) -> R<()> {
        let put = |value: &J<'_>, out: &mut String| {
            if strict { value.write(out) } else { value.write_ascii(out) }
        };
        let joined = |texts: &mut dyn Iterator<Item = &Str<'a>>, out: &mut String| -> R<()> {
            out.push('"');
            for text in texts {
                if strict && text.lone() {
                    return Err(Bad);
                }
                out.push_str(text.raw());
            }
            out.push('"');
            Ok(())
        };
        let start = out.len();
        let next = |out: &mut String| {
            if out.len() > start {
                out.push(',');
            }
        };
        if role {
            out.push_str("\"role\":\"assistant\"");
        }
        if strict {
            next(out);
            out.push_str("\"images\":[],\"thinking_blocks\":[");
            for (i, (text, signature)) in self.thoughts.iter().enumerate() {
                out.push_str(if i > 0 { "," } else { "" });
                out.push_str("{\"type\":\"thinking\",\"thinking\":");
                write_str(text, out, strict)?;
                if let Some(signature) = signature {
                    out.push_str(",\"signature\":");
                    put(signature, out)?;
                }
                out.push('}');
            }
            out.push(']');
        }
        if !self.text.is_empty() {
            next(out);
            out.push_str("\"content\":");
            joined(&mut self.text.iter(), out)?;
        }
        if !self.thoughts.is_empty() {
            next(out);
            out.push_str("\"reasoning_content\":");
            joined(&mut self.thoughts.iter().map(|(text, _)| text), out)?;
        }
        if !self.signatures.is_empty() {
            next(out);
            out.push_str("\"provider_specific_fields\":{\"thought_signatures\":");
            put(&J::Arr(self.signatures.clone()), out)?;
            out.push('}');
        }
        if !self.calls.is_empty() {
            next(out);
            out.push_str("\"tool_calls\":[");
            for (i, call) in (offset..).zip(&self.calls) {
                out.push_str(if i > offset { ",{\"id\":" } else { "{\"id\":" });
                put(&call.id, out)?;
                out.push_str(&format!(",\"index\":{i},\"type\":\"function\",\"function\":{{"));
                out.push_str("\"name\":");
                put(&call.name, out)?;
                out.push_str(",\"arguments\":");
                write_str(&call.arguments, out, strict)?;
                out.push('}');
                if let Some(signature) = &call.signature {
                    out.push_str(",\"provider_specific_fields\":{\"thought_signature\":");
                    put(signature, out)?;
                    out.push('}');
                }
                out.push('}');
            }
            out.push(']');
        }
        Ok(())
    }
}

/// Reads one reply. Made with the request it answers.
pub(crate) struct Reply {
    /// The public alias as a JSON string.
    alias: String,
    key: Secret,
}

impl Reply {
    pub(crate) fn new(alias: &str, key: Secret) -> Self {
        let mut text = String::new();
        // It can't fail: a Rust string holds no surrogate.
        let _ = write_str(&Str::text(alias), &mut text, true);
        Self { alias: text, key }
    }

    /// Why a 2xx reply with an `error` member fails.
    fn error(&self, error: &J<'_>) -> GatewayError {
        let J::Obj(_) = error else {
            return GatewayError::provider(502, "Invalid Gemini response");
        };
        let status = status_of(error);
        let message = match error.full("message") {
            Ok(Some(message)) => message.display().decode().into_owned(),
            _ => "Gemini error".to_owned(),
        };
        GatewayError::provider(status, mask(&message, [self.key.expose()]))
    }

    fn completion(&self, body: &J<'_>) -> R<(String, R<()>, Proof)> {
        // Without a prompt nothing else matters, not even the shape of the candidates.
        let refused = has_block_reason(body)?;
        let candidates = if refused { &[] } else { list(body, "candidates")? };
        let blocked = refused
            || match candidates.first() {
                Some(first) => among(first.get("finishReason")?, &[&BLOCKED])?,
                None => false,
            };
        if let Some(version) = body.full("modelVersion")? {
            // The alias replaces it, but Python splits it first.
            version.str()?;
        }
        let meta = match body.get("usageMetadata")? {
            Some(meta) => Meta::read(meta),
            None => None,
        };
        let usage = match meta {
            Some(meta) => meta.usage(grounded(body)?)?,
            None => None,
        };
        if !blocked && candidates.is_empty() {
            return Err(Bad);
        }
        // Python reads all candidates before it encodes any of them.
        let mut choices = Vec::new();
        if !blocked {
            for candidate in candidates {
                let message = Message::read(parts(candidate)?)?;
                let native = candidate.get("finishReason")?;
                let native = native.filter(|reason| !matches!(reason, J::Null));
                let finish = finish_reason(native, !message.calls.is_empty())?;
                choices.push((candidate, message, native, finish));
            }
        }

        let mut out = String::from("{\"id\":");
        let write = |out: &mut String| -> R<()> {
            match body.full("responseId")?.filter(|_| !blocked) {
                Some(id) => id.write(out)?,
                None => out.push_str(&format!("\"{}\"", completion_id())),
            }
            let (now, alias) = (now(), &self.alias);
            out.push_str(&format!(",\"object\":\"chat.completion\",\"created\":{now},"));
            out.push_str(&format!("\"model\":{alias},\"choices\":["));
            if blocked {
                out.push_str("{\"index\":0,\"finish_reason\":\"content_filter\",");
                out.push_str("\"message\":{\"role\":\"assistant\"}}");
            }
            let mut offset = 0;
            for (i, (candidate, message, native, finish)) in choices.iter().enumerate() {
                out.push_str(if i > 0 { ",{\"index\":" } else { "{\"index\":" });
                match candidate.get("index")? {
                    Some(index) => index.write(out)?,
                    None => out.push_str(&i.to_string()),
                }
                out.push_str(",\"message\":{");
                message.write(out, true, offset, true)?;
                offset += message.calls.len() as u64;
                out.push_str(&format!("}},\"finish_reason\":\"{finish}\""));
                if let Some(native) = native {
                    out.push_str(",\"provider_specific_fields\":{\"native_finish_reason\":");
                    native.write(out)?;
                    out.push('}');
                }
                out.push('}');
            }
            out.push(']');
            if let Some(usage) = &usage {
                out.push_str(",\"usage\":");
                usage.write(out);
            }
            for (source, name) in METADATA.iter().filter(|_| !blocked) {
                let found = candidates.iter().filter_map(|c| c.full(source).ok()?);
                out.push_str(&format!(",\"{name}\":"));
                J::Arr(found.cloned().collect()).write(out)?;
            }
            out.push('}');
            Ok(())
        };
        let encoded = write(&mut out);
        Ok((out, encoded, usage.map_or(Proof::Unknown, |usage| usage.proof())))
    }
}

/// An HTTP error status the provider reports inside a 2xx reply.
fn status_of(error: &J<'_>) -> u16 {
    let code = error.get("code").ok().flatten().and_then(J::int);
    code.and_then(|n| n.parse().ok()).filter(|n| (400..=599).contains(n)).unwrap_or(502)
}

impl ReplyReader for Reply {
    fn buffered(
        self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        let invalid = |_| GatewayError::reply_rejected("Invalid Gemini response");
        let text = utf8(&body).ok_or(Bad).map_err(invalid)?;
        let data = parse(text).map_err(|_| invalid(Bad))?;
        if let Some(error) = data.get("error").map_err(invalid)? {
            return Err(self.error(error));
        }
        let (text, encoded, proof) = self.completion(&data).map_err(invalid)?;
        if encoded.is_err() {
            // The provider's counters are fine, so the call is still charged.
            let message = "Upstream response could not be encoded as JSON";
            return Err(GatewayError { proof, ..GatewayError::reply_rejected(message) });
        }
        Ok(BufferedReply {
            status: 200,
            mime: "application/json",
            body: text.into(),
            outcome: Outcome { state: State::Complete, status: Some(head.status), proof },
        })
    }

    fn stream(self: Box<Self>, head: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(Stream::new(*self, head.status))
    }
}
