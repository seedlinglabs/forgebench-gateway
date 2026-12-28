//! From the client's request to the provider's.

use crate::compaction::{self, COULD_NOT_CONTINUE};
use crate::customer;
use crate::json::{self, encode, quoted, strip, text};
use crate::mask::Encrypted;
use crate::printable::is_printable;
use crate::reply::{Kind, Reader};
use crate::rules;
use crate::size::{self, Sized, View};
use crate::tools;
use bytes::Bytes;
use gw_types::{
    ApiRequest, AuthStyle, Body, Destination, Family, GatewayError, JsonText, Operation, Outbound,
    Prepared, Secret, Splice, Target, Translator, Value,
};

pub(crate) const OPENAI: Family = Family("openai");
pub(crate) const AZURE: Family = Family("azure");
pub(crate) const OPENROUTER: Family = Family("openrouter");
pub(crate) const XAI: Family = Family("xai");
pub(crate) const MANTLE: Family = Family("bedrock_mantle");
pub(crate) const CUSTOMER: Family = Family("openai_compatible_responses");

const OPENAI_URL: &str = "https://api.openai.com/v1/responses";
const COULD_NOT_CONVERSE: &str = "OpenAI could not continue the conversation";

/// Chat-only models that charge for each search.
const SEARCH_MODELS: [&str; 2] = ["gpt-5-search-api", "gpt-5-search-api-2025-10-14"];
const XAI_MODELS: [&str; 3] = ["grok-4.6", "grok-4.5", "grok-4.3"];
/// Unprefixed Responses entries with `use_openai_responses_path` in LiteLLM 1.105.1.
const MANTLE_MODELS: [&str; 11] = [
    "openai.gpt-5.6-sol",
    "openai.gpt-5.6-terra",
    "openai.gpt-5.6-cyber",
    "openai.gpt-daybreak-blue-5.6-sol",
    "openai.gpt-5.6-luna",
    "openai.gpt-6-astra",
    "openai.gpt-6-sol",
    "openai.gpt-6-luna",
    "openai.gpt-5.5",
    "openai.gpt-5.4",
    "openai.gpt-6.1-sol",
];

fn refuse<T>(message: &str) -> Result<T, GatewayError> {
    Err(GatewayError::unsupported(message))
}

/// The Responses routes of one provider family.
#[derive(Clone, Copy, Debug)]
pub struct Responses {
    family: Family,
    op: Operation,
}

impl Responses {
    /// `None` for a pair that has no Responses adapter.
    pub fn new(family: Family, op: Operation) -> Option<Self> {
        crate::PAIRS.contains(&(family, op)).then_some(Self { family, op })
    }

    /// Everything the provider client must mask in errors of this target: the key, and for Azure
    /// and customer endpoints the private names. Python masks them in this order.
    pub fn secrets(target: &Target) -> Vec<Secret> {
        let mut names = match &target.destination {
            Destination::Azure { resource, .. } => {
                vec![format!("{resource}.openai.azure.com"), target.model.clone(), resource.clone()]
            }
            Destination::Customer { host } => {
                let key = target.key.expose().to_owned();
                vec![key, host.to_ascii_lowercase(), target.model.clone()]
            }
            _ => Vec::new(),
        };
        // A short name can be a part of a longer one.
        names.sort_by_key(|name| std::cmp::Reverse(name.chars().count()));
        let mut secrets: Vec<Secret> = names.iter().map(|name| Secret::new(name)).collect();
        if !matches!(target.destination, Destination::Customer { .. }) {
            secrets.insert(0, target.key.clone());
        }
        secrets
    }

    /// Take the provider's message out of an HTTP error if the request carried encrypted
    /// reasoning or a compacted window, because providers quote what they can't decrypt. `sent`
    /// is the body the provider refused.
    ///
    /// **Every error of the provider client must pass through here** before it is logged or shown.
    #[must_use]
    pub fn withhold(&self, error: GatewayError, sent: &[u8]) -> GatewayError {
        if self.family != OPENAI || self.op == Operation::InputTokens {
            return error;
        }
        let input = JsonText::client(Bytes::copy_from_slice(sent))
            .ok()
            .and_then(|sent| sent.member_value("input"));
        match encrypted(input.as_ref()) {
            Some(mut encrypted) => encrypted.withhold_error(error),
            None => error,
        }
    }

