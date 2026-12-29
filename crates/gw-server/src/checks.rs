//! Requests that the gateway or an alias's provider can't serve, refused before anything is held.
//!
//! Python: `standalone_request_checks.py`, `standalone_chat_policy.py` and the header rules of
//! `providers/resource_request.py`.

use gw_policy_config::ToolConfig;
use gw_policy_rules::request_tools;
use gw_types::{ApiRequest, GatewayError, HttpRequest, JsonText, Operation, Target, Value};
use memchr::memmem;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Destinations, credentials, limits and retries come only from the operator.
const ROUTING: [&str; 37] = [
    "api_key",
    "api_base",
    "resource",
    "region",
    "project",
    "location",
    "azure_endpoint",
    "aws_region_name",
    "vertex_project",
    "vertex_location",
    "base_url",
    "extra_headers",
    "models",
    "route",
    "deployment",
    "deployment_id",
    "routing_tag",
    "team_deployment_tags",
    "deployments",
    "strategy",
    "weight",
    "max_parallel_requests",
    "rpm",
    "tpm",
    "key_env",
    "cooldown_seconds",
    "allowed_fails",
    "retry_on_429",
    "disable_fallbacks",
    "num_retries",
    "max_retries",
    "max_attempts",
    "timeout",
    "request_timeout",
    "request_timeout_s",
    "stream_idle_timeout_s",
    "stream_idle_timeout",
];

/// The headers of one request as text, and whether it has a query.
pub(crate) struct Sent<'a> {
    pub headers: &'a [(String, String)],
    pub query: bool,
}

impl<'a> Sent<'a> {
    pub fn all(&self, name: &str) -> Vec<&'a str> {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| &**v)
            .collect()
    }

    pub fn has(&self, name: &str) -> bool {
        self.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name))
    }

    /// A repeat of an earlier send, or a request to remember this one.
    fn asks_for_replay(&self) -> bool {
        self.has("idempotency-key") || !matches!(*self.all("x-stainless-retry-count"), [] | ["0"])
    }
}

/// Header values as Latin-1 text, without the credentials.
pub(crate) fn text_headers(req: &HttpRequest) -> Vec<(String, String)> {
    let secret = ["authorization", "x-api-key", "x-goog-api-key"];
    req.headers
        .iter()
        .filter(|(name, _)| !secret.iter().any(|s| name.eq_ignore_ascii_case(s)))
        .map(|(name, value)| (name.clone(), value.iter().map(|b| char::from(*b)).collect()))
        .collect()
}

/// Every top-level name of a body, whatever its format.
pub(crate) fn names(req: &ApiRequest) -> Vec<&str> {
    match &req.upload {
        None => req.text.members().map(|(name, _)| name).collect(),
        Some(upload) => upload
            .fields
            .iter()
            .map(|(name, _)| &**name)
            .chain(upload.files.iter().map(|file| &*file.name))
            .collect(),
    }
}

/// Refuse body fields that would override operator configuration. `teams` if clients have teams,
/// `limits` if each client is limited or metered: callers then can't name their own identity.
pub(crate) fn operator_fields(
    names: &[&str],
    teams: bool,
    limits: bool,
) -> Result<(), GatewayError> {
    let has = |name: &str| names.contains(&name);
    if teams && (has("team_id") || has("client_id")) {
        return Err(GatewayError::request("Team membership is configured by the gateway"));
    }
    if limits && has("client_id") {
        return Err(GatewayError::request("Client identity is configured by the gateway"));
    }
    if names.iter().any(|name| ROUTING.contains(name)) {
        return Err(GatewayError::request("Routing is configured by the gateway operator"));
    }
    Ok(())
}

const FORBIDDEN: [&str; 24] = [
    "openai-organization",
    "openai-project",
    "openai-beta",
    "openai-api-key",
    "x-openai-api-key",
    "x-model",
    "x-provider",
    "x-route",
    "x-deployment",
    "x-client-id",
    "x-team-id",
    "extra-headers",
    "x-extra-headers",
    "x-forgebench-application",
    "x-forgebench-device-id",
    "x-forgebench-harness",
    "x-forgebench-fallback-models",
    "x-forgebench-fallbacks",
    "x-forgebench-funding",
    "x-forgebench-gateway-key",
    "x-forgebench-model",
    "x-forgebench-profile",
    "x-forgebench-project",
    "x-forgebench-provider-key",
];
const FORBIDDEN_PREFIXES: [&str; 4] = ["openai-", "x-openai-", "x-forgebench-", "x-litellm-"];

