//! The most that one request can use, for budgets that must never be passed.
//!
//! No tokenizer makes more tokens than a text has bytes, and the text is part of the request,
//! whose JSON never makes it shorter. So the length of the body is a ceiling for its text. Images
//! have size rules of their own. Everything else that a provider can charge for is found here by
//! **what is known to be free of other charges**. A tool, option or kind of content that isn't on
//! a list below counts as a surcharge, and a budget refuses it.
//!
//! One walk decides both "this is priced as an image" and "this isn't text". It looks at real
//! content only: the same shape in a tool's schema or arguments is text, whatever it looks like.

use crate::media::{CLAUDE_IMAGE_TOKENS, Dims, billed_image_tokens, inline_image_dims};
use gw_types::{CacheLife, Call, Extent, Family, JsonText, Operation, Surcharge, UnitKind, Value};
use memchr::memmem;

/// Instructions that a provider adds for tools and output formats. Anthropic documents up to 804
/// tokens for tools and 974 for its text editor. OpenAI and Google publish no number.
const MARGIN: u64 = 1280;
const TYPED_TOOL: u64 = 1024;
const TOOLSET: u64 = 8192;

/// More than any model's context window.
const MOST_TOKENS: u64 = 1 << 24;
/// Added text and uncounted reasoning, several times over.
const PLAUSIBLE_MARGIN: u64 = 1 << 17;

/// What an estimate counts for one image.
const IMAGE_ESTIMATE: u64 = 1500;

/// Options that only shape the reply, or that the gateway reads itself.
const CHAT: [&str; 40] = [
    "api_key",
    "disable_fallbacks",
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "max_completion_tokens",
    "max_retries",
    "max_tokens",
    "messages",
    "metadata",
    "min_p",
    "modalities",
    "model",
    "n",
    "num_retries",
    "parallel_tool_calls",
    "presence_penalty",
    "prompt_cache_key",
    "random_seed",
    "reasoning",
    "reasoning_effort",
    "repetition_penalty",
    "response_format",
    "safe_prompt",
    "safety_identifier",
    "seed",
    "service_tier",
    "stop",
    "store",
    "stream",
    "stream_options",
    "temperature",
    "thinking",
    "tool_choice",
    "tools",
    "top_k",
    "top_logprobs",
    "top_p",
    "transforms",
    "user",
];
const CHAT_MORE: [&str; 1] = ["verbosity"];
const MESSAGES: [&str; 20] = [
    "cache_control",
    "context_management",
    "inference_geo",
    "max_tokens",
    "messages",
    "metadata",
    "model",
    "output_config",
    "output_format",
    "service_tier",
    "speed",
    "stop_sequences",
    "stream",
    "system",
    "temperature",
    "thinking",
    "tool_choice",
    "tools",
    "top_k",
    "top_p",
];
const RESPONSES: [&str; 26] = [
    "background",
    "client_metadata",
    "include",
    "input",
    "instructions",
    "max_output_tokens",
    "max_tool_calls",
    "metadata",
    "model",
    "parallel_tool_calls",
    "prompt_cache_key",
    "prompt_cache_options",
    "reasoning",
    "safety_identifier",
    "service_tier",
    "store",
    "stream",
    "stream_options",
    "temperature",
    "text",
    "tool_choice",
    "tools",
    "top_logprobs",
    "top_p",
    "truncation",
    "user",
];
const TIERS: [&str; 4] = ["auto", "default", "standard_only", "flex"];

/// Anthropic tools that the client runs. A version follows the name.
const CLIENT_TOOLS: [&str; 5] = ["bash_", "text_editor_", "memory_", "computer_", "browser_"];
/// Edits that only take old text out of the prompt. A compaction is another reply, which the
/// usage of the message leaves out.
const EDITS: [&str; 2] = ["clear_tool_uses_", "clear_thinking_"];

