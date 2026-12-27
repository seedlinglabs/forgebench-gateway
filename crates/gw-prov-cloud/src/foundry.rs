//! Azure AI Foundry model inference. Text only.

use crate::azure::{Reader, check_limits, check_target, headers, is_resource, splice, written};
use crate::bedrock::stop_list;
use crate::node::{Mode, Node, parse};
use crate::request::{Chat, ok, open, with};
use gw_types::{
    ApiRequest, AuthStyle, Body, Destination, GatewayError, Outbound, Prepared, Target, Translator,
};

const FIELDS: [&str; 12] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "seed",
    "stop",
    "temperature",
    "top_p",
    "presence_penalty",
    "frequency_penalty",
];
const RANGES: [(&str, f64, f64); 4] = [
    ("temperature", 0.0, 2.0),
    ("top_p", 0.0, 1.0),
    ("presence_penalty", -2.0, 2.0),
    ("frequency_penalty", -2.0, 2.0),
];

/// Chat for `azureai/DEPLOYMENT`.
#[derive(Clone, Copy, Debug, Default)]
pub struct FoundryChat;

impl Translator for FoundryChat {
    fn supports(&self, model: &str) -> bool {
        crate::is_model_id(model)
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let chat = open(req, target)?;
        let url = match &target.destination {
            Destination::AzureAi { resource } if is_resource(resource) => format!(
                "https://{}.services.ai.azure.com/models/chat/completions?api-version=2024-05-01-preview",
                // Host names ignore case, and connections are shared by host.
                resource.to_ascii_lowercase()
            ),
            _ => return Err(GatewayError::unsupported("Invalid Foundry resource name")),
        };
        check_target(req, target, "Foundry")?;
        let body = encode(&chat, &target.model)
            .ok_or_else(|| GatewayError::unsupported("Invalid or unsupported text chat request"))?;
        Ok(Prepared {
            out: Outbound { url, headers: headers(&chat), auth: AUTH, body },
            call: chat.call(req, target)?,
            reply: Box::new(Reader::new(req, target, "Invalid chat response")),
        })
    }

    fn chat_options(&self, _model: &str) -> &'static [&'static str] {
        TEXT_OPTIONS
    }
}

/// Foundry wants `api-key: KEY`, which [`AuthStyle`] can't express yet. Requests are refused with
/// 401 until this is changed. See INTERFACE_NOTES.md.
const AUTH: AuthStyle = AuthStyle::Bearer;

/// Options of a text-only provider. `stream_options` changes nothing there.
pub(crate) const TEXT_OPTIONS: &[&str] = &[
    "frequency_penalty",
    "max_completion_tokens",
    "max_tokens",
    "presence_penalty",
    "seed",
    "stop",
    "stream",
    "temperature",
    "top_p",
];

/// Messages with only a role and a text.
pub(crate) fn is_plain_text(messages: &[Node<'_>]) -> bool {
    messages.iter().all(|message| {
        let role = message.get("role");
        message.has_exactly(&["role", "content"])
            && role.is_some_and(|r| ["system", "user", "assistant"].iter().any(|name| r.is(name)))
            && message.get("content").is_some_and(|content| content.text().is_some())
    })
}

/// Only for a stream, and only the usage switch.
pub(crate) fn check_stream_options(chat: &Chat<'_>) -> Option<()> {
    let Some(options) = chat.body.get("stream_options") else { return Some(()) };
    ok(chat.stream && options.has_only(&["include_usage"]))?;
    ok(options.get("include_usage").is_none_or(|v| v.as_bool().is_some()))
}

fn encode(chat: &Chat<'_>, model: &str) -> Option<Body> {
    let body = &chat.body;
    ok(body.has_only(&FIELDS) && is_plain_text(chat.messages()))?;
    check_stream_options(chat)?;
    for (name, low, high) in RANGES {
        if let Some(value) = body.get(name) {
            ok((low..=high).contains(&value.number()?))?;
        }
    }
    ok(body.get("seed").is_none_or(Node::is_int))?;
    if let Some(stop) = body.get("stop") {
        stop_list(stop, 4)?;
    }
    check_limits(body)?;
    // The gateway accounts for every stream, whatever the client asked for.
    const OPTIONS: &str = "{\"include_usage\":true}";
    if !chat.dropped && !chat.replayed {
        return splice(chat, model, chat.stream.then_some(OPTIONS));
    }
    let mut out = with(body, "model", Node::plain(model));
    if chat.stream {
        out = with(&out, "stream_options", parse(OPTIONS, Mode::Trusted).ok()?);
    }
    Some(Body::Owned(written(&out, chat.source().len())))
}
