//! Headers for the provider, and which of the client's headers rule a request out.

use crate::json::{Node, strict};
use gw_types::{GatewayError, JsonText};
use memchr::memmem;
use std::collections::BTreeSet;

pub(crate) const DEFAULT_VERSION: &str = "2023-06-01";
const SEARCH_TOOLS: [&str; 2] =
    ["tool_search_tool_regex_20251119", "tool_search_tool_bm25_20251119"];

type Headers = Vec<(&'static str, String)>;

/// The headers of a request that carries none from the client.
pub(crate) fn plain() -> Headers {
    vec![("anthropic-version", DEFAULT_VERSION.into()), ("content-type", "application/json".into())]
}

/// Version and beta names from the client, plus the betas that the body needs. `body` is `None`
/// for a token count, which adds none. Its flag says that messages have only a role and content.
pub(crate) fn native(
    client: &[(String, String)],
    body: Option<(&JsonText, bool)>,
) -> Result<Headers, GatewayError> {
    // Python keeps the last header of a name.
    let last = |name: &str| {
        client.iter().rev().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| &**v)
    };
    let version = last("anthropic-version").filter(|v| !v.is_empty()).unwrap_or(DEFAULT_VERSION);
    let sent = last("anthropic-beta").unwrap_or_default();
    let mut betas: BTreeSet<&str> =
        sent.split(',').map(|b| b.trim_matches(gw_types::text::is_space)).collect();
    betas.remove("");
    if let Some((body, plain)) = body {
        needed(body, plain, &mut betas);
    }
    let safe = |text: &str| text.bytes().all(|b| matches!(b, b'\t' | b' '..=b'~'));
    if !safe(version) || !betas.iter().all(|b| safe(b)) {
        // Python fails here too, when it encodes the header.
        return Err(GatewayError::unsupported("Invalid Anthropic header"));
    }
    let mut headers = plain();
    headers[0].1 = version.to_owned();
    if !betas.is_empty() {
        let names: Vec<_> = betas.into_iter().collect();
        headers.push(("anthropic-beta", names.join(",")));
    }
    Ok(headers)
}

fn needed(body: &JsonText, plain: bool, betas: &mut BTreeSet<&str>) {
    let bytes = body.bytes();
    let member = |name: &str| body.member(name).and_then(|span| bytes.get(span));
    let tree = |name: &str| member(name).and_then(strict);
    let set = |node: Option<&Node<'_>>| node.is_some();

    if member("output_format").is_some_and(|raw| raw != b"null")
        || tree("output_config").is_some_and(|config| set(config.some("format")))
    {
        betas.insert("structured-outputs-2025-11-13");
    }
    if let Some(context) = tree("context_management") {
        for edit in context.get("edits").and_then(Node::array).unwrap_or_default() {
            if edit.object().is_some() {
                let compact = edit.get("type").is_some_and(|kind| kind.is("compact_20260112"));
                betas.insert(if compact {
                    "compact-2026-01-12"
                } else {
                    "context-management-2025-06-27"
                });
            }
        }
    }
    // Histories and tool lists are large. Read them only if they can hold what matters: a name
    // is in the source as it is, or has an escape in it.
    let may_hold = |raw: &[u8], names: &[&str]| {
        names.iter().any(|name| memmem::find(raw, name.as_bytes()).is_some())
            || memmem::find(raw, b"\\u").is_some()
    };
    let large = |name: &str, marks: &[&str]| {
        member(name).filter(|raw| may_hold(raw, marks)).and_then(strict)
    };
    if !plain
        && let Some(messages) = large("messages", &["output_config"])
        && messages.array().unwrap_or_default().iter().any(|m| m.get("output_config").is_some())
    {
        betas.insert("per-turn-control-2026-07-01");
    }
    if let Some(tools) = large("tools", &["advisor_20260301", "tool_search_tool_"]) {
        for kind in tools.array().unwrap_or_default().iter().filter_map(|tool| tool.get("type")) {
            if kind.is("advisor_20260301") {
                betas.insert("advisor-tool-2026-03-01");
            } else if kind.one_of(&SEARCH_TOOLS).is_some() {
                betas.insert("advanced-tool-use-2025-11-20");
            }
        }
    }
}

/// Refuse beta features, which can change what a request does.
///
/// Run this for aliases with checked Messages, with `name` "checked Messages". `headers` are all
/// of the client's, `query` is whether the URL had one.
pub fn require_plain_messages(
    name: &str,
    headers: &[(String, String)],
    query: bool,
) -> Result<(), GatewayError> {
    let mut versions = values(headers, "anthropic-version");
    let default = match (versions.next(), versions.next()) {
        (None, _) => true,
        (Some(version), None) => version == DEFAULT_VERSION,
        _ => false,
    };
    if query || !default || values(headers, "anthropic-beta").next().is_some() {
        return Err(GatewayError::request(format!("Unsupported {name} headers or query")));
    }
    Ok(())
}

/// What an operator's server cannot serve: betas, a query, and replay.
///
/// The pipeline runs this before it claims an idempotency key. `prepare` repeats the part it
/// can see.
pub fn require_customer_messages(
    headers: &[(String, String)],
    query: bool,
) -> Result<(), GatewayError> {
    let mut retries = values(headers, "x-stainless-retry-count");
    let first = matches!((retries.next(), retries.next()), (None | Some("0"), None));
    let replay = values(headers, "idempotency-key").next().is_some() || !first;
    require_plain_messages("customer Messages", headers, query || replay)
}

fn values<'a>(
    headers: &'a [(String, String)],
    name: &'a str,
) -> impl Iterator<Item = &'a str> + 'a {
    headers.iter().filter(move |(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| &**v)
}