/// Kinds of content that are text in the body and nothing else.
const TEXT_KINDS: [&str; 12] = [
    "text",
    "input_text",
    "output_text",
    "refusal",
    "thinking",
    "redacted_thinking",
    "tool_use",
    "tool_result",
    "message",
    "function_call",
    "function_call_output",
    "reasoning",
];
/// More of them, but their text may have come from outside this conversation's bodies.
const REPLAYED_KINDS: [&str; 10] = [
    "additional_tools",
    "compaction",
    "custom_tool_call",
    "custom_tool_call_output",
    "item_reference",
    "search_result",
    "server_tool_use",
    "tool_reference",
    "web_search_call",
    "web_search_tool_result",
];
/// Models that search without being asked.
const SEARCHING: [&str; 3] = ["search", "compound", "sonar"];
const OUTSIDE: [&str; 8] = [
    "previous_response_id",
    "conversation",
    "prompt",
    "container",
    "mcp_servers",
    "web_search_options",
    "cached_content",
    "cachedContent",
];

fn kind(value: &Value) -> Option<&str> {
    value.get("type").and_then(Value::as_str)
}

fn list(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).unwrap_or_default()
}

/// Null, false and empty values ask for nothing.
fn asks(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Array(items) => !items.is_empty(),
        Value::Object(members) => !members.is_empty(),
        _ => true,
    }
}

#[derive(Default)]
struct Found {
    surcharge: Option<Surcharge>,
    /// Extra tokens for tools whose definition the provider adds.
    tools: u64,
    images: usize,
    dims: Vec<Option<Dims>>,
    /// Encoded image data, which its provider doesn't read as text.
    picture_bytes: u64,
    cache: Option<CacheLife>,
    /// Input can come from outside the body.
    outside: bool,
}

impl Found {
    /// Only a search can ever have a price. So anything else that costs more wins over it,
    /// whichever comes first, and what is reported as a search is nothing but searches.
    fn charge(&mut self, what: Surcharge) {
        if matches!(self.surcharge, None | Some(Surcharge::Search)) {
            self.surcharge = Some(what);
        }
    }

    fn option(&mut self, op: Operation, name: &str, value: &Value) {
        self.outside |= OUTSIDE.contains(&name);
        if !asks(value) {
            return;
        }
        let known = match op {
            Operation::Messages => MESSAGES.binary_search(&name).is_ok(),
            Operation::Responses | Operation::Compact => RESPONSES.binary_search(&name).is_ok(),
            _ => CHAT.binary_search(&name).is_ok() || CHAT_MORE.contains(&name),
        };
        let text = value.as_str();
        match name {
            _ if !known => self.charge(Surcharge::Option),
            "service_tier" if !text.is_some_and(|tier| TIERS.contains(&tier)) => {
                self.charge(Surcharge::Tier);
            }
            "speed" if text != Some("standard") => self.charge(Surcharge::Tier),
            "inference_geo" if text != Some("global") => self.charge(Surcharge::Tier),
            "modalities" if !list(Some(value)).iter().all(|m| m.as_str() == Some("text")) => {
                self.charge(Surcharge::Content);
            }
            "modalities" if value.as_array().is_none() => self.charge(Surcharge::Content),
            "context_management" => {
                let edits = value.get("edits");
                let plain = |edit: &Value| {
                    kind(edit).is_some_and(|k| EDITS.iter().any(|name| versioned(k, name)))
                };
                let only = value.as_object().is_some_and(|m| m.iter().all(|(n, _)| n == "edits"));
                if !only || !list(edits).iter().all(plain) {
                    self.charge(Surcharge::Option);
                }
            }
            "cache_control" | "prompt_cache_options" => self.cache_control(value),
            _ => {}
        }
    }

    fn cache_control(&mut self, value: &Value) {
        if !asks(value) {
            return;
        }
        let life = match value.get("ttl") {
            None | Some(Value::Null) => CacheLife::Short,
            Some(ttl) if matches!(ttl.as_str(), Some("5m" | "30m")) => CacheLife::Short,
            // An unknown time may cost as much as the longest one that is known.
            Some(_) => CacheLife::Long,
        };
        self.cache = self.cache.max(Some(life));
    }

