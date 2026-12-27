//! Shared by the comparisons with Python.
#![allow(dead_code)]

use bytes::Bytes;
use gw_prov_units::{Metering, Units};
use gw_types::{
    ApiRequest, AuthStyle, Destination, Family, JsonText, Operation, Outbound, Secret, Target,
    Translator, Value,
};
use std::time::Duration;

pub fn operation(path: &str) -> Operation {
    match path {
        "/v1/embeddings" => Operation::Embeddings,
        "/v1/rerank" => Operation::Rerank,
        "/v1/moderations" => Operation::Moderations,
        "/v1/ocr" => Operation::Ocr,
        other => panic!("{other}"),
    }
}

pub fn target(
    family: &str,
    model: &str,
    key: &str,
    setting: &dyn Fn(&str) -> Option<String>,
) -> Target {
    let get = |name: &str| setting(name).unwrap_or_default();
    let destination = match family {
        "azure" => Destination::Azure { resource: get("resource"), api_version: None },
        "vertex" => Destination::Vertex { project: get("project"), location: get("location") },
        "openai_compatible_embeddings" => Destination::Customer { host: get("host") },
        _ => Destination::Fixed,
    };
    Target {
        family: Family(family.to_owned().leak()),
        model: model.to_owned(),
        key: Secret::new(key),
        destination,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

pub fn request(path: &str, body: JsonText) -> ApiRequest {
    let alias = body.member_value("model");
    ApiRequest {
        op: operation(path),
        alias: alias.as_ref().and_then(Value::as_str).unwrap_or_default().into(),
        stream: false,
        text: body,
        upload: None,
        headers: Vec::new(),
    }
}

pub fn translator(target: &Target, path: &str, metered: bool) -> impl Translator + use<> {
    let metering = if metered { Metering::On } else { Metering::Off };
    Units::new(target.family, operation(path), metering).unwrap()
}

/// Headers as they reach the provider, sorted.
pub fn headers(out: &Outbound, key: &str) -> Vec<(String, String)> {
    let mut all: Vec<_> = out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
    all.push(match out.auth {
        AuthStyle::Bearer => ("authorization".into(), format!("Bearer {key}")),
        AuthStyle::ApiKey => ("api-key".into(), key.into()),
        AuthStyle::GoogApiKey => ("x-goog-api-key".into(), key.into()),
        other => panic!("{other:?}"),
    });
    all.sort();
    all
}

pub fn json(text: impl Into<Bytes>) -> Value {
    JsonText::client(text.into()).unwrap().value()
}

/// The same value with the same member order. Integers by digits, other numbers by double.
pub fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) if a.is_int() && b.is_int() => {
            let digits = |n: &gw_types::Number| n.as_str().replace("-0", "0");
            a == b || digits(a) == "0" && digits(b) == "0"
        }
        (Value::Number(a), Value::Number(b)) => {
            a.is_int() == b.is_int() && a.as_f64().to_bits() == b.as_f64().to_bits()
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|((n, a), (m, b))| n == m && same(a, b))
        }
        _ => a == b,
    }
}
