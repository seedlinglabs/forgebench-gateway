//! AWS Bedrock Converse with a bearer key.

use crate::bedrock_stream::Converse;
use crate::node::{Kind, Mode, Node, Text, parse, parse_reply, quote, sum};
use crate::reply::{completed, completion_id, finish, now, push_joined, reported_error};
use crate::request::{Chat, ok, open};
use crate::text::secrets;
use bytes::Bytes;
use gw_types::{
    ApiRequest, AuthStyle, Body, BufferedReply, Destination, Family, GatewayError, Outbound,
    Prepared, ReplyHead, ReplyReader, Secret, StreamStage, Target, Translator,
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const FIELDS: [&str; 12] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "n",
    "temperature",
    "top_p",
    "stop",
    "max_tokens",
    "max_completion_tokens",
    "tools",
    "tool_choice",
];

/// Chat for `bedrock/MODEL`.
#[derive(Clone, Copy, Debug, Default)]
pub struct BedrockChat;

impl Translator for BedrockChat {
    fn supports(&self, model: &str) -> bool {
        crate::is_model_id(model)
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let chat = open(req, target)?;
        let refused =
            || GatewayError::unsupported("Invalid or unsupported Bedrock Converse request");
        let url = url(target, chat.stream).ok_or_else(refused)?;
        let (body, names) = encode(&chat, &req.alias).ok_or_else(refused)?;
        let accept =
            if chat.stream { "application/vnd.amazon.eventstream" } else { "application/json" };
        // Bedrock has no usage switch, so the stream translator applies it.
        let usage = chat.body.get("stream_options").and_then(|o| o.get("include_usage"));
        let reader = Reader {
            alias: req.alias.clone(),
            family: target.family,
            names,
            secrets: secrets(target),
            include_usage: usage.and_then(Node::as_bool).unwrap_or(true),
        };
        Ok(Prepared {
            out: Outbound {
                url,
                headers: vec![
                    ("content-type", "application/json".into()),
                    ("accept", accept.into()),
                ],
                auth: AuthStyle::Bearer,
                body: Body::Owned(body.into()),
            },
            call: chat.call(req, target)?,
            reply: Box::new(reader),
        })
    }

    fn chat_options(&self, _model: &str) -> &'static [&'static str] {
        &[
            "max_completion_tokens",
            "max_tokens",
            "stop",
            "stream",
            "stream_options",
            "temperature",
            "tool_choice",
            "tools",
            "top_p",
        ]
    }
}

fn url(target: &Target, stream: bool) -> Option<String> {
    let Destination::Bedrock { region } = &target.destination else { return None };
    ok(is_region(region))?;
    let model = target.model.as_str();
    ok(model.len() <= 2048 && model.starts_with(|c: char| c.is_ascii_alphanumeric()))?;
    ok(model.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b)))?;
    let key = target.key.expose();
    ok(!key.is_empty())?;
    ok(key.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=_.-".contains(&b)))?;
    // The colon is the only character left that a path segment escapes.
    let model = model.replace(':', "%3A");
    let method = if stream { "converse-stream" } else { "converse" };
    Some(format!("https://bedrock-runtime.{region}.amazonaws.com/model/{model}/{method}"))
}

/// `[a-z]{2}(-gov)?-[a-z]{1,20}-[1-9]`
fn is_region(region: &str) -> bool {
    let lower = |s: &str| s.bytes().all(|b| b.is_ascii_lowercase());
    let check = || {
        let (area, rest) = region.split_once('-')?;
        let rest = rest.strip_prefix("gov-").unwrap_or(rest);
        let (place, number) = rest.split_once('-')?;
        ok(area.len() == 2 && lower(area))?;
        ok((1..=20).contains(&place.len()) && lower(place))?;
        ok(matches!(number.as_bytes(), [b'1'..=b'9']))
    };
    check().is_some()
}

/// A name or call ID: 1 to 64 letters, digits, `_` or `-`.
pub(crate) fn identifier<'a>(node: &Node<'a>) -> Option<Cow<'a, str>> {
    let text = node.text()?.decode();
    let good = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    ok((1..=64).contains(&text.len()) && text.bytes().all(good))?;
    Some(text)
}

