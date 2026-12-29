//! An alias's tool allowlist, applied to OpenAI's Responses.
//!
//! A request may use only tools that the client runs itself: functions, custom tools, and
//! namespaces of these, declared in `tools` or in an `additional_tools` item, as Codex does. The
//! name of each must be on the list. For a tool in a namespace both names must be, so that a name
//! that is allowed on its own never opens the same name of somebody else's tools.
//!
//! A reply may hold text, reasoning and calls to the tools offered for that turn. Responses sends
//! the whole name of a call before its arguments, so a stream releases a call only once its name
//! has passed.

use crate::checked::{Check, Checked, Refused, blocked};
use crate::json::{Kind, Node, client, compact, strict};
use bytes::Bytes;
use gw_types::text::is_blank;
use gw_types::{GatewayError, StreamStage, TOOL_RESPONSE_BLOCKED};
use gw_wire::sse::SseFrame;
use std::collections::{BTreeSet, HashMap, HashSet};

const REFUSAL: &str = "Responses request not permitted. This alias accepts only its listed \
                       function and custom tools, wants both names of a tool in a namespace on \
                       the list, and takes no tools that the provider runs. Send store: false";
const MAX_CALLS: usize = 128;
/// The most that is held back at the end of a stream.
const MAX_TERMINAL: usize = 16 * 1024 * 1024;

type Valid = Option<()>;

fn require(valid: bool) -> Valid {
    valid.then_some(())
}

/// `[A-Za-z0-9_-]{1,64}`, as in the policy. So a dot or a colon can join names.
fn is_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// One tool: its kind, its namespace if it has one, and its name.
fn key(kind: &str, space: Option<&str>, name: &str) -> Option<String> {
    require(is_name(name) && space.is_none_or(is_name))?;
    Some(match space {
        Some(space) => format!("{kind}:{space}.{name}"),
        None => format!("{kind}:{name}"),
    })
}

// --- the request -----------------------------------------------------------------------------

struct Rules<'a> {
    allowed: &'a BTreeSet<String>,
    offered: BTreeSet<String>,
}

impl Rules<'_> {
    /// A function or custom tool.
    fn tool(&mut self, tool: &Node<'_>, space: Option<&str>) -> Valid {
        let kind = tool.get("type")?.one_of(&["function", "custom"])?;
        let name = tool.get("name")?.string()?;
        require(self.allowed.contains(&*name))?;
        self.offered.insert(key(kind, space, &name)?);
        Some(())
    }

    fn tools(&mut self, tools: &Node<'_>) -> Valid {
        tools.array()?.iter().try_for_each(|tool| {
            if !tool.get("type")?.is("namespace") {
                return self.tool(tool, None);
            }
            let space = tool.get("name")?.string()?;
            require(self.allowed.contains(&*space))?;
            tool.get("tools")?.array()?.iter().try_for_each(|inner| self.tool(inner, Some(&space)))
        })
    }

    /// Calls of earlier turns must be allowed too, and every result needs its call.
    fn history(&mut self, items: &[Node<'_>]) -> Valid {
        let mut pending: HashMap<String, &'static str> = HashMap::new();
        for item in items {
            let Some(kind) = item.get("type") else { continue }; // A message.
            let kind = kind.one_of(&[
                "message",
                "reasoning",
                "additional_tools",
                "function_call",
                "custom_tool_call",
                "function_call_output",
                "custom_tool_call_output",
            ])?;
            match kind {
                "additional_tools" => self.tools(item.get("tools")?)?,
                "function_call" | "custom_tool_call" => {
                    let space = item.some("namespace").map(|space| space.string());
                    let space = match space {
                        Some(space) => Some(space?),
                        None => None,
                    };
                    let name = item.get("name")?.string()?;
                    let listed = |name: &str| is_name(name) && self.allowed.contains(name);
                    require(listed(&name) && space.as_deref().is_none_or(listed))?;
                    let id = item.get("call_id")?.string()?.into_owned();
                    require(!is_blank(&id) && pending.insert(id, kind).is_none())?;
                }
                "function_call_output" | "custom_tool_call_output" => {
                    let call = pending.remove(&*item.get("call_id")?.string()?);
                    require(call == kind.strip_suffix("_output"))?;
                }
                _ => {}
            }
        }
        Some(())
    }

    /// What the reply may call.
    fn choice(self, choice: Option<&Node<'_>>) -> Option<BTreeSet<String>> {
        let Some(choice) = choice else { return Some(self.offered) };
        if choice.is_text() {
            return match choice.one_of(&["none", "auto", "required"])? {
                "none" => Some(BTreeSet::new()),
                "required" if self.offered.is_empty() => None,
                _ => Some(self.offered),
            };
        }
        let one = |tool: &Node<'_>| {
            require(tool.exactly(&["type", "name"]) && tool.get("type")?.is("function"))?;
            let name = key("function", None, &tool.get("name")?.string()?)?;
            self.offered.contains(&name).then_some(name)
        };
        if choice.get("type")?.is("function") {
            return Some(BTreeSet::from([one(choice)?]));
        }
        require(choice.exactly(&["type", "mode", "tools"]))?;
        require(choice.get("type")?.is("allowed_tools"))?;
        choice.get("tools")?.array()?.iter().map(one).collect()
    }
}

