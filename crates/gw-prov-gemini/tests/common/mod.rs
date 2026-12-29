//! Shared by the golden and differential tests.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gw_golden::Case;
use gw_prov_gemini::{Chat, Embeddings, Host, is_vertex_gemini};
use gw_types::{Destination, Family, JsonText, Secret, Target, Translator, Value};
use std::time::Duration;

pub fn value(text: &[u8]) -> Option<Value> {
    JsonText::client(text.to_vec().into()).ok().map(|text| text.value())
}

fn setting<'e>(env: &'e [(String, String)], name: &str) -> Option<&'e str> {
    env.iter().find(|(key, _)| key == name).map(|(_, value)| &**value)
}

fn route(env: &[(String, String)]) -> (String, String) {
    let routes = value(setting(env, "FORGEBENCH_GATEWAY_MODELS").unwrap().as_bytes()).unwrap();
    let route = routes.get("public-alias").and_then(Value::as_str).unwrap();
    let (family, model) = route.split_once('/').unwrap();
    (family.to_owned(), model.to_owned())
}

pub fn is_gemini(env: &[(String, String)]) -> bool {
    let (_, model) = route(env);
    // Names of Gemini generations without an address are refused by us too.
    is_vertex_gemini(&model) || model.starts_with("gemini-") || model.starts_with("deep-research-")
}

pub fn make(family: &str, model: &str, key: &str, place: (&str, &str)) -> Target {
    let (project, location) = place;
    Target {
        family: Family(match family {
            "gemini" => "gemini",
            "vertex" => "vertex",
            "vertex_express" => "vertex_express",
            other => panic!("{other}"),
        }),
        model: model.to_owned(),
        key: Secret::new(key),
        destination: if family == "vertex" {
            Destination::Vertex { project: project.into(), location: location.into() }
        } else {
            Destination::Fixed
        },
        timeout: Duration::from_secs(300),
        replicas: vec![],
    }
}

pub fn translator(family: &str, embeddings: bool) -> Box<dyn Translator> {
    let host = match family {
        "gemini" => Host::Developer,
        "vertex" => Host::Vertex,
        _ => Host::Express,
    };
    if embeddings { Box::new(Embeddings::new(host).unwrap()) } else { Box::new(Chat::new(host)) }
}

pub fn target(env: &[(String, String)], embeddings: bool) -> (Target, Box<dyn Translator>) {
    let (family, model) = route(env);
    let key = ["GEMINI_API_KEY", "VERTEX_ACCESS_TOKEN", "VERTEX_EXPRESS_API_KEY"]
        .iter()
        .find_map(|name| setting(env, name))
        .unwrap();
    let place = (
        setting(env, "VERTEX_PROJECT").unwrap_or_default(),
        setting(env, "VERTEX_LOCATION").unwrap_or_default(),
    );
    (make(&family, &model, key, place), translator(&family, embeddings))
}

/// Stage 4 of a stream: the usage-only event is shown only to clients that ask for it.
pub fn hide_usage(stream: &[u8]) -> Vec<u8> {
    let text = std::str::from_utf8(stream).unwrap();
    let keep = |event: &&str| {
        let Some(event) = event.strip_prefix("data: ").and_then(|e| value(e.trim().as_bytes()))
        else {
            return true;
        };
        !(event.get("choices").and_then(Value::as_array).is_some_and(<[_]>::is_empty)
            && event.get("usage").is_some())
    };
    text.split_inclusive("\n\n").filter(keep).collect::<String>().into_bytes()
}

/// Whether a refusal in the recording came from keys, grants, budgets or prices.
pub fn failed(case: &Case) -> bool {
    // Some recorded bodies aren't JSON.
    let Some(body) = value(&case.response.body) else { return false };
    let error = body.get("error").unwrap();
    let message = error.get("message").and_then(Value::as_str).unwrap();
    error.get("type").is_some()
        || message == "Provide one positive output limit and a valid choice count"
        || ["with a budget", "A budget covers", "Set an output limit in the request"]
            .iter()
            .any(|text| message.contains(text))
}