/// Appends array elements with commas between them.
struct List {
    empty: bool,
}

impl List {
    fn open(out: &mut String) -> Self {
        out.push('[');
        Self { empty: true }
    }

    fn next(&mut self, out: &mut String) {
        if !std::mem::take(&mut self.empty) {
            out.push(',');
        }
    }
}

/// Text only, and none of it blank.
fn push_text(content: &Node<'_>, list: &mut List, out: &mut String) -> Option<()> {
    let mut push = |text: Text<'_>| {
        ok(!text.is_blank())?;
        list.next(out);
        out.push_str("{\"text\":");
        push_joined(&[text], out);
        out.push('}');
        Some(())
    };
    if let Some(text) = content.text() {
        return push(text);
    }
    let parts = content.items()?;
    ok(!parts.is_empty())?;
    for part in parts {
        ok(part.has_exactly(&["type", "text"]) && part.get("type")?.is("text"))?;
        push(part.get("text")?.text()?)?;
    }
    Some(())
}

/// The provider's body, and the names of the declared tools.
fn encode(chat: &Chat<'_>, alias: &str) -> Option<(String, HashSet<String>)> {
    let body = &chat.body;
    ok(body.has_only(&FIELDS))?;
    if let Some(options) = body.get("stream_options") {
        ok(chat.stream && options.has_only(&["include_usage"]))?;
        ok(options.get("include_usage").is_none_or(|v| v.as_bool().is_some()))?;
    }
    ok(!Text::plain(alias).is_blank())?;
    ok(body.get("n").is_none_or(|n| n.count() == Some("1")))?;
    let tools = body.get("tools");
    ok(tools.is_some() || !body.has("tool_choice"))?;

    let mut out = String::with_capacity(chat.source().len() + 256);
    let mut system = String::new();
    out.push_str("{\"messages\":");
    history(chat.messages(), tools.is_some(), &mut out, &mut system)?;
    if !system.is_empty() {
        out.push_str(",\"system\":");
        out.push_str(&system);
        out.push(']');
    }
    let mut names = HashSet::new();
    if let Some(tools) = tools {
        out.push_str(",\"toolConfig\":");
        names = tool_config(tools, body.get("tool_choice"), &mut out)?;
    }
    out.push_str(",\"inferenceConfig\":");
    inference(body, &mut out)?;
    out.push('}');
    Some((out, names))
}

fn history(
    messages: &[Node<'_>],
    has_tools: bool,
    out: &mut String,
    system: &mut String,
) -> Option<()> {
    let mut list = List::open(out);
    // Calls without a result yet, by ID, with the name of their function.
    let mut pending = HashMap::new();
    // The content of an open user message with tool results.
    let mut results: Option<List> = None;
    let mut instructions = None;
    for message in messages {
        let role = message.get("role")?;
        let content = message.get("content");
        if role.is("tool") {
            ok(message.has_only(&["role", "content", "tool_call_id", "name"]))?;
            let id = message.get("tool_call_id")?.text()?;
            let name: Cow<'_, str> = pending.remove(&id.decode())?;
            ok(message.get("name").is_none_or(|n| n.is(&name)))?;
            let results = results.get_or_insert_with(|| {
                list.next(out);
                out.push_str("{\"role\":\"user\",\"content\":");
                List::open(out)
            });
            results.next(out);
            out.push_str("{\"toolResult\":{\"toolUseId\":");
            push_joined(&[id], out);
            out.push_str(",\"content\":");
            push_text(content?, &mut List::open(out), out)?;
            out.push_str("]}}");
            continue;
        }
        ok(pending.is_empty())?;
        if results.take().is_some() {
            out.push_str("]}");
        }
        if role.is("system") {
            ok(list.empty && message.has_exactly(&["role", "content"]))?;
            let list = instructions.get_or_insert_with(|| List::open(system));
            push_text(content?, list, system)?;
            continue;
        }
        let assistant = role.is("assistant");
        ok(role.is("user") || (assistant && !list.empty))?;
        list.next(out);
        out.push_str(if assistant {
            "{\"role\":\"assistant\",\"content\":"
        } else {
            "{\"role\":\"user\",\"content\":"
        });
        let mut blocks = List::open(out);
        if let Some(calls) = message.get("tool_calls") {
            ok(has_tools && assistant)?;
            ok(message.has_only(&["role", "content", "tool_calls"]))?;
            if let Some(content) = content.filter(|c| !c.is_null() && !c.is("")) {
                push_text(content, &mut blocks, out)?;
            }
            let calls = calls.items()?;
            ok(!calls.is_empty())?;
            for call in calls {
                blocks.next(out);
                push_call(call, &mut pending, out)?;
            }
        } else {
            ok(message.has_exactly(&["role", "content"]))?;
            push_text(content?, &mut blocks, out)?;
        }
        out.push_str("]}");
    }
    ok(!list.empty && pending.is_empty())?;
    out.push_str(if results.is_some() { "]}]" } else { "]" });
    Some(())
}

fn push_call<'a>(
    call: &Node<'a>,
    pending: &mut HashMap<Cow<'a, str>, Cow<'a, str>>,
    out: &mut String,
) -> Option<()> {
    ok(call.has_exactly(&["id", "type", "function"]) && call.get("type")?.is("function"))?;
    let id = identifier(call.get("id")?)?;
    ok(!pending.contains_key(&id))?;
    let function = call.get("function")?;
    ok(function.has_exactly(&["name", "arguments"]))?;
    let arguments = function.get("arguments")?.text()?.decode();
    // An unusual value in here can't be sent on.
    let arguments = parse(&arguments, Mode::Lenient).ok().filter(|a| !a.odd)?;
    arguments.members()?;
    let name = identifier(function.get("name")?)?;
    // Identifiers need no escape.
    out.push_str(&format!("{{\"toolUse\":{{\"toolUseId\":\"{id}\",\"name\":\"{name}\",\"input\":"));
    arguments.write(out);
    out.push_str("}}");
    pending.insert(id, name);
    Some(())
}

