//! Chat Completions for the thirteen providers that speak the OpenAI format, and for an
//! operator's own server that does.
//!
//! [`register`] adds one [`OpenAiChat`] for each provider. A request goes to the provider as the
//! client wrote it wherever that is possible: the messages are a slice of the client's body.
//! Streams are relayed event by event with the client's model name.

mod catalog;
mod closing;
mod history;
mod options;
mod plain;
mod pyjson;
mod pytext;
mod regex;
mod relay;
mod reply;
mod request;
mod tree;
mod unprintable;

pub use crate::history::portable_history;
pub use crate::relay::HideUsage;

use crate::catalog::{Provider, Rules};
use bytes::Bytes;
use gw_types::{
    ApiRequest, AuthStyle, BufferedReply, Destination, Family, GatewayError, Operation, Outbound,
    Prepared, Registry, ReplyHead, ReplyReader, Secret, StreamStage, Target, Translator,
};
use std::sync::Arc;

/// Chat with one provider.
#[derive(Clone, Copy, Debug)]
pub struct OpenAiChat {
    provider: &'static Provider,
    parse: bool,
}

impl OpenAiChat {
    /// The provider with this prefix, if it is one of [`families`].
    pub fn new(family: &str) -> Option<Self> {
        catalog::provider(family).map(|provider| Self { provider, parse: false })
    }

    /// Never take the fast path. Only for tests that compare the two.
    #[must_use]
    pub fn always_parse(self) -> Self {
        Self { parse: true, ..self }
    }

    /// Reads the reply to a request that the caller prepared itself. `alias` is the name that the
    /// client used. The caller checks for tool calls that nobody asked for.
    pub fn reader(&self, alias: &str, key: Secret) -> Box<dyn ReplyReader> {
        let family = Family(self.provider.name);
        Box::new(Reader { alias: alias.into(), family, key, tools: true })
    }

    /// Whether this request goes out without parsing its messages. For tests and benchmarks.
    pub fn is_plain(&self, req: &ApiRequest, model: &str) -> bool {
        request::build(self.provider, model, req, self.parse).is_ok_and(|built| built.plain)
    }

    /// The same as [`chat_options`](Translator::chat_options), but `None` for a model that takes
    /// no Chat and for the providers whose models aren't known: `openrouter`, `vultr` and
    /// `openai_compatible`.
    pub fn known_options(&self, model: &str) -> Option<&'static [&'static str]> {
        options::chat_options(self.provider, model)
    }
}

/// Every provider prefix of this crate.
pub fn families() -> impl Iterator<Item = Family> {
    catalog::PROVIDERS.iter().map(|provider| Family(provider.name))
}

/// Add every provider of this crate. False if one of them was already there.
#[must_use]
pub fn register(registry: &mut Registry) -> bool {
    catalog::PROVIDERS.iter().fold(true, |new, provider| {
        let chat = Box::new(OpenAiChat { provider, parse: false });
        registry.insert(Family(provider.name), Operation::Chat, chat) && new
    })
}

/// Models that may charge for each search. Python serves them only without a budget or minute
/// limit, and answers "Search requires unbudgeted standalone chat" with a 400 otherwise. The
/// translator can't see whether a call is metered, so the pipeline has to ask.
pub fn searches_the_web(family: Family, model: &str) -> bool {
    family.0 == "openai" && catalog::OPENAI_SEARCH.contains(&model)
}

/// Python: not empty and equal to `model.strip()`.
fn is_model_name(model: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| !pytext::is_space(c));
    edge(model.chars().next()) && edge(model.chars().next_back())
}

impl Translator for OpenAiChat {
    /// As in Python, providers that also serve other operations take any model name here. Their
    /// Chat models are checked for each request.
    fn supports(&self, model: &str) -> bool {
        let any = match self.provider.name {
            "mistral" | "together_ai" => true,
            "groq" => matches!(model, "whisper-large-v3" | "whisper-large-v3-turbo"),
            _ => self.provider.rules != Rules::Direct,
        };
        is_model_name(model) && (any || self.provider.models.contains(&model))
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let base = match (&target.destination, self.provider.rules) {
            (Destination::Customer { host }, Rules::Customer) => format!("https://{host}/v1"),
            (Destination::Fixed, rules) if rules != Rules::Customer => {
                self.provider.base.to_owned()
            }
            _ => return Err(GatewayError::unsupported("Unsupported provider operation")),
        };
        let built = request::build(self.provider, &target.model, req, self.parse)?;
        let reply = Reader {
            alias: req.alias.clone(),
            family: Family(self.provider.name),
            key: target.key.clone(),
            tools: built.tools,
        };
        let headers = vec![
            ("content-type", "application/json".to_owned()),
            ("accept", self.provider.accept.to_owned()),
        ];
        Ok(Prepared {
            out: Outbound {
                url: base + "/chat/completions",
                headers,
                auth: AuthStyle::Bearer,
                body: built.body,
            },
            call: built.call,
            reply: Box::new(reply),
        })
    }

    fn chat_options(&self, model: &str) -> &'static [&'static str] {
        self.known_options(model).unwrap_or_default()
    }
}

struct Reader {
    alias: Arc<str>,
    family: Family,
    key: Secret,
    tools: bool,
}

impl ReplyReader for Reader {
    fn buffered(
        self: Box<Self>,
        _head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        reply::buffered(&body, self.family, &self.alias, self.key.expose(), self.tools)
    }

    fn stream(self: Box<Self>, _head: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(relay::Relay::new(self.alias, self.key, self.family))
    }
}