    /// Cache marks, at any depth. One in a tool's arguments is only text, which costs nothing but
    /// a larger hold.
    fn cache_marks(&mut self, value: &Value) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| self.cache_marks(item)),
            Value::Object(members) => {
                for (name, child) in members {
                    // The second one is OpenAI's, on a part of the content.
                    if name == "cache_control" || name == "prompt_cache_breakpoint" {
                        self.cache_control(child);
                    } else {
                        self.cache_marks(child);
                    }
                }
            }
            _ => {}
        }
    }

    fn tool(&mut self, op: Operation, tool: &Value) {
        let named = kind(tool);
        let typed = tool.get("type").is_some();
        let client = matches!(named, Some("function" | "custom"));
        self.outside |=
            !(client || named == Some("namespace") || !typed && tool.get("name").is_some());
        match op {
            Operation::Messages => match named {
                Some("custom") => {}
                None if !typed && tool.get("name").is_some() => {}
                Some(kind) if CLIENT_TOOLS.iter().any(|name| versioned(kind, name)) => {
                    self.tools += if kind.contains("toolset") { TOOLSET } else { TYPED_TOOL };
                }
                Some(kind) if versioned(kind, "web_search_") => self.charge(Surcharge::Search),
                _ => self.charge(Surcharge::Tool),
            },
            Operation::Responses | Operation::Compact => match named {
                _ if client => {}
                Some("namespace") => {
                    let run_here = |tool: &Value| matches!(kind(tool), Some("function" | "custom"));
                    let inner = tool.get("tools").and_then(Value::as_array);
                    if !inner.is_some_and(|tools| tools.iter().all(run_here)) {
                        self.charge(Surcharge::Tool);
                    }
                }
                Some("web_search") => self.charge(Surcharge::Search),
                _ => self.charge(Surcharge::Tool),
            },
            _ if client => {}
            // Some clients leave out the type of a function, or write it as Gemini does.
            _ if !typed && (tool.get("function").is_some() || tool.get("name").is_some()) => {}
            _ if !typed
                && tool.as_object().is_some_and(|members| {
                    !members.is_empty()
                        && members.iter().all(|(name, _)| {
                            name == "functionDeclarations" || name == "function_declarations"
                        })
                }) => {}
            _ => self.charge(Surcharge::Tool),
        }
    }

    fn image(&mut self, url: Option<&str>, bytes: u64) {
        self.images += 1;
        self.dims.push(url.and_then(inline_image_dims));
        self.picture_bytes += bytes;
    }

    fn image_url(&mut self, image: Option<&Value>) {
        let url = image.and_then(Value::as_str);
        self.image(url, url.map_or(0, encoded));
    }

    /// The content of a message, or of a tool's result.
    fn content(&mut self, op: Operation, content: Option<&Value>) {
        for part in list(content) {
            if part.as_object().is_none() {
                self.charge(Surcharge::Content);
                continue;
            }
            self.part(op, part);
        }
    }

    fn part(&mut self, op: Operation, part: &Value) {
        let named = kind(part);
        match named {
            None if part.get("type").is_none() => {}
            Some(kind) if TEXT_KINDS.contains(&kind) => {}
            _ => self.outside = true,
        }
        match (op, named) {
            (Operation::Chat, Some("image_url")) => {
                let image = part.get("image_url");
                match image.filter(|image| image.as_object().is_some()) {
                    Some(object) => self.image_url(object.get("url")),
                    None => self.image_url(image),
                }
            }
            (Operation::Chat, Some("file")) => {
                let data = part.get("file").and_then(|file| file.get("file_data"));
                if !data.and_then(Value::as_str).is_some_and(|d| d.starts_with("data:text/")) {
                    self.charge(Surcharge::Content);
                }
            }
            (Operation::Responses | Operation::Compact, Some("input_image")) => {
                self.image_url(part.get("image_url"));
            }
            (Operation::Messages, Some("image")) => {
                let source = part.get("source");
                let inline = source.filter(|source| kind(source) == Some("base64"));
                let data = inline.and_then(|source| source.get("data")).and_then(Value::as_str);
                let bytes = data.filter(|data| is_base64(data)).map_or(0, |data| data.len() as u64);
                self.image(None, bytes);
            }
            (Operation::Messages, Some("tool_result")) => self.content(op, part.get("content")),
            (Operation::Messages, Some("document")) => {
                let source = part.get("source");
                match source.and_then(kind) {
                    Some("text") => {}
                    Some("content") => self.content(op, source.and_then(|s| s.get("content"))),
                    _ => self.charge(Surcharge::Content),
                }
            }
            (_, Some(kind)) if TEXT_KINDS.contains(&kind) || REPLAYED_KINDS.contains(&kind) => {}
            (_, None) if part.get("type").is_none() => {}
            _ => self.charge(Surcharge::Content),
        }
    }

    fn messages(&mut self, op: Operation, messages: &Value) {
        for message in list(Some(messages)) {
            if message.get("audio").is_some_and(asks) {
                self.charge(Surcharge::Content);
            }
            self.content(op, message.get("content"));
        }
    }

    fn input(&mut self, op: Operation, input: &Value) {
        for item in list(Some(input)) {
            let named = kind(item);
            match named {
                None if item.get("type").is_none() => {}
                Some(kind) if TEXT_KINDS.contains(&kind) => {}
                Some(kind) if REPLAYED_KINDS.contains(&kind) => self.outside = true,
                _ => {
                    self.outside = true;
                    self.charge(Surcharge::Content);
                }
            }
            match named {
                None | Some("message") => self.content(op, item.get("content")),
                Some("function_call_output" | "custom_tool_call_output") => {
                    self.content(op, item.get("output"));
                }
                Some("additional_tools") => {
                    list(item.get("tools")).iter().for_each(|tool| self.tool(op, tool));
                }
                _ => {}
            }
        }
    }
}

