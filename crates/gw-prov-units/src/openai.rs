//! Embeddings in OpenAI's format.
//!
//! `json_operations.py`, `azure_embeddings.py` and `compatible_embeddings.py`, which follow
//! LiteLLM 1.105.1.

use crate::node::Node;
use crate::operations;
use crate::request::{Answer, Ask, Refused, check, post, refuse, rejected, require};
use crate::text::{Object, array, filled, indexes, list_of, nonempty};
use crate::vectors::{Indexes, Row, base64_width, float_width, lenient, reply};
use base64::Engine as _;
use bytes::Bytes;
use gw_types::{AuthStyle, Body, Destination, JsonText, Outbound, Splice};

/// The largest token count that Azure's format allows.
const MAX_TOKENS: i128 = i32::MAX as i128;

/// `_embeddings` of `json_operations.py`.
fn validate(ask: Ask<'_>, mistral: bool) -> Refused<()> {
    let input = ask.get("input");
    let texts = |n: Node<'_>| nonempty(n) || list_of(n, nonempty);
    if mistral {
        ask.options(&["input", "encoding_format"], &[], &[])?;
        require(input.is_some_and(texts), "input")?;
    } else {
        ask.options(&["input", "encoding_format", "user"], &["dimensions"], &[])?;
        require(input.is_some_and(|n| texts(n) || indexes(n) || list_of(n, indexes)), "input")?;
        require(ask.get("user").is_none_or(nonempty), "user")?;
    }
    let format = ask.get("encoding_format");
    require(format.is_none_or(|n| n.is("float") || n.is("base64")), "encoding_format")
}

/// OpenAI, OpenRouter and Mistral. The reply keeps every member.
pub(crate) fn direct(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    operations::names(ask)?;
    let family = ask.target.family.0;
    validate(ask, family == "mistral")?;
    let url = match family {
        "openai" => "https://api.openai.com/v1/embeddings",
        "openrouter" => "https://openrouter.ai/api/v1/embeddings",
        "mistral" => "https://api.mistral.ai/v1/embeddings",
        _ => return refuse("Unsupported provider operation"),
    };
    let mut body = ask.renamed(&ask.target.model);
    if family == "openrouter" {
        wrap_text(&mut body, ask.get("input"));
    }
    let alias = ask.req.alias.clone();
    let answer: Answer = Box::new(move |_, raw| operations::embeddings_reply(raw, &alias));
    Ok((post(url, AuthStyle::Bearer, Body::Spliced(body)), answer))
}

/// Make a single text a list.
fn wrap_text(body: &mut Splice, input: Option<Node<'_>>) {
    if let Some(input) = input.filter(|n| n.is_string()) {
        let span = input.span();
        body.replace(span.start..span.start, Bytes::from_static(b"["));
        body.replace(span.end..span.end, Bytes::from_static(b"]"));
    }
}

