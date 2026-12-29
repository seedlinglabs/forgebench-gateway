//! Every translator of this build, and the rules that no single one of them can know.

use crate::ceiling;
use crate::searches;
use bytes::Bytes;
use gw_prov_gemini::Host;
use gw_prov_units::Metering;
use gw_types::{
    ApiRequest, Clock, Family, GatewayError, Operation, Prepared, Registry, Secret, Target,
    Translator,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Marks a Chat request that a Messages client wrote. It travels in [`ApiRequest::headers`], which
/// Chat translators don't read. No client header can have a name with a space.
pub(crate) const CONVERTED: &str = "gateway converted";

/// What the configuration adds to the translators.
#[derive(Clone)]
pub(crate) struct Rules {
    /// A budget, a minute limit or a gateway limit counts every call.
    pub metered: bool,
    /// Aliases of pools that limit tokens or input.
    pub limited: Arc<HashSet<String>>,
    pub max_audio_seconds: u64,
    /// By provider and model: the limit for requests that offer web search without one. Only for
    /// models whose price covers searches.
    pub searches: Arc<HashMap<(String, String), u64>>,
    /// `limit_output_tokens` by provider and upstream model.
    pub output_limits: Arc<HashMap<(String, String), u64>>,
}

impl Rules {
    fn output_limit(&self, target: &Target) -> Option<u64> {
        if self.output_limits.is_empty() {
            return None;
        }
        self.output_limits.get(&(target.family.0.to_owned(), target.model.clone())).copied()
    }
}

struct Ruled {
    plain: Arc<Registry>,
    family: Family,
    op: Operation,
    rules: Rules,
}

impl Ruled {
    fn inner(&self) -> Result<&dyn Translator, GatewayError> {
        let found = self.plain.get(self.family, self.op);
        found.ok_or_else(|| GatewayError::unsupported("Unsupported provider operation"))
    }
}

fn unsupported<T>(message: &str) -> Result<T, GatewayError> {
    Err(GatewayError::unsupported(message))
}

impl Translator for Ruled {
    fn supports(&self, model: &str) -> bool {
        self.inner().is_ok_and(|inner| inner.supports(model))
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let chat = self.op == Operation::Chat;
        if gw_prov_openai::searches_the_web(target.family, &target.model)
            && (!chat || self.rules.metered)
        {
            return unsupported("Search requires unbudgeted standalone chat");
        }
        let ordered = self.family.0 == "azure" && chat;
        if !ordered && !target.replicas.is_empty() {
            return unsupported("Ordered replicas require Azure chat");
        }
        let limited = self.rules.limited.contains(&*req.alias);
        let text = matches!(self.op, Operation::Chat | Operation::Messages | Operation::Responses);
        if limited && !text {
            return unsupported(
                "Deployment TPM and max_input_tokens support only text Chat, Messages and \
                 Responses requests",
            );
        }
        // Before anything is sized, because the provider has to get the limit that is held.
        let key = || (target.family.0.to_owned(), target.model.clone());
        let limited_searches = match self.rules.searches.get(&key()) {
            Some(limit) => searches::limited(self.op, &req.text, *limit)?,
            None => None,
        };
        let changed = limited_searches.map(|text| ApiRequest { text, ..req.clone() });
        let req = changed.as_ref().unwrap_or(req);
        let lower = self.rules.output_limit(target).and_then(|most| ceiling::lowered(req, most));
        let req = lower.as_ref().unwrap_or(req);
        let mut prepared = self.inner()?.prepare(req, target)?;
        if self.rules.metered {
            prepared.call.bound.extent = gw_size::measure(&req.text, &prepared.call);
        }
        prepared.call.bound.searches = searches::most(self.op, &req.text);
        if req.headers.iter().any(|(name, _)| name == CONVERTED) {
            gw_bridges::require_preserved(&req.text, &prepared.out.body)?;
        }
        if limited && self.op == Operation::Messages {
            let input = gw_prov_messages::deployment_input_tokens(&req.text, &prepared.call)?;
            prepared.call.full_input = Some(input);
        } else if limited && chat {
            only_text(req)?;
        }
        Ok(prepared)
    }

    fn recover(&self, error: &GatewayError, sent: &[u8]) -> Option<Bytes> {
        self.inner().ok()?.recover(error, sent)
    }

    fn secrets(&self, target: &Target) -> Vec<Secret> {
        self.inner().map_or_else(|_| vec![target.key.clone()], |inner| inner.secrets(target))
    }

    /// Without the translator nobody can tell what is private, so show nothing of the message.
    fn withhold(&self, error: GatewayError, sent: &[u8]) -> GatewayError {
        match self.inner() {
            Ok(inner) => inner.withhold(error, sent),
            Err(_) => GatewayError { message: "Upstream request failed".to_owned(), ..error },
        }
    }

    fn chat_options(&self, model: &str) -> &'static [&'static str] {
        self.inner().map_or(&[], |inner| inner.chat_options(model))
    }
}

