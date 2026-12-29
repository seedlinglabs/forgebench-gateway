//! An alias's tool allowlist, applied to native Messages.
//!
//! A request may use only custom tools that the client runs itself. A reply may hold text,
//! thinking and calls to the functions offered for that turn. Messages sends a call's whole name
//! before its arguments, so a stream releases a call only once its name has passed, and never
//! needs to hold arguments.

use crate::checked::{Check, Checked, Refused, blocked};
use crate::json::{Kind, Node, client, compact, strict};
use bytes::Bytes;
use gw_policy_rules::types::Value as Rule;
use gw_types::text::is_blank;
use gw_types::{GatewayError, StreamStage};
use gw_wire::sse::SseFrame;
use std::collections::{BTreeSet, HashSet};

/// Everything else is refused. Fields such as `mcp_servers`, `container` and
/// `context_management` start work on Anthropic's servers that no list of names can describe.
const REQUEST: [&str; 17] = [
    "model",
    "messages",
    "max_tokens",
    "system",
    "stream",
    "temperature",
    "top_p",
    "top_k",
    "stop_sequences",
    "metadata",
    "service_tier",
    "inference_geo",
    "cache_control",
    "output_config",
    "thinking",
    "tools",
    "tool_choice",
];
const TOOL: [&str; 10] = [
    "type",
    "name",
    "description",
    "input_schema",
    "strict",
    "cache_control",
    "eager_input_streaming",
    "input_examples",
    "allowed_callers",
    "defer_loading",
];
const REFUSAL: &str = "Messages request not permitted. This alias accepts only its listed custom \
                       tools and no server-side features";
/// The content a reply may hold.
const CONTENT: [&str; 4] = ["text", "thinking", "redacted_thinking", "tool_use"];
/// How a member of a reply is passed on.
#[derive(Clone, Copy)]
enum Keep {
    /// A string or null.
    Text,
    /// Anything but a list or an object.
    Scalar,
    /// As it is. For counters, citations and arguments, where no client looks for a call.
    Any,
    /// Only these members of an object.
    Only(Known),
    /// A content block.
    Block,
    /// A list of content blocks.
    Blocks,
    /// The delta of a content block.
    Delta,
}
use Keep::{Any, Block, Blocks, Delta, Only, Scalar, Text};

/// The members of an object that a client may see. All others are left out: a new one could hold
/// a call, and a client that ignores case would read `Name` over the checked `name`.
///
/// The same lists as Python's `providers/reply_members.py`, from Anthropic's API reference of
/// December 2026. Left out on purpose: `incomplete_content`, which can hold unfinished calls.
type Known = &'static [(&'static str, Keep)];

const MESSAGE: Known = &[
    ("id", Text),
    ("type", Text),
    ("role", Text),
    ("model", Text),
    ("content", Blocks),
    ("diagnostics", Any),
    ("stop_reason", Text),
    ("stop_sequence", Text),
    ("stop_details", Any),
    ("container", Any),
    ("usage", Any),
    ("context_management", Any),
    ("input_transformations", Any),
];
const STOP: Known =
    &[("stop_reason", Text), ("stop_sequence", Text), ("stop_details", Any), ("container", Any)];

/// The members of a content block of this kind.
fn block_members(kind: &str) -> Known {
    match kind {
        "text" => &[("type", Text), ("text", Text), ("citations", Any)],
        "thinking" => &[("type", Text), ("thinking", Text), ("signature", Text)],
        "redacted_thinking" => &[("type", Text), ("data", Text)],
        // `caller` and `toolset_name` were checked: the client runs the call.
        "tool_use" => &[
            ("type", Text),
            ("id", Text),
            ("name", Text),
            ("input", Any),
            ("caller", Any),
            ("toolset_name", Text),
        ],
        _ => &[],
    }
}

const DELTAS: [&str; 5] =
    ["text_delta", "citations_delta", "thinking_delta", "signature_delta", "input_json_delta"];