fn tool_config(
    tools: &Node<'_>,
    choice: Option<&Node<'_>>,
    out: &mut String,
) -> Option<HashSet<String>> {
    let tools = tools.items()?;
    ok(!tools.is_empty())?;
    let mut names = HashSet::new();
    out.push_str("{\"tools\":");
    let mut list = List::open(out);
    for tool in tools {
        ok(tool.has_exactly(&["type", "function"]) && tool.get("type")?.is("function"))?;
        let function = tool.get("function")?;
        ok(function.has_only(&["name", "description", "parameters"]))?;
        let name = identifier(function.get("name")?)?;
        list.next(out);
        out.push_str(&format!("{{\"toolSpec\":{{\"name\":\"{name}\",\"description\":"));
        match function.get("description") {
            Some(text) => {
                let text = text.text()?;
                ok(!text.is_blank())?;
                push_joined(&[text], out);
            }
            None => quote(&name, out),
        }
        out.push_str(",\"inputSchema\":{\"json\":");
        push_schema(function.get("parameters"), out)?;
        out.push_str("}}}");
        ok(names.insert(name.into_owned()))?;
    }
    out.push(']');
    match choice {
        None => {}
        Some(choice) if choice.is("auto") => out.push_str(",\"toolChoice\":{\"auto\":{}}"),
        Some(choice) if choice.is("required") => out.push_str(",\"toolChoice\":{\"any\":{}}"),
        Some(choice) => {
            ok(choice.has_exactly(&["type", "function"]) && choice.get("type")?.is("function"))?;
            let function = choice.get("function")?;
            ok(function.has_exactly(&["name"]))?;
            let name = function.get("name")?.text()?.decode();
            ok(names.contains(&*name))?;
            out.push_str(&format!(",\"toolChoice\":{{\"tool\":{{\"name\":\"{name}\"}}}}"));
        }
    }
    out.push('}');
    Some(names)
}

