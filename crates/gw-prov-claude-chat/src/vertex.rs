//! `providers/vertex_chat.py`

use crate::anthropic::FALLBACK_LIMIT;
use crate::json::Node;
use crate::partner::{self, PartnerReply};
use crate::reply::{ClaudeReply, Context};
use crate::request::{Host, translate};
use crate::{include_usage, now, read, size};
use bytes::Bytes;
use gw_types::{
    ApiRequest, AuthStyle, Body, Clock, Destination, GatewayError, Outbound, Prepared, ReplyReader,
    Target, Translator,
};
use std::sync::Arc;

/// Claude models: name, output limit and whether they take sampling options. Names with a
/// revision after `@` take the fallback limit, as in the pinned reference.
const CLAUDE: [(&str, u64, bool); 12] = [
    ("claude-fable-5", 128_000, false),
    ("claude-fable-5-1", 128_000, false),
    ("claude-haiku-4-5", 64_000, true),
    ("claude-opus-4-5", 64_000, true),
    ("claude-opus-4-6", 128_000, true),
    ("claude-opus-4-7", 128_000, false),
    ("claude-opus-4-8", 128_000, false),
    ("claude-opus-5", 128_000, false),
    ("claude-opus-5-5", 128_000, false),
    ("claude-sonnet-4-6", 64_000, true),
    ("claude-sonnet-5", 128_000, false),
    ("claude-sonnet-5-5", 128_000, false),
];
/// Models whose only revision isn't `@default`.
const REVISIONS: [(&str, &str); 2] =
    [("claude-haiku-4-5", "20251001"), ("claude-opus-4-5", "20251101")];

const MISTRAL: [&str; 14] = [
    "codestral-2",
    "codestral-2@001",
    "codestral@2405",
    "codestral@latest",
    "mistral-large@2407",
    "mistral-large@latest",
    "mistral-medium-3",
    "mistral-medium-3@001",
    "mistral-small-2503",
    "mistral-small-2503@001",
    "mistralai/codestral-2",
    "mistralai/codestral-2@001",
    "mistralai/mistral-medium-3",
    "mistralai/mistral-medium-3@001",
];

/// What was verified for an open model: the global location, regional streams, tools.
struct Open {
    global: bool,
    stream: bool,
    tools: bool,
}

const fn open(global: bool, stream: bool, tools: bool) -> Open {
    Open { global, stream, tools }
}

const OPEN: [(&str, Open); 25] = [
    ("deepseek-ai/deepseek-r1-0528-maas", open(false, true, true)),
    ("deepseek-ai/deepseek-v3.1-maas", open(false, true, true)),
    ("deepseek-ai/deepseek-v3.2-maas", open(true, false, false)),
    ("google/gemma-4-26b-a4b-it-maas", open(true, false, false)),
    ("meta/llama-3.3-70b-instruct-maas", open(false, true, true)),
    ("meta/llama-4-maverick-17b-128e-instruct-maas", open(false, true, true)),
    ("meta/llama-4-scout-17b-16e-instruct-maas", open(false, true, true)),
    ("minimaxai/minimax-m2-maas", open(false, true, true)),
    ("moonshotai/kimi-k2-thinking-maas", open(false, true, true)),
    ("openai/gpt-oss-120b-maas", open(false, true, false)),
    ("openai/gpt-oss-20b-maas", open(false, true, false)),
    ("qwen/qwen3-235b-a22b-instruct-2507-maas", open(true, false, false)),
    ("qwen/qwen3-coder-480b-a35b-instruct-maas", open(true, false, false)),
    ("qwen/qwen3-next-80b-a3b-instruct-maas", open(true, false, false)),
    ("qwen/qwen3-next-80b-a3b-thinking-maas", open(true, false, false)),
    ("xai/grok-4.1-fast-non-reasoning", open(false, false, false)),
    ("xai/grok-4.1-fast-reasoning", open(false, false, false)),
    ("xai/grok-4.20-non-reasoning", open(false, false, false)),
    ("xai/grok-4.20-reasoning", open(false, false, false)),
    ("xai/grok-4.3", open(false, false, false)),
    ("xai/grok-4.6", open(false, false, false)),
    ("xai/grok-4.7", open(false, false, false)),
    ("zai-org/glm-4.7-maas", open(true, false, false)),
    ("zai-org/glm-5-maas", open(true, false, false)),
    ("zai-org/glm-5.2-maas", open(true, false, false)),
];