/// The members of a delta of this kind.
fn delta_members(kind: &str) -> Known {
    match kind {
        "text_delta" => &[("type", Text), ("text", Text)],
        "citations_delta" => &[("type", Text), ("citation", Any)],
        "thinking_delta" => &[("type", Text), ("thinking", Text), ("estimated_tokens", Scalar)],
        "signature_delta" => &[("type", Text), ("signature", Text)],
        "input_json_delta" => &[("type", Text), ("partial_json", Text)],
        _ => &[],
    }
}

/// The members of a stream event.
fn event_members(kind: &str) -> Known {
    match kind {
        "message_start" => &[("type", Text), ("message", Only(MESSAGE))],
        "content_block_start" => &[("type", Text), ("index", Scalar), ("content_block", Block)],
        "content_block_delta" => {
            &[("type", Text), ("index", Scalar), ("delta", Delta), ("replayed", Scalar)]
        }
        "content_block_stop" => &[("type", Text), ("index", Scalar), ("incomplete", Scalar)],
        "message_delta" => &[
            ("type", Text),
            ("delta", Only(STOP)),
            ("usage", Any),
            ("context_management", Any),
            ("input_transformations", Any),
        ],
        _ => &[("type", Text)],
    }
}

/// Write an object with its known members only, each value as the provider wrote it.
fn copy(node: &Node<'_>, known: Known, out: &mut Vec<u8>) -> Valid {
    out.push(b'{');
    let mut first = true;
    for member in node.object()? {
        let find = |(name, _): &&(&str, Keep)| *member.name == *name.as_bytes();
        let Some((name, keep)) = known.iter().find(find) else { continue };
        if !std::mem::take(&mut first) {
            out.push(b',');
        }
        out.push(b'"');
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b"\":");
        let value = &member.value;
        match keep {
            Text => {
                require(value.is_text() || matches!(value.kind, Kind::Null))?;
                out.extend_from_slice(value.raw);
            }
            Scalar => {
                require(!matches!(value.kind, Kind::Array(_) | Kind::Object(_)))?;
                out.extend_from_slice(value.raw);
            }
            Any => compact(value.raw, out),
            Delta => copy(value, delta_members(value.get("type")?.one_of(&DELTAS)?), out)?,
            Only(known) => copy(value, known, out)?,
            Block => copy_block(value, out)?,
            Blocks => {
                out.push(b'[');
                for (i, part) in value.array()?.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    copy_block(part, out)?;
                }
                out.push(b']');
            }
        }
    }
    out.push(b'}');
    Some(())
}

fn copy_block(block: &Node<'_>, out: &mut Vec<u8>) -> Valid {
    copy(block, block_members(block.get("type")?.one_of(&CONTENT)?), out)
}

const MAX_CALLS: usize = 128;
/// The most that is held back at the end of a stream.
const MAX_TERMINAL: usize = 4 * 1024 * 1024;

type Valid = Option<()>;

fn require(valid: bool) -> Valid {
    valid.then_some(())
}

fn text(value: &str) -> Rule {
    Rule::String(value.into())
}

fn object(members: Vec<(&str, Rule)>) -> Rule {
    Rule::Object(members.into_iter().map(|(name, value)| (name.into(), value)).collect())
}

/// A string for the shared rules. Anything else becomes null, which they refuse.
fn name(node: Option<&Node<'_>>) -> Rule {
    node.and_then(Node::string).map_or(Rule::Null, |name| Rule::String(name.into_owned()))
}

fn function(name: Rule) -> Rule {
    object(vec![("type", text("function")), ("function", object(vec![("name", name)]))])
}

/// Whether the client runs this call, not server-side code or a provider's toolset.
fn direct(call: &Node<'_>) -> bool {
    let caller = call.some("caller").is_none_or(|caller| {
        caller.exactly(&["type"]) && caller.get("type").is_some_and(|kind| kind.is("direct"))
    });
    caller && call.some("toolset_name").is_none()
}

fn tool(tool: &Node<'_>) -> Option<Rule> {
    let callers = |list: &Node<'_>| matches!(list.array(), Some([one]) if one.is("direct"));
    // Python's `in (None, False)` also takes a zero.
    let off =
        |flag: &Node<'_>| matches!(flag.kind, Kind::Bool(false)) || flag.number() == Some(0.0);
    require(tool.only(&TOOL))?;
    require(tool.some("type").is_none_or(|kind| kind.is("custom")))?;
    require(tool.some("allowed_callers").is_none_or(callers))?;
    require(tool.some("defer_loading").is_none_or(off))?;
    Some(function(name(tool.get("name"))))
}