/// Bedrock requires an object schema even for a function with no arguments.
fn push_schema(schema: Option<&Node<'_>>, out: &mut String) -> Option<()> {
    let members = schema.map_or(Some(&[][..]), Node::members)?;
    ok(members.is_empty() || schema?.get("type")?.is("object"))?;
    // These two come first, with the client's values if it has any.
    let mut separator = '{';
    for (name, default) in [("properties", "{}"), ("required", "[]")] {
        out.push(std::mem::replace(&mut separator, ','));
        quote(name, out);
        out.push(':');
        match schema.and_then(|s| s.get(name)) {
            Some(value) => value.write(out),
            None => out.push_str(default),
        }
    }
    if members.is_empty() {
        out.push_str(",\"type\":\"object\"");
    }
    for (key, value) in members {
        if !key.is("properties") && !key.is("required") {
            out.push(',');
            push_joined(&[*key], out);
            out.push(':');
            value.write(out);
        }
    }
    out.push('}');
    Some(())
}

fn inference(body: &Node<'_>, out: &mut String) -> Option<()> {
    let mut separator = '{';
    let mut push = |name: &str, value: &Node<'_>| {
        out.push(separator);
        separator = ',';
        quote(name, out);
        out.push(':');
        value.write(out);
    };
    for (source, target) in [("temperature", "temperature"), ("top_p", "topP")] {
        if let Some(value) = body.get(source) {
            ok((0.0..=1.0).contains(&value.number()?))?;
            push(target, value);
        }
    }
    ok(!(body.has("max_tokens") && body.has("max_completion_tokens")))?;
    if let Some(limit) = body.get("max_tokens").or_else(|| body.get("max_completion_tokens")) {
        ok(limit.is_positive())?;
        push("maxTokens", limit);
    }
    if let Some(stop) = body.get("stop") {
        push("stopSequences", &stop_list(stop, 4)?);
    }
    out.push_str(if separator == '{' { "{}" } else { "}" });
    Some(())
}

/// One stop text or a list of them, none empty.
pub(crate) fn stop_list<'a>(stop: &Node<'a>, most: usize) -> Option<Node<'a>> {
    if matches!(stop.kind, Kind::Str(_)) {
        return stop_list(&Node::array(vec![stop.clone()]), most);
    }
    let items = stop.items()?;
    ok((1..=most).contains(&items.len()))?;
    ok(items.iter().all(|item| item.text().is_some_and(|text| !text.is_empty())))?;
    Some(stop.clone())
}