enum Kind {
    Claude {
        limit: u64,
        sampling: bool,
    },
    Mistral,
    Open(&'static Open),
    /// Gemini, or nothing that Vertex has.
    Other,
}

fn kind(model: &str) -> Kind {
    let (name, revision) = model.split_once('@').map_or((model, None), |(n, r)| (n, Some(r)));
    if let Some((_, limit, sampling)) = CLAUDE.iter().find(|(known, ..)| *known == name) {
        let known = REVISIONS.iter().find(|(known, _)| *known == name).map_or("default", |r| r.1);
        match revision {
            None => return Kind::Claude { limit: *limit, sampling: *sampling },
            Some(r) if r == known => {
                return Kind::Claude { limit: FALLBACK_LIMIT, sampling: *sampling };
            }
            Some(_) => {}
        }
    }
    if MISTRAL.contains(&model) {
        return Kind::Mistral;
    }
    OPEN.iter().find(|(known, _)| *known == model).map_or(Kind::Other, |(_, open)| Kind::Open(open))
}

/// Whether a Chat model other than Gemini may use the location `global`.
pub fn supports_global_chat(model: &str) -> bool {
    match kind(model) {
        Kind::Claude { .. } => true,
        Kind::Open(open) => open.global,
        Kind::Mistral | Kind::Other => false,
    }
}

/// `gemini-(?:2\.5|3(?:\.[0-9]+)?)-[a-zA-Z0-9][a-zA-Z0-9_.-]*`
fn is_gemini(model: &str) -> bool {
    let Some((version, name)) = model.strip_prefix("gemini-").and_then(|m| m.split_once('-'))
    else {
        return false;
    };
    let minor = version.strip_prefix("3.");
    (version == "2.5"
        || version == "3"
        || minor.is_some_and(|m| !m.is_empty() && m.bytes().all(|c| c.is_ascii_digit())))
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

/// `[a-z][a-z0-9-]{4,28}[a-z0-9]|[1-9][0-9]{0,18}`
fn is_project(project: &str) -> bool {
    let number = !project.starts_with('0')
        && (1..=19).contains(&project.len())
        && project.bytes().all(|c| c.is_ascii_digit());
    let name = (6..=30).contains(&project.len())
        && project.starts_with(|c: char| c.is_ascii_lowercase())
        && !project.ends_with('-')
        && project.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
    number || name
}

/// `[a-z]+-[a-z]+[1-9][0-9]*`, short enough for a host name.
fn is_region(location: &str) -> bool {
    let Some((area, rest)) = location.split_once('-') else { return false };
    let place = rest.trim_end_matches(|c: char| c.is_ascii_digit());
    let letters = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_lowercase());
    let digits = rest.get(place.len()..).unwrap_or_default();
    location.len() + "-aiplatform".len() <= 63
        && letters(area)
        && letters(place)
        && !digits.is_empty()
        && !digits.starts_with('0')
}

/// `[A-Za-z0-9._~+/-]+=*`
fn is_token(key: &str) -> bool {
    let start = key.trim_end_matches('=');
    !start.is_empty() && start.bytes().all(|c| c.is_ascii_alphanumeric() || b"._~+/-".contains(&c))
}

/// Everything before `/publishers` or `/endpoints`.
fn base(target: &Target) -> Result<String, GatewayError> {
    let (project, location) = match &target.destination {
        Destination::Vertex { project, location } => (project.as_str(), location.as_str()),
        _ => ("", ""),
    };
    if !is_project(project) {
        return Err(GatewayError::unsupported("Invalid Vertex project"));
    }
    let host = if location == "global" && supports_global_chat(&target.model) {
        String::new()
    } else if is_region(location) {
        format!("{location}-")
    } else {
        return Err(GatewayError::unsupported("Invalid Vertex region"));
    };
    Ok(format!(
        "https://{host}aiplatform.googleapis.com/v1/projects/{project}/locations/{location}"
    ))
}

pub(crate) fn has_no_limit(body: &Node<'_>) -> bool {
    body.get("max_tokens").is_none() && body.get("max_completion_tokens").is_none()
}

/// Chat through Vertex AI.
#[derive(Clone)]
pub struct VertexChat {
    clock: Arc<dyn Clock>,
    gemini: Option<Arc<dyn Translator>>,
}

impl VertexChat {
    /// The clock gives replies their `created` time. Requests for Gemini models go to `gemini`
    /// after the project, location and token have been checked. Without it they are refused.
    pub fn new(clock: Arc<dyn Clock>, gemini: Option<Arc<dyn Translator>>) -> Self {
        Self { clock, gemini }
    }
}

impl Translator for VertexChat {
    /// Any name that isn't blank or padded, as in Python.
    fn supports(&self, model: &str) -> bool {
        !model.is_empty() && model == model.trim()
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let refuse = |what: &str| GatewayError::unsupported(what);
        let (body, edited) = read(req)?;
        let kind = kind(&target.model);
        if let Kind::Claude { sampling: false, .. } = kind {
            let default = |t: &Node<'_>| t.number() == Some(1.0) || t.bool() == Some(true);
            if body.get("top_p").is_some() || body.get("temperature").is_some_and(|t| !default(t)) {
                return Err(refuse("Unsupported Vertex Claude sampling parameters"));
            }
        }
        let alias = body.get("model").and_then(Node::str);
        if alias.is_none_or(|alias| alias.blank()) {
            return Err(refuse("Expected Vertex model alias"));
        }
        let base = base(target)?;
        if !is_token(target.key.expose()) {
            return Err(refuse("Invalid Vertex access token"));
        }
        let stream = body.get("stream").and_then(Node::bool).unwrap_or(false);
        let method = if stream { "streamRawPredict" } else { "rawPredict" };
        let size = req.text.bytes().len();
        let context = |hide_thinking| Context {
            family: target.family,
            alias: req.alias.clone(),
            key: target.key.clone(),
            now: now(&*self.clock),
            include_usage: include_usage(&body),
            hide_thinking,
        };

        let mut added = None;
        let (url, sent, reply): (_, _, Box<dyn ReplyReader>) = match kind {
            Kind::Claude { limit, .. } => {
                let sent = translate(&body, Host::Vertex, limit, size)
                    .ok_or_else(|| refuse("Unsupported Vertex Claude request"))?;
                added = has_no_limit(&body).then_some(limit);
                let url = format!("{base}/publishers/anthropic/models/{}:{method}", target.model);
                (url, sent.body, Box::new(ClaudeReply(context(false))))
            }
            Kind::Mistral => {
                // The publisher is in the path once. Only the path names the revision.
                let name = target.model.strip_prefix("mistralai/").unwrap_or(&target.model);
                let model = name.split('@').next().unwrap_or(name);
                let rules = partner::Rules { model, tools: false, request_usage: false };
                let sent = partner::translate(body.clone(), &rules, stream, size)?;
                let url = format!("{base}/publishers/mistralai/models/{name}:{method}");
                (url, sent, Box::new(PartnerReply::new(context(true), false)))
            }
            Kind::Open(open) => {
                let global = base.ends_with("/global");
                if stream && !(if global { open.global } else { open.stream }) {
                    return Err(refuse("Unsupported Vertex partner stream"));
                }
                let rules =
                    partner::Rules { model: &target.model, tools: open.tools, request_usage: true };
                let sent = partner::translate(body.clone(), &rules, stream, size)?;
                let url = format!("{base}/endpoints/openapi/chat/completions");
                (url, sent, Box::new(PartnerReply::new(context(true), global)))
            }
            Kind::Other => {
                return match &self.gemini {
                    _ if !is_gemini(&target.model) => {
                        Err(refuse("Unsupported Vertex Gemini model ID"))
                    }
                    Some(gemini) => gemini.prepare(req, target),
                    None => Err(refuse("Unsupported provider operation")),
                };
            }
        };
        let call = size::call(req, target, &body, edited, added)?;
        let accept = if stream { "text/event-stream" } else { "application/json" };
        Ok(Prepared {
            out: Outbound {
                url,
                headers: vec![
                    ("content-type", "application/json".to_owned()),
                    ("accept", accept.to_owned()),
                ],
                auth: AuthStyle::Bearer,
                body: Body::Owned(Bytes::from(sent)),
            },
            call,
            reply,
        })
    }

    fn recover(&self, error: &GatewayError, sent: &[u8]) -> Option<Bytes> {
        self.gemini.as_ref()?.recover(error, sent)
    }

    fn chat_options(&self, model: &str) -> &'static [&'static str] {
        const ALL: &[&str] = &[
            "max_completion_tokens",
            "max_tokens",
            "parallel_tool_calls",
            "stop",
            "stream",
            "stream_options",
            "tool_choice",
            "tools",
            "temperature",
            "top_p",
        ];
        match (kind(model), &self.gemini) {
            (Kind::Claude { sampling: true, .. }, _) => ALL,
            (Kind::Claude { .. }, _) => ALL.split_at(ALL.len() - 2).0,
            (Kind::Other, Some(gemini)) if is_gemini(model) => gemini.chat_options(model),
            // Python has no list for partner models.
            _ => &[],
        }
    }
}