fn choice(choice: &Node<'_>) -> Option<Rule> {
    require(choice.only(&["type", "name", "disable_parallel_tool_use"]))?;
    Some(match choice.get("type")?.one_of(&["tool", "auto", "any", "none"])? {
        "tool" => function(name(choice.get("name"))),
        "any" => text("required"),
        kind => text(kind),
    })
}

/// Look inside compound input, where a tool reference could otherwise hide.
fn input(block: &Node<'_>) -> Valid {
    let all = |list: Option<&[Node<'_>]>, kinds: &[&'static str]| {
        list.is_some_and(|parts| {
            parts.iter().all(|p| p.get("type").is_some_and(|k| k.one_of(kinds).is_some()))
        })
    };
    match block.get("type")?.one_of(&["text", "image", "document", "search_result"])? {
        "document" => {
            let source = block.get("source")?;
            require(source.object().is_some())?;
            let plain =
                |content: &Node<'_>| content.is_text() || all(content.array(), &["text", "image"]);
            require(source.get("content").is_none_or(plain))
        }
        "search_result" => require(all(block.get("content")?.array(), &["text"])),
        _ => Some(()),
    }
}

/// Add the Chat messages that make or answer calls. Other content has no bearing on permissions.
fn history(message: &Node<'_>, out: &mut Vec<Rule>) -> Valid {
    require(message.exactly(&["role", "content"]))?;
    let role = message.get("role")?.one_of(&["user", "assistant", "system"])?;
    let content = message.get("content")?;
    if content.is_text() {
        return Some(());
    }
    let mut calls = Vec::new();
    for block in content.array()? {
        let kind = block.get("type")?;
        match kind.one_of(&["tool_use", "tool_result", "text", "thinking", "redacted_thinking"]) {
            Some("tool_use") => {
                require(role == "assistant" && direct(block))?;
                block.get("input")?.object()?;
                let named =
                    object(vec![("name", name(block.get("name"))), ("arguments", text("{}"))]);
                calls.push(object(vec![
                    ("type", text("function")),
                    ("id", name(block.get("id"))),
                    ("function", named),
                ]));
            }
            Some("tool_result") => {
                require(role == "user" && direct(block))?;
                // A tool_reference here could load a tool that the request does not declare.
                if let Some(result) = block.some("content").filter(|result| !result.is_text()) {
                    result.array()?.iter().try_for_each(input)?;
                }
                let id = name(block.get("tool_use_id"));
                out.push(object(vec![("role", text("tool")), ("tool_call_id", id)]));
            }
            Some(_) => {}
            None => input(block)?,
        }
    }
    if !calls.is_empty() {
        out.push(object(vec![("role", text("assistant")), ("tool_calls", Rule::Array(calls))]));
    }
    Some(())
}

fn request(body: &Node<'_>, allowed: &BTreeSet<String>) -> Option<BTreeSet<String>> {
    require(body.only(&REQUEST))?;
    let messages = body.get("messages")?.array()?;
    let tools = body.get("tools").map_or(Some(&[][..]), Node::array)?;
    if let Some(system) = body.get("system").filter(|system| !system.is_text()) {
        let is_text = |part: &Node<'_>| part.get("type").is_some_and(|kind| kind.is("text"));
        require(system.array()?.iter().all(is_text))?;
    }
    require(body.get("output_config").is_none_or(|config| config.only(&["effort", "format"])))?;
    let mut turns = Vec::new();
    messages.iter().try_for_each(|message| history(message, &mut turns))?;
    let payload = object(vec![
        ("tools", Rule::Array(tools.iter().map(tool).collect::<Option<_>>()?)),
        ("messages", Rule::Array(turns)),
        ("tool_choice", body.get("tool_choice").map_or(Some(text("auto")), choice)?),
    ]);
    gw_policy_rules::request_tools(&payload, allowed).ok()
}