/// `[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}`
pub(crate) fn is_deployment(model: &str) -> bool {
    model.len() <= 64
        && model.starts_with(|c: char| c.is_ascii_alphanumeric())
        && model.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// `[a-zA-Z0-9][a-zA-Z0-9-]{0,61}[a-zA-Z0-9]`
fn is_resource(name: &str) -> bool {
    (2..=63).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// Azure OpenAI.
pub(crate) fn azure(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    let resource = match &ask.target.destination {
        Destination::Azure { resource, .. } if is_resource(resource) => resource,
        _ => return refuse("Invalid Azure resource name"),
    };
    check(is_deployment(&ask.target.model), "Invalid Azure deployment")?;
    check(ask.has_key(), "Invalid Azure credential")?;
    check(!ask.target.timeout.is_zero(), "Invalid Azure timeout")?;
    check(ask.has_printable_names(), "Expected Azure model alias")?;
    validate(ask, false)?;
    let url = format!("https://{resource}.openai.azure.com/openai/v1/embeddings");
    let body = Body::Spliced(ask.renamed(&ask.target.model));
    let expected = Expected::of(ask, false, "Invalid Azure embedding response");
    Ok((post(url, AuthStyle::Bearer, body), expected.answer()))
}

fn texts(input: Option<Node<'_>>) -> bool {
    input.is_some_and(|n| if n.is_string() { filled(n) } else { list_of(n, filled) })
}

fn common(ask: Ask<'_>) -> Refused<()> {
    check(ask.has_printable_names(), "Invalid embedding model")?;
    check(ask.has_key(), "Invalid credential")?;
    check(!ask.target.timeout.is_zero(), "Invalid timeout")
}

const INVALID: &str = "Invalid embedding response";

/// The operator's own OpenAI-compatible server.
pub(crate) fn customer(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    common(ask)?;
    check(texts(ask.get("input")), "Invalid embedding input")?;
    validate(ask, false)?;
    let host = ask.host();
    check(is_host(host), "Invalid embedding host")?;
    let url = format!("https://{host}/v1/embeddings");
    let body = Body::Spliced(ask.renamed(&ask.target.model));
    let expected = Expected { strict: true, ..Expected::of(ask, false, INVALID) };
    Ok((post(url, AuthStyle::Bearer, body), expected.answer()))
}

/// A DNS name of at least two labels. The last one starts with a letter and has two characters
/// or more.
fn is_host(host: &str) -> bool {
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    host.len() <= 253
        && host.split('.').all(label)
        && host.rsplit_once('.').is_some_and(|(_, last)| {
            last.len() >= 2 && last.starts_with(|c: char| c.is_ascii_alphabetic())
        })
}

/// DeepInfra, Fireworks, Jina and Together.
pub(crate) fn compatible(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    common(ask)?;
    let model = &ask.target.model;
    let input = ask.get("input");
    let mut body = ask.renamed(model);
    let family = ask.target.family.0;
    let url = match family {
        "jina_ai" => {
            ask.options(&["input"], &["dimensions"], &[])?;
            check(texts(input), "Invalid Jina input")?;
            match input.map(jina_images).transpose()?.flatten() {
                Some((parts, input)) => body.replace(input.span(), parts.into()),
                None => wrap_text(&mut body, input),
            }
            "https://api.jina.ai/v1/embeddings"
        }
        "fireworks_ai" => {
            // LiteLLM decides from the provider's model ID.
            let sized: &[&str] = if model.contains("nomic-ai") { &["dimensions"] } else { &[] };
            ask.options(&["input"], sized, &[])?;
            check(texts(input), "Invalid Fireworks input")?;
            "https://api.fireworks.ai/inference/v1/embeddings"
        }
        "deepinfra" => {
            ask.options(&["input", "encoding_format"], &[], &[])?;
            check(texts(input), "Invalid DeepInfra input")?;
            let format = ask.get("encoding_format");
            check(format.is_none_or(|n| n.is("float")), "Invalid DeepInfra encoding")?;
            "https://api.deepinfra.com/v1/openai/embeddings"
        }
        "together_ai" => {
            validate(ask, false)?;
            "https://api.together.ai/v1/embeddings"
        }
        _ => return refuse("Unsupported embedding provider"),
    };
    let expected = Expected::of(ask, family == "jina_ai", INVALID);
    Ok((post(url, AuthStyle::Bearer, Body::Spliced(body)), expected.answer()))
}

/// Jina's list of parts if any input is an image.
fn jina_images(input: Node<'_>) -> Refused<Option<(Vec<u8>, Node<'_>)>> {
    const IMAGE: &str = "data:image/";
    let is_image = |n: Node<'_>| n.text().is_some_and(|t| t.starts_with(IMAGE));
    let one = input.is_string().then_some(input);
    let items = || one.into_iter().chain(input.items());
    if !items().any(is_image) {
        return Ok(None);
    }
    let mut parts = Vec::new();
    for item in items() {
        let text = item.text().unwrap_or_default();
        if !text.starts_with(IMAGE) {
            parts.push(Object::new().with("text", item.raw()).end());
            continue;
        }
        let (prefix, image) = text.split_once(',').unwrap_or((&text, ""));
        // Only the exact encoding of some bytes. It needs no escapes.
        let decoded = base64::engine::general_purpose::STANDARD.decode(image);
        if !prefix.ends_with(";base64") || !decoded.is_ok_and(|raw| !raw.is_empty()) {
            return refuse("Invalid Jina image");
        }
        parts.push(Object::new().with("image", format!("\"{image}\"")).end());
    }
    Ok(Some((array(parts), input)))
}

/// What a reply in Azure's format has to match.
struct Expected {
    alias: std::sync::Arc<str>,
    count: usize,
    dimensions: Option<i128>,
    base64: bool,
    /// Jina may report only the total.
    total_only: bool,
    /// Refuse repeated members and counters that would be lost.
    strict: bool,
    message: &'static str,
}

impl Expected {
    fn of(ask: Ask<'_>, total_only: bool, message: &'static str) -> Self {
        let input = ask.get("input");
        // A flat list of token IDs is one input.
        let flat = input.is_none_or(|n| n.items().next().is_none_or(|i| i.int().is_some()));
        Self {
            alias: ask.req.alias.clone(),
            count: if flat { 1 } else { input.map_or(0, |n| n.items().count()) },
            dimensions: ask.get("dimensions").and_then(Node::int),
            base64: ask.get("encoding_format").is_some_and(|n| n.is("base64")),
            total_only,
            strict: false,
            message,
        }
    }

    fn answer(self) -> Answer {
        Box::new(move |_, raw| self.read(raw).ok_or_else(|| rejected(self.message)))
    }

    fn read(&self, raw: Bytes) -> Option<crate::Reply> {
        let text = if self.strict { JsonText::client(raw).ok()? } else { lenient(raw)? };
        let root = Node::root(&text);
        if !root.is_object() || root.has("error") {
            return None;
        }
        let usage = root.get("usage")?;
        if self.strict && !is_plain_usage(root, usage) {
            return None;
        }
        let total = usage.get("total_tokens")?;
        let prompt = match usage.get("prompt_tokens") {
            None if self.total_only => total,
            prompt => prompt?,
        };
        let tokens = prompt.int().filter(|n| (0..=MAX_TOKENS).contains(n))?;
        if total.int() != Some(tokens) {
            return None;
        }
        let data = root.get("data").filter(|d| d.is_array())?;
        let mut indexes = Indexes::new(self.count);
        let mut dimensions = self.dimensions;
        let mut rows = Vec::with_capacity(self.count);
        for row in data.items() {
            let index = indexes.take(row.get("index")?)?;
            let vector = row.get("embedding")?;
            let width =
                if self.base64 { base64_width(vector) } else { float_width(vector) }? as i128;
            if *dimensions.get_or_insert(width) != width {
                return None;
            }
            rows.push(Row { index, vector: vector.raw().into() });
        }
        if rows.len() != self.count {
            return None;
        }
        let tokens = tokens.to_string();
        reply(&self.alias, &rows, Some((&tokens, &tokens)))
    }
}

/// Only input counts, so that dropping the rest can't hide a conflict.
fn is_plain_usage(root: Node<'_>, usage: Node<'_>) -> bool {
    let known = ["prompt_tokens", "total_tokens", "completion_tokens"];
    usage.members().all(|(name, _)| known.iter().any(|k| name.is(k)))
        && usage.get("completion_tokens").is_none_or(|n| n.int() == Some(0))
        && !root.has("meta")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(is_deployment("a_b.c-1") && !is_deployment("-a") && !is_deployment(""));
        assert!(!is_deployment(&"a".repeat(65)) && is_deployment(&"a".repeat(64)));
        assert!(
            is_resource("ab") && !is_resource("a") && !is_resource("a-") && !is_resource("a.b")
        );
        for (host, want) in [
            ("a.example", true),
            ("a-b.c.De", true),
            ("example", false),
            ("a..b", false),
            ("a.1b", false),
            ("a.b", false),
            ("-a.example", false),
            ("a.example:80", false),
            ("a.example/x", false),
        ] {
            assert_eq!(is_host(host), want, "{host}");
        }
    }
}
