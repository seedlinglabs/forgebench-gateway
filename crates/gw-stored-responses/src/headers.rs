//! Headers and queries that a managed resource refuses. Ports `resource_request.py`.

use gw_types::HttpRequest;
use std::collections::HashSet;

const RETRY_COUNT: &str = "x-stainless-retry-count";

/// Routing, funding and foreign credentials. None of them may change what a stored object is.
const FORBIDDEN: [&str; 26] = [
    "openai-organization",
    "openai-project",
    "openai-beta",
    "openai-api-key",
    "x-api-key",
    "x-openai-api-key",
    "x-model",
    "x-provider",
    "x-route",
    "x-deployment",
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
    "x-forgebench-paid-fallback-max-usd",
    "x-forgebench-provider-key",
    "x-forgebench-requested-model",
    "x-forgebench-route",
    "x-forgebench-smart-routing",
    "x-forgebench-task",
];

fn plain_name(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

/// Whether the headers and the query leave no doubt about what is asked. A create must also be
/// a first send, because its retry could be paid twice.
pub(crate) fn acceptable(request: &HttpRequest, create: bool) -> bool {
    if request.query.as_ref().is_some_and(|query| !query.is_empty()) {
        return false;
    }
    let mut seen = HashSet::new();
    for (raw, value) in &request.headers {
        let name = plain_name(raw);
        if create && name == RETRY_COUNT && (&value[..] != b"0" || seen.contains(&name)) {
            return false;
        }
        if FORBIDDEN.contains(&&*name)
            || name.starts_with("x-litellm-")
            || name.contains("idempotency")
        {
            return false;
        }
        let single = name == "authorization"
            || name.starts_with("openai-")
            || name.starts_with("x-forgebench-");
        if single && (seen.contains(&name) || value.contains(&b',')) {
            return false;
        }
        seen.insert(name);
    }
    true
}

/// Whether the client's SDK says that this is not its first try.
pub(crate) fn is_retry(request: &HttpRequest) -> bool {
    request.header_values(RETRY_COUNT).next().is_some_and(|count| &count[..] != b"0")
}

/// The credential after `Bearer `. It was checked before the request came here.
pub(crate) fn bearer(request: &HttpRequest) -> Option<String> {
    let value = request.header_values("authorization").next()?;
    Some(String::from_utf8_lossy(value.get(7..)?).into_owned())
}