/// Check a Messages request or token count by the same rules as Chat. Returns the names that
/// its reply may call. Run [`require_plain_messages`](crate::require_plain_messages) first.
///
/// # Errors
/// 403. It doesn't say what was wrong, only what the alias accepts.
pub fn request_tools(
    body: &gw_types::JsonText,
    allowed: &BTreeSet<String>,
) -> Result<BTreeSet<String>, GatewayError> {
    client(body)
        .and_then(|body| request(&body, allowed))
        .ok_or_else(|| GatewayError::permission(REFUSAL))
}

/// Check one content block. Returns its kind.
fn block(
    block: &Node<'_>,
    offered: &BTreeSet<String>,
    calls: &mut HashSet<String>,
) -> Option<&'static str> {
    let kind = block.get("type")?.one_of(&CONTENT)?;
    if kind == "tool_use" {
        require(offered.contains(&*block.get("name")?.string()?) && direct(block))?;
        block.get("input")?.object()?;
        let id = block.get("id")?.string()?;
        require(!is_blank(&id) && id.chars().count() <= 1024 && calls.len() < MAX_CALLS)?;
        require(calls.insert(id.into_owned()))?;
    }
    Some(kind)
}

fn reply(body: &Node<'_>, offered: &BTreeSet<String>) -> Valid {
    require(body.get("type")?.is("message") && body.get("role")?.is("assistant"))?;
    let mut calls = HashSet::new();
    for part in body.get("content")?.array()? {
        block(part, offered, &mut calls)?;
    }
    require(!calls.is_empty() || !body.get("stop_reason").is_some_and(|r| r.is("tool_use")))
}

/// Refuse a buffered Messages reply that is malformed, or has a call or content that was not
/// offered. Returns what the client may get: the members that this check knows. Settle first: the
/// provider bills it all the same. Also for a stored reply that is about to be replayed.
///
/// # Errors
/// 502 with the code `tool_response_blocked`.
pub fn check_messages_reply(
    body: &[u8],
    offered: &BTreeSet<String>,
) -> Result<Bytes, GatewayError> {
    let checked = strict(body).and_then(|tree| {
        reply(&tree, offered)?;
        let mut out = Vec::with_capacity(body.len());
        copy(&tree, MESSAGE, &mut out)?;
        Some(out.into())
    });
    checked.ok_or_else(blocked)
}

/// Reduce a token count to its number, so that it can't carry a call or other content.
///
/// # Errors
/// 502 with the code `tool_response_blocked`.
pub fn check_count_reply(body: &[u8]) -> Result<Bytes, GatewayError> {
    let count = strict(body).and_then(|body| {
        let count = body.get("input_tokens")?;
        require(matches!(count.kind, Kind::Int) && (count.raw == b"-0" || count.raw[0] != b'-'))?;
        Some(if count.raw == b"-0" {
            "0".into()
        } else {
            String::from_utf8_lossy(count.raw).into_owned()
        })
    });
    count.map(|count| format!("{{\"input_tokens\":{count}}}").into()).ok_or_else(blocked)
}

/// Check a native Messages stream. `inner` observes usage and must come before this stage.
pub fn check_messages_stream(
    inner: Box<dyn StreamStage>,
    offered: BTreeSet<String>,
) -> Box<dyn StreamStage> {
    Box::new(Checked::new(
        inner,
        Reply {
            offered,
            calls: HashSet::new(),
            started: false,
            stopped: false,
            index: 0,
            open: None,
            stop: None,
            held: Vec::new(),
            held_events: 0,
        },
    ))
}

struct Reply {
    offered: BTreeSet<String>,
    calls: HashSet<String>,
    started: bool,
    stopped: bool,
    index: u64,
    /// The kind of the content block that is streaming.
    open: Option<&'static str>,
    /// A stop reason came. True if it was `tool_use`.
    stop: Option<bool>,
    /// The last events, until the stream has ended and its usage is settled.
    held: Vec<u8>,
    held_events: usize,
}

const EVENTS: [&str; 7] = [
    "ping",
    "message_start",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "message_delta",
    "message_stop",
];