fn request(body: &Node<'_>, allowed: &BTreeSet<String>) -> Option<BTreeSet<String>> {
    // What was stored elsewhere can't be looked at.
    require(matches!(body.get("store")?.kind, Kind::Bool(false)))?;
    let elsewhere = ["previous_response_id", "conversation", "prompt"];
    require(elsewhere.iter().all(|name| body.some(name).is_none()))?;
    let mut rules = Rules { allowed, offered: BTreeSet::new() };
    if let Some(tools) = body.get("tools") {
        rules.tools(tools)?;
    }
    let input = body.get("input")?;
    if !input.is_text() {
        rules.history(input.array()?)?;
    }
    rules.choice(body.get("tool_choice"))
}

/// Check a Responses request. Returns what its reply may call, for the two checks below.
///
/// # Errors
/// 403. It doesn't say what was wrong, only what the alias accepts.
pub fn responses_request_tools(
    body: &gw_types::JsonText,
    allowed: &BTreeSet<String>,
) -> Result<BTreeSet<String>, GatewayError> {
    client(body)
        .and_then(|body| request(&body, allowed))
        .ok_or_else(|| GatewayError::permission(REFUSAL))
}

// --- what a client may see -------------------------------------------------------------------

/// How a member of a reply is passed on.
#[derive(Clone, Copy)]
enum Keep {
    /// A string or null.
    Text,
    /// Anything but a list or an object.
    Scalar,
    /// As it is. For counters, settings and annotations, where no client looks for a call.
    Any,
    Response,
    Item,
    Items,
    /// A part of a message.
    Part,
    Parts,
}
use Keep::{Any, Item, Items, Part, Parts, Response, Scalar, Text};

/// The members that a client may see. All others are left out: a new one could hold a call, and a
/// client that ignores case would read `Name` over the checked `name`. From OpenAI's API
/// description of December 2026.
type Known = &'static [(&'static str, Keep)];

const RESPONSE: Known = &[
    ("id", Text),
    ("object", Text),
    ("created_at", Scalar),
    ("completed_at", Scalar),
    ("status", Text),
    ("background", Scalar),
    ("error", Any),
    ("incomplete_details", Any),
    ("instructions", Any),
    ("max_output_tokens", Scalar),
    ("max_tool_calls", Scalar),
    ("metadata", Any),
    ("model", Text),
    ("output", Items),
    ("parallel_tool_calls", Scalar),
    ("previous_response_id", Text),
    ("prompt_cache_key", Text),
    ("prompt_cache_options", Any),
    ("prompt_cache_retention", Text),
    ("reasoning", Any),
    ("safety_identifier", Text),
    ("service_tier", Text),
    ("store", Scalar),
    ("temperature", Scalar),
    ("text", Any),
    ("tool_choice", Any),
    ("tools", Any),
    ("top_logprobs", Scalar),
    ("top_p", Scalar),
    ("truncation", Text),
    ("usage", Any),
    ("user", Text),
];

/// The output items that a reply may hold.
const ITEMS: [&str; 4] = ["message", "reasoning", "function_call", "custom_tool_call"];