    fn check(&self, req: &ApiRequest, target: &Target) -> Result<(), GatewayError> {
        if self.family == OPENAI && SEARCH_MODELS.contains(&&*target.model) {
            return refuse("Search requires unbudgeted standalone chat");
        }
        if !target.replicas.is_empty() {
            return refuse("Ordered replicas require Azure chat");
        }
        match req.text.member("stream").and_then(|span| req.text.value_at(span)) {
            None | Some(Value::Bool(false)) => Ok(()),
            Some(Value::Bool(true)) if self.op == Operation::Responses => Ok(()),
            _ => refuse("Invalid stream option"),
        }
    }

    /// Text turns for OpenAI, OpenRouter, xAI and Mantle.
    fn stateless(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let mut body = req.text.value();
        let openai = self.family == OPENAI;
        if compaction::is_continuation(&body) {
            if !openai || target.destination != Destination::Fixed {
                return refuse("Compacted windows require a single direct OpenAI target");
            }
            rules::options(&body, false)?;
            let changed = compaction::continuation(&mut body)
                .or_else(|_| refuse("Unsupported OpenAI compaction continuation"))?;
            return self.finish(
                req,
                target,
                Plan {
                    url: OPENAI_URL.into(),
                    view: View::Replay,
                    changed,
                    stateless: false,
                    rewritten: false,
                    body,
                },
            );
        }
        let mut changed = Vec::new();
        let mut rewritten = false;
        if openai {
            rewritten = tools::drop_client_metadata(&mut body)?;
            changed = rules::replay_output(&mut body, false)?;
        }
        rules::request(&body, openai, openai && target.destination == Destination::Fixed)?;
        let url = match (self.family, &target.destination) {
            (OPENAI, _) => OPENAI_URL.into(),
            (OPENROUTER, _) => "https://openrouter.ai/api/v1/responses".into(),
            (XAI, _) => "https://api.x.ai/v1/responses".into(),
            (_, Destination::Mantle { region })
                if MANTLE_MODELS.contains(&&*target.model) && is_region(region) =>
            {
                format!("https://bedrock-mantle.{region}.api.aws/openai/v1/responses")
            }
            _ => return refuse("Invalid Mantle target"),
        };
        let reasoning = rules::reasoning_payloads(body.get("input")).next().is_some();
        let view = if reasoning { View::Replay } else { View::Prompt };
        self.finish(req, target, Plan { url, view, changed, stateless: true, rewritten, body })
    }

    fn azure(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        if matches!(target.destination, Destination::Azure { api_version: None, .. }) {
            return refuse("Azure Responses requires an operator-configured v1 target");
        }
        let mut body = req.text.value();
        let changed = rules::replay_output(&mut body, true)?;
        let url = azure_url(target)?;
        if !text(&body, "model").is_some_and(is_printable) {
            return refuse("Expected Azure Responses model alias");
        }
        rules::azure(&body)?;
        rules::request(&body, false, false)?;
        self.finish(
            req,
            target,
            Plan { url, view: View::Replay, changed, stateless: true, rewritten: false, body },
        )
    }

    fn customer(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let host = customer::host(target)?;
        let body = req.text.value();
        target_is_valid(target)?;
        rules::request(&body, false, false)?;
        customer::request(&body)?;
        self.finish(
            req,
            target,
            Plan {
                url: format!("https://{host}/v1/responses"),
                view: View::Slots,
                changed: Vec::new(),
                stateless: true,
                rewritten: false,
                body,
            },
        )
    }

    fn input_tokens(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let body = req.text.value();
        rules::input_tokens(&body)?;
        self.finish(
            req,
            target,
            Plan {
                url: format!("{OPENAI_URL}/input_tokens"),
                view: View::Slots,
                changed: Vec::new(),
                stateless: false,
                rewritten: false,
                body,
            },
        )
    }

