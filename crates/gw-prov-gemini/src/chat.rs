//! The Chat translator: checks, address, sizing and the reader for the reply.

use crate::Host;
use crate::json::{J, Members, find, parse_checked};
use crate::reply::Reply;
use crate::request;
use gw_size::{Extra, ScanError, Sizes, scan_request, token_sizes};
use gw_types::{
    ApiRequest, AuthStyle, Body, Call, Destination, GatewayError, Operation, Outbound, Prepared,
    PromptBound, Target, Translator, Value,
};

/// SDKs may send these as null to leave them out.
const NULLABLE: [&str; 31] = [
    "audio",
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "max_completion_tokens",
    "max_tokens",
    "metadata",
    "modalities",
    "n",
    "parallel_tool_calls",
    "prediction",
    "presence_penalty",
    "prompt_cache_key",
    "prompt_cache_retention",
    "reasoning_effort",
    "response_format",
    "safety_identifier",
    "seed",
    "service_tier",
    "stop",
    "store",
    "stream",
    "stream_options",
    "temperature",
    "tool_choice",
    "tools",
    "top_logprobs",
    "top_p",
    "user",
    "verbosity",
    "web_search_options",
];

const EXPRESS_MODELS: [&str; 14] = [
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
    "gemini-2.5-pro",
    "gemini-3-flash-preview",
    "gemini-3.1-flash-lite",
    "gemini-3.1-pro-preview",
    "gemini-3.1-pro-preview-customtools",
    "gemini-3.5-flash",
    "gemini-3.5-flash-lite",
    "gemini-3.6-flash",
    "gemini-3.7-flash",
    "gemini-3.8-flash",
    "gemini-3.8-flash-cyber",
    "gemini-robotics-er-2-preview",
];

/// Whether a `vertex` model speaks Gemini's format. The family's other models are partners'.
#[must_use]
pub fn is_vertex_gemini(model: &str) -> bool {
    request::numbered(model)
}

/// Chat Completions over `generateContent`.
#[derive(Clone, Copy, Debug)]
pub struct Chat {
    host: Host,
}

impl Chat {
    /// A translator for one service.
    #[must_use]
    pub const fn new(host: Host) -> Self {
        Self { host }
    }

    fn known(self, model: &str) -> Result<(), GatewayError> {
        let (good, message) = match self.host {
            Host::Developer => (request::developer(model), "Unsupported Gemini model ID"),
            Host::Vertex => (request::numbered(model), "Unsupported Vertex Gemini model ID"),
            Host::Express => {
                (EXPRESS_MODELS.contains(&model), "Unsupported Vertex Express Gemini model")
            }
        };
        if good { Ok(()) } else { Err(GatewayError::unsupported(message)) }
    }
}

pub(crate) fn plain_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic())
}

/// `[A-Za-z0-9._~+/-]+=*`
pub(crate) fn token_key(key: &str) -> bool {
    let body = key.trim_end_matches('=');
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_alphanumeric() || b"._~+/-".contains(&b))
}

/// Host and resource prefix of a regional Vertex address.
pub(crate) fn vertex_base(destination: &Destination) -> Result<String, GatewayError> {
    let Destination::Vertex { project, location } = destination else {
        return Err(GatewayError::unsupported("Invalid Vertex project"));
    };
    let name = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = project.as_bytes();
    let good = match (bytes.first(), bytes.last()) {
        (Some(b'a'..=b'z'), Some(last)) => {
            (6..=30).contains(&bytes.len())
                && name(*last)
                && bytes.iter().all(|b| name(*b) || *b == b'-')
        }
        (Some(b'1'..=b'9'), _) => bytes.len() <= 19 && bytes.iter().all(u8::is_ascii_digit),
        _ => false,
    };
    if !good {
        return Err(GatewayError::unsupported("Invalid Vertex project"));
    }
    // [a-z]+-[a-z]+[1-9][0-9]*
    let region = || {
        let (area, rest) = location.split_once('-')?;
        let place = rest.trim_end_matches(|c: char| c.is_ascii_digit());
        let word = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_lowercase());
        let number = &rest[place.len()..];
        (word(area) && word(place) && !number.is_empty() && !number.starts_with('0')).then_some(())
    };
    if location.len() + "-aiplatform".len() > 63 || region().is_none() {
        return Err(GatewayError::unsupported("Invalid Vertex region"));
    }
    Ok(format!(
        "https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}"
    ))
}