/// A pool that limits tokens can only count text.
fn only_text(req: &ApiRequest) -> Result<(), GatewayError> {
    use gw_types::Value;
    let body = |name: &str| req.text.member_value(name).filter(|value| !value.is_null());
    let plain = |content: Option<&Value>| match content {
        None | Some(Value::Null | Value::String(_)) => true,
        Some(Value::Array(parts)) => parts.iter().all(|part| {
            part.get("type").and_then(Value::as_str) == Some("text")
                && part.get("text").and_then(Value::as_str).is_some()
        }),
        _ => false,
    };
    let modes = body("modalities");
    let text_only = modes.is_none_or(|modes| modes == Value::Array(vec!["text".into()]));
    let messages = body("messages");
    let messages = messages.as_ref().and_then(Value::as_array).unwrap_or_default();
    let fine = text_only
        && body("audio").is_none()
        && messages.iter().all(|message| {
            message.get("audio").is_none_or(Value::is_null) && plain(message.get("content"))
        });
    if fine {
        return Ok(());
    }
    unsupported(
        "Deployment TPM and max_input_tokens support only text Chat, Messages and Responses \
         requests",
    )
}

/// All pairs of [`crate::owner::TABLE`].
pub(crate) fn registry(clock: &Arc<dyn Clock>, rules: &Rules) -> Registry {
    let mut plain = Registry::new();
    let metering = if rules.metered { Metering::On } else { Metering::Off };
    let media = gw_prov_media::Settings {
        max_audio_seconds: rules.max_audio_seconds,
        metered: rules.metered,
    };
    let mut fresh = gw_prov_openai::register(&mut plain);
    fresh &= gw_prov_messages::register(&mut plain);
    fresh &= gw_prov_cloud::register(&mut plain);
    fresh &= gw_prov_units::register(&mut plain, metering);
    fresh &= gw_prov_media::register(&mut plain, media);
    fresh &= gw_prov_responses::register(&mut plain);
    let gemini: Arc<dyn Translator> = Arc::new(gw_prov_gemini::Chat::new(Host::Vertex));
    let chats: [(&'static str, Box<dyn Translator>); 4] = [
        ("gemini", Box::new(gw_prov_gemini::Chat::new(Host::Developer))),
        ("vertex_express", Box::new(gw_prov_gemini::Chat::new(Host::Express))),
        ("anthropic", Box::new(gw_prov_claude_chat::AnthropicChat::new(clock.clone()))),
        ("vertex", Box::new(gw_prov_claude_chat::VertexChat::new(clock.clone(), Some(gemini)))),
    ];
    for (family, chat) in chats {
        fresh &= plain.insert(Family(family), Operation::Chat, chat);
    }
    debug_assert!(fresh, "two crates serve the same pair");
    let (plain, mut ruled) = (Arc::new(plain), Registry::new());
    let mut families: Vec<Family> = plain.pairs().into_iter().map(|(family, _)| family).collect();
    families.dedup();
    // Also the pairs that nobody serves, so that they are refused in Python's words and order.
    let every = families.iter().flat_map(|f| Operation::ALL.map(|op| (*f, op)));
    for (family, op) in every {
        let translator = Ruled { plain: plain.clone(), family, op, rules: rules.clone() };
        let _ = ruled.insert(family, op, Box::new(translator));
    }
    ruled
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::owner::TABLE;
    use gw_types::{Destination, JsonText, SystemClock};

    #[test]
    fn the_registry_holds_exactly_the_table() {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
        let rules = Rules {
            metered: true,
            limited: Arc::default(),
            max_audio_seconds: 1,
            searches: Arc::default(),
            output_limits: Arc::default(),
        };
        let mut wanted: Vec<_> = TABLE.iter().map(|(f, op, _)| (Family(f), *op)).collect();
        wanted.sort_unstable();
        let all = registry(&clock, &rules);
        let served = |(family, op): &(Family, Operation)| {
            let refusal = "Unsupported provider operation";
            let text = JsonText::client(Bytes::from_static(b"{}")).unwrap();
            let request = ApiRequest {
                op: *op,
                alias: "a".into(),
                stream: false,
                text,
                upload: None,
                headers: Vec::new(),
            };
            let target = Target {
                family: *family,
                model: String::new(),
                key: Secret::new("k"),
                destination: Destination::Azure { resource: "r".into(), api_version: None },
                timeout: std::time::Duration::from_secs(1),
                replicas: Vec::new(),
            };
            let ruled = all.get(*family, *op).unwrap();
            // A translator that exists may refuse this target in the same words.
            ruled.supports("gpt-4o-mini")
                || ruled.prepare(&request, &target).is_ok_and(|_| true)
                || TABLE.iter().any(|(f, o, _)| f == &family.0 && o == op)
                || ruled.prepare(&request, &target).unwrap_err().message != refusal
        };
        let found: Vec<_> = all.pairs().into_iter().filter(served).collect();
        assert_eq!(found, wanted);
    }
}