    fn compact(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        if target.destination != Destination::Fixed {
            return refuse("Compacted windows require a single direct OpenAI target");
        }
        target_is_valid(target)?;
        let mut body = req.text.value();
        let changed = compaction::request(&mut body)
            .or_else(|_| refuse("Unsupported OpenAI compaction request"))?;
        let replay = compaction::is_continuation(&body);
        self.finish(
            req,
            target,
            Plan {
                url: format!("{OPENAI_URL}/compact"),
                view: if replay { View::Replay } else { View::Slots },
                changed,
                stateless: false,
                rewritten: false,
                body,
            },
        )
    }

    fn finish(
        &self,
        req: &ApiRequest,
        target: &Target,
        plan: Plan,
    ) -> Result<Prepared, GatewayError> {
        target_is_valid(target)?;
        let input = plan.body.get("input");
        let mut opaque = compaction::payloads(input);
        if opaque.is_empty() && self.family == OPENAI {
            opaque = rules::reasoning_text(input);
        }
        let stream = plan.body.get("stream") == Some(&Value::Bool(true));
        let sized = tools::sized(&plan.body);
        let mut call = size::call(
            Sized {
                op: self.op,
                alias: req.alias.clone(),
                family: self.family,
                model: &target.model,
                stream,
                view: plan.view,
                opaque: &opaque,
            },
            sized.as_ref().unwrap_or(&plan.body),
        )?;
        call.bound.unbounded |= tools::hosted(&plan.body);
        let accept = if stream { "text/event-stream" } else { "application/json" };
        let body = splice(&req.text, target, &plan)
            .ok_or_else(|| GatewayError::unsupported("Invalid OpenAI Responses JSON"))?;
        let kind = match (self.op, self.family) {
            (Operation::Compact, _) => Kind::Compact,
            (Operation::InputTokens, _) => Kind::InputTokens,
            (_, AZURE) => Kind::Azure,
            (_, CUSTOMER) => Kind::Customer { limit: customer::limit(&plan.body) },
            _ => Kind::Plain,
        };
        Ok(Prepared {
            out: Outbound {
                url: plan.url,
                headers: vec![
                    ("content-type", "application/json".into()),
                    ("accept", accept.into()),
                ],
                auth: if self.family == AZURE { AuthStyle::ApiKey } else { AuthStyle::Bearer },
                body: Body::Spliced(body),
            },
            call,
            reply: Box::new(Reader {
                kind,
                op: self.op,
                family: self.family,
                alias: req.alias.clone(),
                key: target.key.clone(),
                secrets: Self::secrets(target),
                encrypted: if self.family == OPENAI { encrypted(input) } else { None },
            }),
        })
    }
}

/// What a checked request turns into.
struct Plan {
    url: String,
    view: View,
    /// Input items that were cleaned.
    changed: Vec<usize>,
    /// Send `store: false` even if the client left it out.
    stateless: bool,
    /// A member was taken out, so the whole body is written anew.
    rewritten: bool,
    /// The client's body with cleaned input.
    body: Value,
}

/// The payloads in a request's input. A window comes before reasoning, as in Python: a turn can't
/// hold both.
fn encrypted(input: Option<&Value>) -> Option<Encrypted> {
    let owned = |values: Vec<&str>| values.into_iter().map(str::to_owned).collect();
    let reasoning =
        || rules::reasoning_payloads(input).filter_map(|i| text(i, "encrypted_content")).collect();
    Encrypted::new(owned(compaction::payloads(input)), COULD_NOT_CONTINUE)
        .or_else(|| Encrypted::new(owned(reasoning()), COULD_NOT_CONVERSE))
}