/// `prefix` and then a date, as in `bash_20250124`. More words may stand between.
fn versioned(kind: &str, prefix: &str) -> bool {
    kind.starts_with(prefix)
        && kind
            .rsplit_once('_')
            .is_some_and(|(_, date)| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
}

/// The length of the base64 data in an image's data URL. The rest of the URL counts as text.
fn encoded(url: &str) -> u64 {
    let Some(at) = url.find(',').filter(|at| *at < 64) else { return 0 };
    let (head, data) = url.split_at(at);
    let head = head.to_ascii_lowercase();
    let subtype = head.strip_prefix("data:image/").and_then(|rest| rest.strip_suffix(";base64"));
    let named = subtype.is_some_and(|name| {
        (1..=20).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_lowercase() || b"+.-".contains(&b))
    });
    let data = data.get(1..).unwrap_or_default();
    if named && is_base64(data) { data.len() as u64 } else { 0 }
}

fn is_base64(data: &str) -> bool {
    let text = data.strip_suffix("==").or(data.strip_suffix('=')).unwrap_or(data);
    text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

/// Whether every `type` in this JSON is a kind of text and no message refers to sound. A quick look that saves building the tree
/// of a long conversation. It may say no without need, never yes.
fn only_text_kinds(raw: &[u8]) -> bool {
    // A name can be written with escapes.
    let any = |word: &[u8]| memmem::find(raw, word).is_some();
    if any(b"\\u00") || any(b"\"audio\"") {
        return false;
    }
    memmem::find_iter(raw, b"\"type\"").all(|at| {
        let rest = raw.get(at + 6..).unwrap_or_default().trim_ascii_start();
        // The word can also be a value. Then no colon follows.
        let Some(value) = rest.strip_prefix(b":") else { return true };
        let Some(value) = value.trim_ascii_start().strip_prefix(b"\"") else { return false };
        let end = memchr::memchr(b'"', value).unwrap_or(0);
        let word = value.get(..end).and_then(|word| std::str::from_utf8(word).ok());
        word.is_some_and(|word| TEXT_KINDS.contains(&word) || word == "ephemeral")
    })
}

/// No fewer than the input tokens of a request whose body has `length` bytes and holds only text.
#[must_use]
pub fn text_ceiling(length: u64) -> u64 {
    length.saturating_add(MARGIN)
}

fn choices(value: Option<Value>) -> Option<u64> {
    match value {
        None | Some(Value::Null) => Some(1),
        Some(value) => {
            value.as_number().filter(|n| n.is_int()).and_then(|n| n.as_u64()).filter(|n| *n > 0)
        }
    }
}

/// Measure a text or embeddings request. `text` is the client's body and `call` the estimate that
/// the translator made of it. `None` for operations that are priced in other units.
#[must_use]
pub fn measure(text: &JsonText, call: &Call) -> Option<Extent> {
    let op = call.op;
    let length = text.bytes().len() as u64;
    if let (Operation::Embeddings, Some((UnitKind::Tokens, tokens))) = (op, call.units) {
        // Eight times the estimate is at least one token per byte in every script.
        let most = tokens.saturating_mul(8).saturating_add(PLAUSIBLE_MARGIN).min(MOST_TOKENS);
        return Some(Extent {
            input: length,
            images: Some(0),
            images_estimated: 0,
            choices: Some(1),
            surcharge: None,
            cache: None,
            most_input: most,
            most_output: most,
        });
    }
    if !matches!(
        op,
        Operation::Chat | Operation::Messages | Operation::Responses | Operation::Compact
    ) {
        return None;
    }
    let mut found = Found::default();
    let raw = text.bytes();
    // Most requests name no time for their cache marks. Then a mark anywhere tells enough.
    let escaped = memmem::find(raw, b"\\u00").is_some();
    let marked = memmem::find(raw, b"\"cache_control\"").is_some();
    let timed = escaped
        || (marked && memmem::find(raw, b"\"ttl\"").is_some())
        || memmem::find(raw, b"\"prompt_cache_breakpoint\"").is_some();
    found.cache = (marked && !timed).then_some(CacheLife::Short);
    for (name, span) in text.members() {
        let source = raw.get(span.clone()).unwrap_or_default();
        match name {
            "messages" | "input" => {
                let quick = only_text_kinds(source);
                if quick && !timed {
                    continue;
                }
                let Some(value) = text.value_at(span) else { continue };
                if !quick {
                    match name {
                        "input" => found.input(op, &value),
                        _ => found.messages(op, &value),
                    }
                }
                if timed {
                    found.cache_marks(&value);
                }
            }
            "tools" => {
                let Some(value) = text.value_at(span) else { continue };
                match &value {
                    Value::Array(tools) => tools.iter().for_each(|tool| found.tool(op, tool)),
                    Value::Null => {}
                    _ => found.charge(Surcharge::Tool),
                }
                if timed {
                    found.cache_marks(&value);
                }
            }
            "system" if timed => {
                let Some(value) = text.value_at(span) else { continue };
                found.cache_marks(&value);
            }
            // Long texts that no rule looks into.
            "system" | "instructions" | "metadata" | "client_metadata" => {}
            _ => {
                let Some(value) = text.value_at(span) else { continue };
                found.option(op, name, &value);
            }
        }
    }
    let model = &*call.upstream_model;
    found.outside |= SEARCHING.iter().any(|word| model.contains(word));
    let Family(family) = call.family;
    let images =
        if found.images == 0 { Some(0) } else { billed_image_tokens(family, model, &found.dims) };
    let each = if family == "anthropic" { CLAUDE_IMAGE_TOKENS } else { IMAGE_ESTIMATE };
    let plausible = |tokens: u64| {
        let most = tokens.saturating_mul(2).saturating_add(PLAUSIBLE_MARGIN);
        if found.outside { MOST_TOKENS } else { most.min(MOST_TOKENS) }
    };
    Some(Extent {
        input: text_ceiling(length.saturating_sub(found.picture_bytes)) + found.tools,
        images,
        images_estimated: found.images as u64 * each,
        choices: choices(text.member_value("n")),
        surcharge: found.surcharge,
        cache: found.cache,
        most_input: plausible(length),
        most_output: call.requested_output.map_or(MOST_TOKENS, plausible),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use gw_types::PromptBound;

    fn seen(op: Operation, family: &'static str, body: &str) -> Extent {
        let call = Call {
            op,
            alias: "a".into(),
            family: Family(family),
            upstream_model: "claude-opus-5".into(),
            stream: false,
            prompt_tokens: 0,
            completion_tokens: 0,
            bound: PromptBound::default(),
            requested_output: None,
            full_input: None,
            units: None,
        };
        measure(&JsonText::client(body.to_owned().into()).unwrap(), &call).unwrap()
    }

    #[test]
    fn lists_are_sorted_for_the_search() {
        assert!(CHAT.is_sorted() && MESSAGES.is_sorted() && RESPONSES.is_sorted());
    }

    #[test]
    fn what_is_not_known_is_a_surcharge() {
        let why = |op, body: &str| seen(op, "openrouter", body).surcharge;
        let chat = |more: &str| {
            why(
                Operation::Chat,
                &format!(r#"{{"messages":[{{"role":"user","content":"x"}}],{more}}}"#),
            )
        };
        assert_eq!(chat(r#""max_tokens":5"#), None);
        assert_eq!(chat(r#""tools":[{"type":"openrouter:web_search"}]"#), Some(Surcharge::Tool));
        assert_eq!(chat(r#""tools":[{"type":"golden_new"}]"#), Some(Surcharge::Tool));
        assert_eq!(chat(r#""tools":{"a":1}"#), Some(Surcharge::Tool));
        assert_eq!(chat(r#""plugins":[{"id":"web"}]"#), Some(Surcharge::Option));
        assert_eq!(chat(r#""golden_new":1"#), Some(Surcharge::Option));
        assert_eq!(chat(r#""golden_new":null"#), None);
        assert_eq!(chat(r#""prompt_cache_retention":"24h""#), Some(Surcharge::Option));
        assert_eq!(chat(r#""service_tier":"golden_new""#), Some(Surcharge::Tier));
        let messages = |content: &str| {
            let body = format!(r#"{{"messages":[{{"role":"user","content":[{content}]}}]}}"#);
            why(Operation::Messages, &body)
        };
        assert_eq!(messages(r#"{"type":"text","text":"x"}"#), None);
        assert_eq!(messages(r#"{"type":"golden_new"}"#), Some(Surcharge::Content));
        // The same behind an escape.
        assert_eq!(messages(r#"{"\u0074ype":"golden_new"}"#), Some(Surcharge::Content));
        let tool = |kind: &str| {
            why(Operation::Messages, &format!(r#"{{"messages":[],"tools":[{{"type":"{kind}"}}]}}"#))
        };
        assert_eq!(tool("bash_20250124"), None);
        assert_eq!(tool("bash_hosted"), Some(Surcharge::Tool));
        assert_eq!(tool("web_search_20250305"), Some(Surcharge::Search));
    }

    #[test]
    fn the_longest_cache_time_counts_wherever_it_is() {
        let life = |body: &str| seen(Operation::Messages, "anthropic", body).cache;
        let body = |mark: &str| {
            format!(
                r#"{{"system":[{{"type":"text","text":"a",{mark}}}],"messages":[{{"role":"user","content":[{{"type":"text","text":"b"}}]}}]}}"#
            )
        };
        assert_eq!(life(&body(r#""x":1"#)), None);
        assert_eq!(life(&body(r#""cache_control":{"type":"ephemeral"}"#)), Some(CacheLife::Short));
        assert_eq!(
            life(&body(r#""cache_control":{"type":"ephemeral","ttl":"5m"}"#)),
            Some(CacheLife::Short)
        );
        for long in [
            r#""cache_control":{"type":"ephemeral","ttl":"1h"}"#,
            r#""cache\u005fcontrol":{"ttl":"1h"}"#,
        ] {
            assert_eq!(life(&body(long)), Some(CacheLife::Long));
        }
        // OpenAI's marks, for the whole request or on one part.
        let openai = |body: &str| seen(Operation::Responses, "openai", body);
        for (ttl, wanted) in [("30m", CacheLife::Short), ("12h", CacheLife::Long)] {
            let whole = format!(r#"{{"input":"é","prompt_cache_options":{{"ttl":"{ttl}"}}}}"#);
            let part = format!(
                r#"{{"input":[{{"role":"user","content":[{{"type":"input_text","text":"\\u00e9","prompt_cache_breakpoint":{{"mode":"explicit","ttl":"{ttl}"}}}}]}}]}}"#
            );
            for body in [whole, part] {
                let extent = openai(&body);
                assert_eq!((extent.cache, extent.surcharge), (Some(wanted), None), "{body}");
            }
        }
        assert_eq!(openai(r#"{"input":"caf\u00e9 12h prompt_cache_options"}"#).cache, None);
        // Quoted in a text it is no mark.
        assert_eq!(life(&body(r#""y":"\"cache_control\"""#)), None);
    }

    #[test]
    fn a_search_never_hides_another_surcharge() {
        let search = [
            (Operation::Messages, r#""tools":[{"type":"web_search_20250305"}]"#),
            (Operation::Responses, r#""tools":[{"type":"web_search"}]"#),
        ];
        for (op, plain) in search {
            let messages = op == Operation::Messages;
            let kind = if messages { "web_search_20250305" } else { "web_search" };
            let body = |members: &str| format!("{{{members}}}");
            assert_eq!(seen(op, "openai", &body(plain)).surcharge, Some(Surcharge::Search));
            // Every tool and option that costs more, before and after the search.
            let tools =
                ["code_execution_20250825", "web_fetch_20250910", "mcp", "file_search", "x"];
            for tool in tools {
                for (a, b) in [(kind, tool), (tool, kind)] {
                    let two = format!(r#""tools":[{{"type":"{a}"}},{{"type":"{b}"}}]"#);
                    let why = seen(op, "openai", &body(&two)).surcharge;
                    assert_eq!(why, Some(Surcharge::Tool), "{two}");
                }
            }
            let content = if messages {
                r#""messages":[{"role":"user","content":[{"type":"golden_new"}]}]"#
            } else {
                r#""input":[{"type":"golden_new"}]"#
            };
            let options = [
                (r#""service_tier":"priority""#, Surcharge::Tier),
                (r#""golden_new":1"#, Surcharge::Option),
                (content, Surcharge::Content),
            ];
            for (option, wanted) in options {
                for two in [format!("{plain},{option}"), format!("{option},{plain}")] {
                    let why = seen(op, "openai", &body(&two)).surcharge;
                    assert_eq!(why, Some(wanted), "{two}");
                }
            }
        }
        // The tools that Codex adds to its input count the same.
        for (a, b) in [("web_search", "mcp"), ("mcp", "web_search")] {
            let body = format!(
                r#"{{"input":[{{"type":"additional_tools","tools":[{{"type":"{a}"}}]}}],"tools":[{{"type":"{b}"}}]}}"#
            );
            assert_eq!(
                seen(Operation::Responses, "openai", &body).surcharge,
                Some(Surcharge::Tool)
            );
        }
    }

    /// Examples and limits from OpenAI's guide on images and vision.
    #[test]
    fn a_low_detail_never_makes_an_image_cheaper_to_hold() {
        let size = [Some((1792, 1792))];
        for model in ["gpt-5.4", "gpt-4.1-mini", "gpt-4.1-nano", "gpt-9-unknown"] {
            assert!(billed_image_tokens("openai", model, &size).unwrap() >= 5081);
            assert_eq!(billed_image_tokens("openai", model, &[None]), Some(73_800));
        }
        for (family, model) in [("azure", "deploy"), ("openrouter", "openai/gpt-4.1-nano")] {
            assert_eq!(billed_image_tokens(family, model, &size), Some(73_800));
        }
        let body = r#"{"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://a/b","detail":"low"}}]}]}"#;
        let text = JsonText::client(body.to_owned().into()).unwrap();
        let mut found = Found::default();
        found.messages(Operation::Chat, &text.member_value("messages").unwrap());
        assert_eq!((found.images, found.dims), (1, vec![None]));
    }

    #[test]
    fn a_shape_like_an_image_outside_content_is_text() {
        let data = "A".repeat(4000);
        let image = format!(r#"{{"type":"image","source":{{"type":"base64","data":"{data}"}}}}"#);
        let real = format!(r#"{{"messages":[{{"role":"user","content":[{image}]}}]}}"#);
        let fake = format!(
            r#"{{"messages":[{{"role":"user","content":[{{"type":"tool_use","input":{image}}}]}}]}}"#
        );
        let (real, fake) = (
            seen(Operation::Messages, "anthropic", &real),
            seen(Operation::Messages, "anthropic", &fake),
        );
        assert_eq!(real.images, Some(4784));
        assert!(real.input < 2000);
        assert_eq!(fake.images, Some(0));
        assert!(fake.input > 5000);
    }
}