fn sound(valid: bool) -> Result<(), Refused> {
    if valid { Ok(()) } else { Err(Refused::Broken) }
}

/// Name the event by its checked type, since SDKs go by the SSE name. Appends nothing if a known
/// member isn't of its type.
fn frame(kind: &str, event: &Node<'_>, out: &mut Vec<u8>) -> Result<(), Refused> {
    let from = out.len();
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(kind.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    if copy(event, event_members(kind), out).is_none() {
        out.truncate(from);
        return Err(Refused::Broken);
    }
    out.extend_from_slice(b"\n\n");
    Ok(())
}

impl Reply {
    /// The delta that extends the open block.
    fn extends(&self, delta: Option<&Node<'_>>) -> bool {
        let kinds: &[&'static str] = match self.open {
            Some("text") => &["text_delta", "citations_delta"],
            Some("thinking") => &["thinking_delta", "signature_delta"],
            Some("tool_use") => &["input_json_delta"],
            _ => &[],
        };
        delta.and_then(|d| d.get("type")).is_some_and(|kind| kind.one_of(kinds).is_some())
    }
}

impl Check for Reply {
    fn event(&mut self, sse: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), Refused> {
        let Some(data) = sse.data() else { return Ok(()) };
        let event = strict(&data).ok_or(Refused::Broken)?;
        let kind = event.get("type").ok_or(Refused::Broken)?;
        sound(!self.stopped && !kind.is("error"))?;
        let kind = kind.one_of(&EVENTS);
        if kind == Some("ping") {
            return frame("ping", &event, out);
        }
        if kind == Some("message_start") {
            let message = event.get("message").ok_or(Refused::Broken)?;
            let empty = message.get("content").and_then(Node::array).is_some_and(<[_]>::is_empty);
            sound(
                !self.started && empty && message.get("role").is_some_and(|r| r.is("assistant")),
            )?;
            self.started = true;
            return frame("message_start", &event, out);
        }
        sound(self.started)?;
        // Anthropic can add events, and SDKs ignore those they do not know.
        let Some(kind) = kind else { return Ok(()) };
        if matches!(kind, "message_delta" | "message_stop") {
            sound(self.open.is_none())?;
            if kind == "message_delta" {
                let delta = event.get("delta").filter(|delta| delta.object().is_some());
                let reason = delta.ok_or(Refused::Broken)?.get("stop_reason");
                if let Some(reason) = reason.filter(|reason| reason.truthy()) {
                    self.stop = Some(reason.is("tool_use"));
                }
            } else {
                sound(self.stop.is_some_and(|tool| !self.calls.is_empty() || !tool))?;
                self.stopped = true;
            }
            frame(kind, &event, &mut self.held)?;
            self.held_events += 1;
            return sound(self.held_events <= MAX_CALLS && self.held.len() <= MAX_TERMINAL);
        }
        let index = event.get("index").and_then(Node::count);
        sound(self.held.is_empty() && index == Some(self.index))?;
        match kind {
            "content_block_start" => {
                sound(self.open.is_none())?;
                let content = event.get("content_block").ok_or(Refused::Broken)?;
                let kind = block(content, &self.offered, &mut self.calls);
                self.open = Some(kind.ok_or(Refused::Blocked)?);
            }
            "content_block_delta" => sound(self.extends(event.get("delta")))?,
            _ => {
                sound(self.open.is_some())?;
                self.open = None;
                self.index += 1;
            }
        }
        frame(kind, &event, out)
    }

    fn end(&mut self, out: &mut Vec<u8>) -> Result<(), Refused> {
        sound(self.stopped)?;
        out.append(&mut self.held);
        Ok(())
    }

    fn failure(&self, error: &GatewayError, out: &mut Vec<u8>) {
        // Never message_stop. The status is already sent.
        let code = error.code.as_deref().unwrap_or_default();
        let data = format!(
            "event: error\ndata: {{\"type\":\"error\",\"error\":{{\"code\":\"{code}\",\
             \"message\":\"{}\",\"type\":\"api_error\"}}}}\n\n",
            error.message
        );
        out.extend_from_slice(data.as_bytes());
    }
}