fn item_members(kind: &str) -> Known {
    match kind {
        "message" => &[
            ("id", Text),
            ("type", Text),
            ("role", Text),
            ("phase", Text),
            ("status", Text),
            ("content", Parts),
        ],
        "reasoning" => &[
            ("id", Text),
            ("type", Text),
            ("status", Text),
            ("summary", Any),
            ("content", Any),
            ("encrypted_content", Text),
        ],
        // `caller` was checked: the client runs the call and gets its result.
        "function_call" => &[
            ("id", Text),
            ("type", Text),
            ("status", Text),
            ("call_id", Text),
            ("caller", Any),
            ("namespace", Text),
            ("name", Text),
            ("arguments", Text),
            ("async", Scalar),
        ],
        "custom_tool_call" => &[
            ("id", Text),
            ("type", Text),
            ("status", Text),
            ("call_id", Text),
            ("caller", Any),
            ("namespace", Text),
            ("name", Text),
            ("input", Text),
            ("async", Scalar),
        ],
        _ => &[],
    }
}

const PARTS: [&str; 4] = ["output_text", "refusal", "reasoning_text", "summary_text"];

const PART: Known =
    &[("type", Text), ("text", Text), ("refusal", Text), ("annotations", Any), ("logprobs", Any)];

/// Every stream event that is passed on, the kind of the open item that it extends, and what it
/// may hold beside the members in [`EVENT`].
const EVENTS: [(&str, &str, Known); 24] = [
    ("response.queued", "", &[("response", Response)]),
    ("response.created", "", &[("response", Response)]),
    ("response.in_progress", "", &[("response", Response)]),
    ("response.completed", "", &[("response", Response)]),
    ("response.incomplete", "", &[("response", Response)]),
    ("response.failed", "", &[("response", Response)]),
    ("response.output_item.added", "", &[("item", Item)]),
    ("response.output_item.done", "", &[("item", Item)]),
    ("response.content_part.added", "message", &[("part", Part)]),
    ("response.content_part.done", "message", &[("part", Part)]),
    ("response.output_text.delta", "message", &[("delta", Text), ("logprobs", Any)]),
    ("response.output_text.done", "message", &[("text", Text), ("logprobs", Any)]),
    (
        "response.output_text.annotation.added",
        "message",
        &[("annotation", Any), ("annotation_index", Scalar)],
    ),
    ("response.refusal.delta", "message", &[("delta", Text)]),
    ("response.refusal.done", "message", &[("refusal", Text)]),
    ("response.reasoning_summary_part.added", "reasoning", &[("part", Part)]),
    ("response.reasoning_summary_part.done", "reasoning", &[("part", Part), ("status", Text)]),
    ("response.reasoning_summary_text.delta", "reasoning", &[("delta", Text)]),
    ("response.reasoning_summary_text.done", "reasoning", &[("text", Text)]),
    ("response.reasoning_text.delta", "reasoning", &[("delta", Text)]),
    ("response.reasoning_text.done", "reasoning", &[("text", Text)]),
    ("response.function_call_arguments.delta", "function_call", &[("delta", Text)]),
    // The name is checked against the open call.
    (
        "response.function_call_arguments.done",
        "function_call",
        &[("arguments", Text), ("name", Text)],
    ),
    ("response.custom_tool_call_input.", "custom_tool_call", &[("delta", Text), ("input", Text)]),
];
const EVENT: Known = &[
    ("type", Text),
    ("sequence_number", Scalar),
    ("output_index", Scalar),
    ("content_index", Scalar),
    ("summary_index", Scalar),
    ("item_id", Text),
    ("obfuscation", Text),
];

/// Write an object with its known members only, each value as the provider wrote it.
fn copy(node: &Node<'_>, known: &[Known], out: &mut Vec<u8>) -> Valid {
    out.push(b'{');
    let mut first = true;
    for member in node.object()? {
        let find = |(name, _): &&(&str, Keep)| *member.name == *name.as_bytes();
        let Some((name, keep)) = known.iter().copied().flatten().find(find) else { continue };
        if !std::mem::take(&mut first) {
            out.push(b',');
        }
        out.push(b'"');
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b"\":");
        let value = &member.value;
        let list = |out: &mut Vec<u8>, each: fn(&Node<'_>, &mut Vec<u8>) -> Valid| {
            out.push(b'[');
            for (i, one) in value.array()?.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                each(one, out)?;
            }
            out.push(b']');
            Some(())
        };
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
            Response => copy(value, &[RESPONSE], out)?,
            Item => copy_item(value, out)?,
            Items => list(out, copy_item)?,
            Part => copy_part(value, out)?,
            Parts => list(out, copy_part)?,
        }
    }
    out.push(b'}');
    Some(())
}