/// The finish reason a client sees.
pub(crate) fn finish_reason(reason: &Node<'_>) -> Option<&'static str> {
    Some(match &*reason.text()?.decode() {
        "end_turn" | "stop_sequence" => "stop",
        "max_tokens" => "length",
        "tool_use" => "tool_calls",
        "content_filtered" | "guardrail_intervened" => "content_filter",
        _ => return None,
    })
}

/// Check Bedrock's counters and write them in the client's format.
pub(crate) fn usage(data: &Node<'_>) -> Option<String> {
    let input = data.get("inputTokens")?.count()?;
    let output = data.get("outputTokens")?.count()?;
    let count = |name| data.get(name).map(|v| v.count().ok_or(())).transpose().ok();
    let read = count("cacheReadInputTokens")?;
    // The details split the write count. They never add to it.
    let mut by_ttl: Vec<(Cow<'_, str>, &str)> = Vec::new();
    let mut subtotal = String::from("0");
    let details = data.get("cacheDetails");
    for item in details.map_or(Some(&[][..]), Node::items)? {
        let (ttl, count) = (item.get("ttl")?.text()?, item.get("inputTokens")?.count()?);
        let ttl = ttl.decode();
        ok(!ttl.is_empty() && by_ttl.iter().all(|(seen, _)| *seen != ttl))?;
        subtotal = sum(&subtotal, count);
        by_ttl.push((ttl, count));
    }
    let write = count("cacheWriteInputTokens")?;
    ok(by_ttl.is_empty() || write.is_none_or(|write| write == subtotal))?;
    let write_count = write.unwrap_or(&subtotal);
    let prompt = sum(&sum(input, read.unwrap_or("0")), write_count);
    let total = sum(&prompt, output);
    ok(count("totalTokens")?.is_none_or(|reported| reported == total))?;

    // A client can tell a counter that wasn't reported from a zero.
    let mut known = Vec::new();
    if let Some(read) = read {
        known.push(format!("\"cached_tokens\":{read}"));
    }
    if write.is_some() || details.is_some() {
        known.push(format!("\"cache_creation_tokens\":{write_count}"));
    }
    if let Some((_, hour)) = by_ttl.iter().find(|(ttl, _)| ttl == "1h") {
        known.push(format!(
            "\"cache_creation_token_details\":{{\"ephemeral_1h_input_tokens\":{hour}}}"
        ));
    }
    let details = if known.is_empty() {
        String::new()
    } else {
        format!(",\"prompt_tokens_details\":{{{}}}", known.join(","))
    };
    Some(format!(
        "{{\"prompt_tokens\":{prompt},\"completion_tokens\":{output},\"total_tokens\":{total}{details}}}"
    ))
}

struct Reader {
    alias: Arc<str>,
    family: Family,
    names: HashSet<String>,
    secrets: Vec<Secret>,
    include_usage: bool,
}

impl ReplyReader for Reader {
    fn buffered(
        self: Box<Self>,
        _head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        const INVALID: &str = "Invalid Bedrock Converse response";
        let rejected = || GatewayError::reply_rejected(INVALID);
        let data = parse_reply(&body).map_err(|_| rejected())?;
        reported_error(&data, INVALID)?;
        let (choice, usage, odd) = self.decode(&data).ok_or_else(rejected)?;
        let mut out = format!("{{\"id\":\"{}\",\"created\":{},\"model\":", completion_id(), now());
        quote(&self.alias, &mut out);
        out.push_str(",\"object\":\"chat.completion\",\"usage\":");
        out.push_str(&usage);
        out.push_str(",\"choices\":[");
        out.push_str(&choice);
        out.push_str("]}");
        let usage = parse(&usage, Mode::Trusted).ok();
        finish(out, odd, completed(self.family, usage.as_ref()))
    }

    fn stream(self: Box<Self>, _head: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(Converse::new(
            &self.alias,
            self.family,
            self.names,
            self.secrets,
            self.include_usage,
        ))
    }
}

impl Reader {
    /// The only choice, the usage, and whether no JSON text can carry the answer.
    fn decode(&self, data: &Node<'_>) -> Option<(String, String, bool)> {
        let reason = finish_reason(data.get("stopReason")?)?;
        let message = data.get("output")?.get("message")?;
        ok(!data.has("error") && message.get("role")?.is("assistant"))?;
        let parts = message.get("content")?.items()?;
        ok(!parts.is_empty())?;
        let (mut texts, mut calls) = (Vec::new(), String::new());
        let mut seen = HashSet::new();
        for part in parts {
            if part.has_exactly(&["text"]) {
                texts.push(part.get("text")?.text()?);
                continue;
            }
            ok(part.has_exactly(&["toolUse"]))?;
            let call = part.get("toolUse")?;
            let name = identifier(call.get("name")?)?;
            ok(self.names.contains(&*name))?;
            let id = identifier(call.get("toolUseId")?)?;
            let input = call.get("input")?;
            input.members()?;
            // Here a surrogate becomes an escape inside a string, which is fine.
            ok(is_finite(input))?;
            let mut arguments = String::new();
            input.dumps(&mut arguments);
            calls.push_str(if calls.is_empty() { "" } else { "," });
            calls.push_str(&format!(
                "{{\"id\":\"{id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":"
            ));
            quote(&arguments, &mut calls);
            calls.push_str("}}");
            ok(seen.insert(id))?;
        }
        ok(calls.is_empty() == (reason != "tool_calls"))?;
        let mut out = format!(
            "{{\"index\":0,\"finish_reason\":\"{reason}\",\"message\":{{\"role\":\"assistant\",\"content\":"
        );
        if texts.is_empty() {
            out.push_str("null");
        } else {
            push_joined(&texts, &mut out);
        }
        if !calls.is_empty() {
            out.push_str(&format!(",\"tool_calls\":[{calls}]"));
        }
        out.push_str("}}");
        Some((out, usage(data.get("usage")?)?, texts.iter().any(|text| text.lone())))
    }
}

/// No NaN, no infinity and no float that overflows.
fn is_finite(node: &Node<'_>) -> bool {
    match &node.kind {
        _ if !node.odd => true,
        Kind::Float | Kind::Special => false,
        Kind::Arr(items) => items.iter().all(is_finite),
        Kind::Obj(members) => members.iter().all(|(_, value)| is_finite(value)),
        _ => true,
    }
}