/// The client's bytes with the model, the cleaned items and `store` replaced.
fn splice(raw: &JsonText, target: &Target, plan: &Plan) -> Option<Splice> {
    if plan.rewritten {
        let mut body = plan.body.clone();
        body.set("model", (&*target.model).into());
        if plan.stateless {
            body.set("store", Value::Bool(false));
        }
        return Some(Splice::new(encode(&body)?.into()));
    }
    let bytes = raw.bytes();
    let mut out = Splice::new(bytes.clone());
    out.replace(raw.member("model")?, quoted(&target.model).into());
    if !plan.changed.is_empty() {
        let source = std::str::from_utf8(bytes).ok()?;
        let spans = json::elements(source, raw.member("input")?)?;
        let items = plan.body.get("input").and_then(Value::as_array)?;
        for &i in &plan.changed {
            out.replace(spans.get(i)?.clone(), encode(items.get(i)?)?.into());
        }
    }
    if plan.stateless && raw.member("store").is_none() {
        let end = bytes.iter().rposition(|b| *b == b'}')?;
        out.replace(end..end, Bytes::from_static(b",\"store\":false"));
    }
    out.is_valid().then_some(out)
}

/// The key must fit into a header.
fn target_is_valid(target: &Target) -> Result<(), GatewayError> {
    let key = target.key.expose();
    if target.model.is_empty() || key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return refuse("Invalid OpenAI Responses target");
    }
    Ok(())
}

/// `[a-z]{2}(?:-[a-z]+){1,3}-[0-9]+`
fn is_region(region: &str) -> bool {
    let parts: Vec<&str> = region.split('-').collect();
    let all =
        |text: &str, class: fn(&u8) -> bool| !text.is_empty() && text.as_bytes().iter().all(class);
    match parts.as_slice() {
        [area, names @ .., number] => {
            area.len() == 2
                && all(area, u8::is_ascii_lowercase)
                && (1..=3).contains(&names.len())
                && names.iter().all(|name| all(name, u8::is_ascii_lowercase))
                && all(number, u8::is_ascii_digit)
        }
        _ => false,
    }
}

/// `[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}`
fn is_deployment(model: &str) -> bool {
    model.len() <= 64
        && model.starts_with(|c: char| c.is_ascii_alphanumeric())
        && model.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `[a-zA-Z0-9][a-zA-Z0-9-]{0,61}[a-zA-Z0-9]`
fn is_resource(name: &str) -> bool {
    (2..=63).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// `[0-9]{4}-[0-9]{2}-[0-9]{2}(?:-preview)?`
fn is_dated(version: &str) -> bool {
    let date = version.strip_suffix("-preview").unwrap_or(version).as_bytes();
    date.len() == 10
        && date.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        })
}

fn azure_url(target: &Target) -> Result<String, GatewayError> {
    let key = target.key.expose();
    if let Destination::Azure { resource, api_version: Some(version) } = &target.destination
        && is_deployment(&target.model)
        && !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_graphic())
        && !target.timeout.is_zero()
        && is_resource(resource)
    {
        // Only the v1 versions insert /v1. The version stays in the query for both.
        let v1 = matches!(&**version, "preview" | "latest" | "v1");
        if v1 || is_dated(version) {
            let path = if v1 { "/openai/v1/responses" } else { "/openai/responses" };
            return Ok(format!("https://{resource}.openai.azure.com{path}?api-version={version}"));
        }
    }
    refuse("Expected one configured Azure OpenAI Responses target")
}

impl Translator for Responses {
    fn supports(&self, model: &str) -> bool {
        !model.is_empty()
            && strip(model) == model
            && match self.family {
                AZURE => is_deployment(model),
                CUSTOMER => is_printable(model),
                MANTLE => MANTLE_MODELS.contains(&model),
                XAI => XAI_MODELS.contains(&model),
                _ => true,
            }
    }

    fn secrets(&self, target: &Target) -> Vec<Secret> {
        Self::secrets(target)
    }

    fn withhold(&self, error: GatewayError, sent: &[u8]) -> GatewayError {
        Self::withhold(self, error, sent)
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        self.check(req, target)?;
        match (self.op, self.family) {
            (Operation::Compact, _) => self.compact(req, target),
            (Operation::InputTokens, _) => self.input_tokens(req, target),
            (_, AZURE) => self.azure(req, target),
            (_, CUSTOMER) => self.customer(req, target),
            _ => self.stateless(req, target),
        }
    }
}