fn copy_item(item: &Node<'_>, out: &mut Vec<u8>) -> Valid {
    copy(item, &[item_members(item.get("type")?.one_of(&ITEMS)?)], out)
}

fn copy_part(part: &Node<'_>, out: &mut Vec<u8>) -> Valid {
    part.get("type")?.one_of(&PARTS)?;
    copy(part, &[PART], out)
}

// --- the reply -------------------------------------------------------------------------------

/// A checked output item.
#[derive(Clone, PartialEq, Eq)]
struct Seen {
    kind: &'static str,
    /// The tool and the ID of a call.
    call: Option<(String, String)>,
}

/// Check one output item.
fn item(item: &Node<'_>, offered: &BTreeSet<String>) -> Option<Seen> {
    let kind = item.get("type")?.one_of(&ITEMS)?;
    let of = match kind {
        "function_call" => "function",
        "custom_tool_call" => "custom",
        _ => return Some(Seen { kind, call: None }),
    };
    let space = match item.some("namespace") {
        Some(space) => Some(space.string()?),
        None => None,
    };
    let tool = key(of, space.as_deref(), &item.get("name")?.string()?)?;
    let direct = item.some("caller").is_none_or(|caller| {
        caller.exactly(&["type"]) && caller.get("type").is_some_and(|kind| kind.is("direct"))
    });
    let id = item.get("call_id")?.string()?;
    require(offered.contains(&tool) && direct && !is_blank(&id) && id.chars().count() <= 1024)?;
    Some(Seen { kind, call: Some((tool, id.into_owned())) })
}

fn reply(body: &Node<'_>, offered: &BTreeSet<String>) -> Valid {
    require(body.get("object")?.is("response"))?;
    let mut calls = HashSet::new();
    for one in body.get("output")?.array()? {
        if let Some((_, id)) = item(one, offered)?.call {
            require(calls.insert(id) && calls.len() <= MAX_CALLS)?;
        }
    }
    Some(())
}

/// Refuse a complete Responses reply that is malformed, or has a call or an item that was not
/// offered. Returns the members that this check knows. Settle first: the provider bills it all
/// the same. Also for a stored reply that is about to be replayed.
///
/// # Errors
/// 502 with the code `tool_response_blocked`.
pub fn check_responses_reply(
    body: &[u8],
    offered: &BTreeSet<String>,
) -> Result<Bytes, GatewayError> {
    let checked = strict(body).and_then(|tree| {
        reply(&tree, offered)?;
        let mut out = Vec::with_capacity(body.len());
        copy(&tree, &[RESPONSE], &mut out)?;
        Some(out.into())
    });
    checked.ok_or_else(blocked)
}

/// Check a Responses stream. `inner` observes usage and must come before this stage.
pub fn check_responses_stream(
    inner: Box<dyn StreamStage>,
    offered: BTreeSet<String>,
) -> Box<dyn StreamStage> {
    let open = HashMap::new();
    let calls = HashSet::new();
    let next = 0;
    let (held, id) = (Vec::new(), String::new());
    let check = Reply { offered, started: false, id, open, next, calls, terminal: false, held };
    Box::new(Checked::new(inner, check))
}

struct Reply {
    offered: BTreeSet<String>,
    started: bool,
    /// The ID of the response, in quotes.
    id: String,
    /// The items that are streaming, by their place.
    open: HashMap<u64, Seen>,
    /// The place of the next item.
    next: u64,
    /// The IDs of all calls.
    calls: HashSet<String>,
    terminal: bool,
    /// The last event, until the stream has ended and its usage is settled.
    held: Vec<u8>,
}

fn sound(valid: bool) -> Result<(), Refused> {
    if valid { Ok(()) } else { Err(Refused::Broken) }
}