impl Translator for Chat {
    fn supports(&self, model: &str) -> bool {
        self.known(model).is_ok()
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let refuse = GatewayError::unsupported;
        let bytes = req.text.bytes();
        let text = simdutf8::basic::from_utf8(bytes).map_err(|_| refuse("Expected JSON"))?;
        let Ok(J::Obj(mut body)) = parse_checked(text) else {
            return Err(refuse("Expected messages"));
        };
        body.retain(|(key, value)| !matches!(value, J::Null) || !NULLABLE.contains(&key.raw()));
        let messages = crate::json::find_mut(&mut body, "messages");
        let replayed = match messages {
            Some(J::Arr(messages))
                if !messages.is_empty() && messages.iter().all(|m| matches!(m, J::Obj(_))) =>
            {
                request::replay(messages)
            }
            _ => return Err(refuse("Expected messages")),
        };
        let stream = match find(&body, "stream") {
            None => false,
            Some(J::Bool(stream)) => *stream,
            Some(_) => return Err(refuse("Invalid stream option")),
        };
        let blank = |text: &str| text.trim().is_empty();
        if !matches!(find(&body, "model"), Some(J::Str(alias)) if !blank(&alias.decode())) {
            let name = if self.host == Host::Vertex { "Vertex" } else { "Gemini" };
            return Err(refuse(&format!("Expected {name} model alias")));
        }
        let call = size(req, target, &body, stream, replayed)?;

        // Python's order of checks differs by service, and so does the first message.
        let model = &*target.model;
        let key = target.key.expose();
        let base = match self.host {
            Host::Developer => String::new(),
            Host::Express => {
                self.known(model)?;
                if !plain_key(key) {
                    return Err(refuse("Invalid Gemini credential"));
                }
                "https://aiplatform.googleapis.com/v1/publishers/google".to_owned()
            }
            Host::Vertex => {
                let base = vertex_base(&target.destination)?;
                if !token_key(key) {
                    return Err(refuse("Invalid Vertex access token"));
                }
                self.known(model)?;
                format!("{base}/publishers/google")
            }
        };
        let content = request::encode(&mut body, model, stream, bytes.len()).map_err(refuse)?;
        let base = if self.host == Host::Developer {
            self.known(model)?;
            if !plain_key(key) {
                return Err(refuse("Invalid Gemini credential"));
            }
            let version = if request::modern(model) { "v1alpha" } else { "v1beta" };
            format!("https://generativelanguage.googleapis.com/{version}")
        } else {
            base
        };
        let method = if stream { "streamGenerateContent?alt=sse" } else { "generateContent" };
        let accept = if stream { "text/event-stream" } else { "application/json" };
        Ok(Prepared {
            out: Outbound {
                url: format!("{base}/models/{model}:{method}"),
                headers: vec![
                    ("content-type", "application/json".to_owned()),
                    ("accept", accept.to_owned()),
                ],
                auth: if self.host == Host::Vertex {
                    AuthStyle::Bearer
                } else {
                    AuthStyle::GoogApiKey
                },
                body: Body::Owned(content.into()),
            },
            call,
            reply: Box::new(Reply::new(&req.alias, target.key.clone())),
        })
    }

    fn chat_options(&self, model: &str) -> &'static [&'static str] {
        if self.supports(model) { request::options(model) } else { &[] }
    }
}

/// The client's output limit times the number of choices.
fn requested_output(body: &Members<'_>) -> Option<u64> {
    let (old, new) = (find(body, "max_tokens"), find(body, "max_completion_tokens"));
    if find(body, "max_output_tokens").is_some() || old.is_some() == new.is_some() {
        return None;
    }
    let limit = new.or(old)?.positive()?;
    let count = find(body, "n").map_or(Some(1), J::positive)?;
    Some(limit.saturating_mul(count))
}

