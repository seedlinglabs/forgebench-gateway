//! Which Chat options a model takes, for discovery. Python's `chat_parameters.py`.
//!
//! Nobody keeps a list. Each option is tried on the same code that translates requests, and is
//! reported if it changes what the provider would get.

use crate::catalog::{Provider, Rules};
use crate::request;
use bytes::Bytes;
use gw_types::{ApiRequest, JsonText, Operation};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

const TOOLS: &str = r#""tools":[{"type":"function","function":{"name":"lookup"}}]"#;

/// Names, values that aren't a default, and the options without which they mean nothing.
/// Sorted by name.
const PROBES: [(&str, &str, &str); 25] = [
    ("frequency_penalty", "0.5", ""),
    ("logit_bias", r#"{"100":-1}"#, ""),
    ("logprobs", "true", ""),
    ("max_completion_tokens", "32", ""),
    ("max_tokens", "32", ""),
    ("n", "2", ""),
    ("parallel_tool_calls", "false", TOOLS),
    ("presence_penalty", "0.5", ""),
    ("prompt_cache_key", r#""example-cache""#, ""),
    ("reasoning_effort", r#""medium""#, ""),
    ("response_format", r#"{"type":"json_object"}"#, ""),
    ("safety_identifier", r#""example-user""#, ""),
    ("seed", "7", ""),
    ("service_tier", r#""flex""#, ""),
    ("stop", r#"["END"]"#, ""),
    ("store", "true", ""),
    ("temperature", "0.5", ""),
    ("tool_choice", r#""auto""#, TOOLS),
    ("tools", r#"[{"type":"function","function":{"name":"lookup"}}]"#, ""),
    ("top_k", "16", ""),
    ("top_logprobs", "2", r#""logprobs":true"#),
    ("top_p", "0.5", ""),
    ("user", r#""example-user""#, ""),
    ("verbosity", r#""low""#, ""),
    ("web_search_options", r#"{"search_context_size":"low"}"#, ""),
];

type Options = &'static [&'static str];

/// The body for the provider, or `None` if the model refuses it.
fn sent(provider: &'static Provider, model: &str, members: &[&str]) -> Option<Bytes> {
    let mut body = r#"{"model":"m","messages":[{"role":"user","content":"Hello"}]"#.to_owned();
    for member in members.iter().filter(|m| !m.is_empty()) {
        body.push(',');
        body.push_str(member);
    }
    body.push('}');
    let request = ApiRequest {
        op: Operation::Chat,
        alias: "m".into(),
        stream: false,
        text: JsonText::client(body.into()).ok()?,
        upload: None,
        headers: Vec::new(),
    };
    Some(request::build(provider, model, &request, false).ok()?.body.to_bytes())
}

fn probe(provider: &'static Provider, model: &str) -> Option<Vec<&'static str>> {
    sent(provider, model, &[])?;
    let mut found = Vec::new();
    for (name, value, context) in PROBES {
        let member = format!("\"{name}\":{value}");
        let with = sent(provider, model, &[context, &member]);
        if with.is_some() && with != sent(provider, model, &[context]) {
            // Without its context an option can't be judged.
            if sent(provider, model, &[context]).is_some() {
                found.push(name);
            }
        }
    }
    let stream = r#""stream":true"#;
    if let Some(before) = sent(provider, model, &[stream]) {
        let options = r#""stream_options":{"include_obfuscation":false}"#;
        let with = sent(provider, model, &[stream, options]);
        found.push("stream");
        if with.is_some_and(|with| with != before) {
            found.push("stream_options");
        }
        found.sort_unstable();
    }
    Some(found)
}

/// Remembered answers. They depend on nothing but the model, never on a grant or a key.
#[derive(Default)]
struct Known {
    models: HashMap<(&'static str, String), Option<Options>>,
    lists: Vec<Options>,
}

static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
const MOST: usize = 1024;

/// `None` if the model takes no Chat at all, or if the provider relays to models that nobody
/// here knows, as OpenRouter, Vultr and the operator's own server do.
pub(crate) fn chat_options(provider: &'static Provider, model: &str) -> Option<Options> {
    if !matches!(provider.rules, Rules::OpenAi | Rules::Direct) || !crate::is_model_name(model) {
        return None;
    }
    let key = (provider.name, model.to_owned());
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let known = known.get_or_insert_default();
    if let Some(options) = known.models.get(&key) {
        return *options;
    }
    let options = probe(provider, model).map(|found| {
        // There are only a few different lists, so this memory stays small.
        known.lists.iter().copied().find(|list| **list == *found).unwrap_or_else(|| {
            let list: Options = found.leak();
            known.lists.push(list);
            list
        })
    });
    if known.models.len() < MOST {
        known.models.insert(key, options);
    }
    options
}