/// Name the event by its checked type, since SDKs go by the SSE name.
fn frame(kind: &str, event: &Node<'_>, known: Known, out: &mut Vec<u8>) -> Result<(), Refused> {
    let from = out.len();
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(kind.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    if copy(event, &[EVENT, known], out).is_none() {
        out.truncate(from);
        return Err(Refused::Broken);
    }
    out.extend_from_slice(b"\n\n");
    Ok(())
}

impl Check for Reply {
    fn event(&mut self, sse: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), Refused> {
        let Some(data) = sse.data() else { return Ok(()) };
        if data.trim_ascii() == b"[DONE]" {
            return Ok(());
        }
        let event = strict(&data).ok_or(Refused::Broken)?;
        let name = event.get("type").and_then(Node::string).ok_or(Refused::Broken)?;
        sound(!self.terminal && !matches!(&*name, "error" | "response.error"))?;
        // OpenAI can add events, and SDKs ignore those they do not know.
        let input = "response.custom_tool_call_input.";
        let known = EVENTS.iter().find(|(known, ..)| match *known == input {
            true => name.strip_prefix(input).is_some_and(|end| end == "delta" || end == "done"),
            false => *known == name,
        });
        let Some((_, extends, members)) = known else { return Ok(()) };
        if let Some(response) = event.get("response").filter(|_| members[0].0 == "response") {
            reply(response, &self.offered).ok_or(Refused::Blocked)?;
            if let Some(id) = response.get("id").filter(|id| id.is_text()) {
                self.id = String::from_utf8_lossy(id.raw).into_owned();
            }
            self.started = true;
            let last =
                matches!(&*name, "response.completed" | "response.incomplete" | "response.failed");
            if !last {
                return frame(&name, &event, members, out);
            }
            self.terminal = true;
            frame(&name, &event, members, &mut self.held)?;
            return sound(self.held.len() <= MAX_TERMINAL);
        }
        sound(self.started)?;
        let at = event.get("output_index").and_then(Node::count).ok_or(Refused::Broken)?;
        match &*name {
            "response.output_item.added" => {
                sound(at == self.next)?;
                let one = item(event.get("item").ok_or(Refused::Broken)?, &self.offered);
                let one = one.ok_or(Refused::Blocked)?;
                if let Some((_, id)) = &one.call {
                    sound(self.calls.insert(id.clone()) && self.calls.len() <= MAX_CALLS)?;
                }
                self.open.insert(at, one);
                self.next += 1;
            }
            "response.output_item.done" => {
                let one = item(event.get("item").ok_or(Refused::Broken)?, &self.offered);
                let one = one.ok_or(Refused::Blocked)?;
                sound(self.open.remove(&at) == Some(one))?;
            }
            _ => {
                let open = self.open.get(&at).filter(|open| open.kind == *extends);
                let open = open.ok_or(Refused::Broken)?;
                if let Some(name) = event.some("name") {
                    // It comes without its namespace.
                    let name = name.string().ok_or(Refused::Broken)?;
                    let tool = open.call.as_ref().map(|(tool, _)| &**tool).unwrap_or_default();
                    sound(tool.rsplit([':', '.']).next() == Some(&*name))?;
                }
            }
        }
        frame(&name, &event, members, out)
    }

    fn end(&mut self, out: &mut Vec<u8>) -> Result<(), Refused> {
        sound(self.terminal)?;
        out.append(&mut self.held);
        Ok(())
    }

    fn failure(&self, error: &GatewayError, out: &mut Vec<u8>) {
        let code = error.code.as_deref().unwrap_or_default();
        let text = &error.message;
        let data = if code == TOOL_RESPONSE_BLOCKED {
            // The provider bills every try, and Codex tries a broken stream five more times. It
            // stops at a failed response with this code, one of those that OpenAI has.
            let id = if self.id.is_empty() { "null" } else { &self.id };
            format!(
                "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\
                 \"id\":{id},\"object\":\"response\",\"status\":\"failed\",\"error\":{{\
                 \"code\":\"invalid_prompt\",\"message\":\"{text} ({code})\"}},\"output\":[]}}}}\n\n"
            )
        } else {
            format!(
                "event: error\ndata: {{\"type\":\"error\",\"code\":\"{code}\",\"message\":\"{text}\",\
                 \"param\":null}}\n\n"
            )
        };
        out.extend_from_slice(data.as_bytes());
    }
}