/// Python sizes the client's messages, after SDK copies are gone, not the Gemini body.
fn size(
    req: &ApiRequest,
    target: &Target,
    body: &Members<'_>,
    stream: bool,
    replayed: bool,
) -> Result<Call, GatewayError> {
    let refuse = |_| GatewayError::unsupported("Cannot estimate this request");
    let scanned = if replayed {
        None
    } else {
        match scan_request(req.text.bytes(), gw_size::Api::Chat) {
            Ok(scanned) => Some(scanned.sizes),
            Err(ScanError::Invalid { .. } | ScanError::Unsupported { .. }) => None,
        }
    };
    let sizes = match scanned {
        Some(sizes) => sizes,
        None => {
            let value = J::Obj(body.clone()).to_value();
            let messages = value.get("messages").and_then(Value::as_array).unwrap_or_default();
            token_sizes(messages, &Extra::from_body(&value), &[], false).map_err(refuse)?
        }
    };
    let Sizes { prompt, completion, bound } = sizes;
    Ok(Call {
        op: Operation::Chat,
        alias: req.alias.clone(),
        family: target.family,
        upstream_model: target.model.as_str().into(),
        stream,
        prompt_tokens: prompt,
        completion_tokens: completion,
        bound: PromptBound::from(&bound),
        requested_output: requested_output(body),
        full_input: full_input(body, prompt),
        units: None,
    })
}

/// The prompt estimate plus the assistant's hidden history, which the estimate leaves out.
fn full_input(body: &Members<'_>, prompt: u64) -> Option<u64> {
    let Some(J::Arr(messages)) = find(body, "messages") else { return None };
    let mut omitted = Vec::new();
    for message in messages {
        let J::Obj(message) = message else { return None };
        if !find(message, "role").is_some_and(|role| role.is("assistant")) {
            continue;
        }
        let reasoning = find(message, "reasoning_content").filter(|text| text.truthy());
        let mut texts = vec![find(message, "refusal"), reasoning];
        if reasoning.is_none()
            && let Some(J::Arr(blocks)) = find(message, "thinking_blocks")
        {
            texts.extend(blocks.iter().filter_map(|b| b.get("thinking").ok()));
        }
        let parts: Vec<Value> = texts
            .into_iter()
            .flatten()
            .filter(|text| text.truthy())
            .map(|text| {
                Value::Object(vec![
                    ("type".into(), "text".into()),
                    ("text".into(), text.to_value()),
                ])
            })
            .collect();
        if !parts.is_empty() {
            omitted.push(Value::Object(vec![("content".into(), Value::Array(parts))]));
        }
    }
    if omitted.is_empty() {
        return Some(prompt);
    }
    let extra = token_sizes(&omitted, &Extra::default(), &[], false).ok()?;
    prompt.checked_add(extra.prompt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_places_are_checked_whole() {
        for good in ["gemini-2.5-flash", "gemini-3-x", "gemini-3.10-a_b.c-", "gemini-3.1-pro"] {
            assert!(request::numbered(good), "{good}");
        }
        for bad in [
            "gemini-2.5",
            "gemini-2.5--x",
            "gemini-3.-x",
            "gemini-3x-a",
            "gemini-3-a/b",
            "gemini-3-a\n",
        ] {
            assert!(!request::numbered(bad), "{bad}");
        }
        let base = |project: &str, location: &str| {
            let (project, location) = (project.to_owned(), location.to_owned());
            vertex_base(&Destination::Vertex { project, location }).map_err(|e| e.message)
        };
        assert!(base("my-project", "us-central1").is_ok() && base("123", "europe-west10").is_ok());
        for project in
            ["", "short", "ends-with-", "Upper-case", "0123", "a/b-cdef", &"1".repeat(20)]
        {
            assert_eq!(base(project, "us-central1"), Err("Invalid Vertex project".into()));
        }
        for location in
            ["", "global", "us-central", "us-central01", "us-central1.evil", "us1-west1"]
        {
            assert_eq!(base("my-project", location), Err("Invalid Vertex region".into()));
        }
        assert!(token_key("ya29.a-b_c~+/==") && !token_key("==") && !token_key("a=b"));
        assert!(plain_key("AIza-x!") && !plain_key("") && !plain_key("a b") && !plain_key("é"));
    }
}