fn canonical(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

/// Input counting and compaction take no query, no overrides and one plain credential.
fn only_plain_headers(req: &HttpRequest) -> bool {
    if req.query.as_deref().is_some_and(|query| !query.is_empty()) {
        return false;
    }
    let mut credential = false;
    for (raw, value) in &req.headers {
        let name = canonical(raw);
        if FORBIDDEN.contains(&&*name)
            || FORBIDDEN_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
            || name.contains("idempotency")
        {
            return false;
        }
        if name == "authorization" || name == "x-api-key" {
            // An ASGI server hands header names over in lower case.
            if credential || name != raw.to_ascii_lowercase() || value.contains(&b',') {
                return false;
            }
            credential = true;
        }
    }
    true
}

/// The header rules of `/v1/responses/input_tokens` and `/v1/responses/compact`.
pub(crate) fn responses_headers(op: Operation, req: &HttpRequest) -> Result<(), GatewayError> {
    let name = match op {
        Operation::Compact => "compaction",
        Operation::InputTokens => "input token count",
        _ => return Ok(()),
    };
    if !only_plain_headers(req) {
        return Err(GatewayError::request(format!("Unsupported {name} headers or query")));
    }
    let mut counts = req.headers.iter().filter(|(n, _)| canonical(n) == "x-stainless-retry-count");
    let first = match (counts.next(), counts.next()) {
        (None, _) => true,
        (Some((_, value)), None) => value.as_ref() == b"0",
        _ => false,
    };
    if op == Operation::Compact && !first {
        return Err(GatewayError::request(
            "Compaction does not support retries. An earlier attempt may have been charged",
        ));
    }
    Ok(())
}

/// Family rules that hold before replay, because a stored reply never reaches the translator.
/// `pooled` if the alias selects from several deployments, `unversioned` if the path had no `/v1`.
pub(crate) fn supported(
    op: Operation,
    sent: &Sent<'_>,
    body: &JsonText,
    target: &Target,
    pooled: bool,
    unversioned: bool,
) -> Result<(), GatewayError> {
    let refuse = |text: &str| Err(GatewayError::request(text));
    let kept = || body.member_value("store") != Some(Value::Bool(false));
    let only = |wanted: Operation| {
        if op != wanted || unversioned { refuse("Unsupported provider operation") } else { Ok(()) }
    };
    match target.family.0 {
        "anthropic_compatible" => {
            only(Operation::Messages)?;
            gw_prov_messages::require_customer_messages(sent.headers, sent.query)
        }
        "openai_compatible_responses" => {
            only(Operation::Responses)?;
            if sent.query || kept() {
                return refuse("Customer Responses requires store=false and no query");
            }
            if sent.asks_for_replay() {
                return refuse("Customer Responses does not support replay");
            }
            Ok(())
        }
        "azure" if op == Operation::Responses => {
            if kept() {
                refuse("Azure Responses requires store=false")
            } else if pooled || !target.replicas.is_empty() {
                refuse("Azure Responses requires a single Azure deployment")
            } else if sent.query {
                refuse("Azure Responses does not accept query parameters")
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

/// Python truth.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64() != 0.0,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(members) => !members.is_empty(),
    }
}

/// The tools the reply may call, or `None` if the alias is unrestricted.
///
/// `converted` if `request` is the Chat form of a Messages request. `route` is what the client
/// called, and `None` for a Google route.
pub(crate) fn offered(
    tools: &ToolConfig,
    route: Option<Operation>,
    sent: &Sent<'_>,
    request: &ApiRequest,
    family: &str,
    converted: bool,
) -> Result<Option<Arc<BTreeSet<String>>>, GatewayError> {
    let alias = &*request.alias;
    let Some(allowed) = tools.allowed.get(alias) else { return Ok(None) };
    if matches!(route, Some(Operation::Messages | Operation::CountTokens))
        && tools.checked_messages.contains(alias)
    {
        gw_prov_messages::require_plain_messages("checked Messages", sent.headers, sent.query)?;
        let names = gw_prov_messages::request_tools(&request.text, allowed)?;
        return Ok(Some(Arc::new(names)));
    }
    if route == Some(Operation::Responses) && family == "openai" {
        let names = gw_prov_messages::responses_request_tools(&request.text, allowed)?;
        return Ok(Some(Arc::new(names)));
    }
    if !converted {
        let stream = request.text.member_value("stream").unwrap_or(Value::Bool(false));
        let checked = stream == Value::Bool(true) && tools.checked_chat_streams.contains(alias);
        if route != Some(Operation::Chat) || (stream != Value::Bool(false) && !checked) {
            return Err(GatewayError::permission("Tool permissions require buffered Chat"));
        }
        let one = |n: &Value| match n {
            Value::Null | Value::Bool(true) => true,
            Value::Number(number) => number.as_f64() == 1.0,
            _ => false,
        };
        let member = |name: &str| request.text.member_value(name);
        if (checked || family == "openai_compatible")
            && (!member("n").as_ref().is_none_or(one)
                || member("logprobs").as_ref().is_some_and(truthy))
        {
            // A log probability entry can repeat withheld arguments.
            return Err(GatewayError::request("Checked Chat requires one choice and no logprobs"));
        }
    }
    match request_tools(&request.text.value(), allowed) {
        Ok(names) => Ok(Some(Arc::new(names))),
        Err(_) => Err(GatewayError::permission("Tool request not permitted")),
    }
}

/// Remove `source` and `trace_id`. They must not affect replay or reach a provider.
pub(crate) fn without_correlation(text: JsonText) -> Result<JsonText, GatewayError> {
    let fields = ["source", "trace_id"];
    for field in fields {
        match text.member_value(field) {
            None | Some(Value::Null | Value::String(_)) => {}
            Some(_) => {
                return Err(GatewayError::request(format!("Expected a string for {field}")));
            }
        }
    }
    if fields.iter().all(|field| text.member(field).is_none()) {
        return Ok(text);
    }
    rebuilt(&text, |name, raw| (!fields.contains(&name)).then(|| raw.to_vec()))
}

/// The same object with some members changed or left out.
pub(crate) fn rebuilt(
    text: &JsonText,
    change: impl Fn(&str, &[u8]) -> Option<Vec<u8>>,
) -> Result<JsonText, GatewayError> {
    let failed = || GatewayError::request("Expected valid JSON");
    let mut out = vec![b'{'];
    for (name, span) in text.members() {
        let Some(value) = change(name, text.bytes().get(span).unwrap_or_default()) else {
            continue;
        };
        if out.len() > 1 {
            out.push(b',');
        }
        let quoted = gw_types::py_dumps(&name.into(), gw_types::PyStyle::Compact);
        out.extend_from_slice(quoted.map_err(|_| failed())?.as_bytes());
        out.push(b':');
        out.extend_from_slice(&value);
    }
    out.push(b'}');
    JsonText::client(out.into()).map_err(|_| failed())
}

/// Signed Gemini turns, made fit for another provider. `None` if there is nothing to change.
pub(crate) fn portable(text: &JsonText, family: &str) -> Result<Option<JsonText>, GatewayError> {
    if !matches!(family, "openai" | "azure" | "anthropic" | "mistral") {
        return Ok(None);
    }
    let Some(raw) = text.member("messages").and_then(|span| text.bytes().get(span)) else {
        return Ok(None);
    };
    // Every rule needs one of the gateway's own fields.
    let marks: [&[u8]; 3] = [b"provider_specific_fields", b"__thought__", b"thinking_blocks"];
    let mut found = marks.iter().any(|mark| memmem::find(raw, mark).is_some());
    // An escaped ASCII letter can spell one of them too.
    found = found
        || memmem::find_iter(raw, b"\\u00").any(|at| matches!(raw.get(at + 4), Some(b'2'..=b'7')));
    if !found {
        return Ok(None);
    }
    let Some(Value::Array(before)) = text.member_value("messages") else { return Ok(None) };
    let mut after = before.clone();
    let mut changed = vec![false; after.len()];
    gw_prov_openai::portable_history(&mut after, &mut changed).map_err(GatewayError::request)?;
    if after == before {
        return Ok(None);
    }
    let messages = gw_types::py_dumps(&Value::Array(after), gw_types::PyStyle::CompactUnicode)
        .map_err(|_| GatewayError::request("Expected valid JSON"))?;
    rebuilt(text, |name, raw| {
        Some(if name == "messages" { messages.clone().into_bytes() } else { raw.to_vec() })
    })
    .map(Some)
}
