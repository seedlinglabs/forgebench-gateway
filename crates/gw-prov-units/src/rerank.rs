//! Voyage, Jina and Fireworks rerank (`text_rerank.py`), which follow LiteLLM 1.105.1.

use crate::Reply;
use crate::measure::{Counters, read as read_counters};
use crate::node::Node;
use crate::request::{Answer, Ask, Refused, check, post, refuse, rejected};
use crate::text::{Object, array, filled, is_filled, list_of, quoted};
use crate::vectors::{Indexes, lenient};
use bytes::Bytes;
use gw_types::{AuthStyle, Body, JsonText, Operation, Outbound};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Voyage,
    Jina,
    Fireworks,
}

pub(crate) fn build(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    let (provider, url) = match ask.target.family.0 {
        "voyage" | "voyageai" => (Provider::Voyage, "https://api.voyageai.com/v1/rerank"),
        "jina_ai" | "jina" => (Provider::Jina, "https://api.jina.ai/v1/rerank"),
        "fireworks_ai" => (Provider::Fireworks, "https://api.fireworks.ai/inference/v1/rerank"),
        _ => return refuse("Unsupported rerank provider"),
    };
    check(ask.has_key(), "Invalid credential")?;
    check(
        ask.only(&[&["query", "documents", "top_n", "return_documents"]]),
        "Unsupported rerank request fields",
    )?;
    let named = ask.has_names() && ask.get("query").is_some_and(filled);
    check(named, "Expected nonempty rerank model and query")?;
    let Some(documents) = ask.get("documents").filter(|n| list_of(*n, filled)) else {
        return refuse("Expected nonempty text documents");
    };
    let count = documents.items().count();
    let limit = match ask.get("top_n") {
        None => count,
        Some(node) => match node.count().and_then(|n| usize::try_from(n).ok()) {
            Some(limit) if (1..=count).contains(&limit) => limit,
            _ => return refuse("Invalid top_n"),
        },
    };
    let returned = ask.get("return_documents");
    check(returned.is_none_or(|n| n.bool().is_some()), "Invalid return_documents")?;

    let mut model = ask.target.model.as_str();
    let fireworks;
    if provider == Provider::Fireworks {
        let name = model.strip_prefix("fireworks_ai/").unwrap_or(model);
        let name = name.strip_prefix("fireworks/").unwrap_or(name);
        check(is_filled(name), "Invalid Fireworks rerank model")?;
        fireworks = format!("fireworks/{name}");
        model = &fireworks;
    }
    let body = match ask.get("top_n").filter(|_| provider == Provider::Voyage) {
        None => Body::Spliced(ask.renamed(model)),
        Some(limit) => Body::Owned(voyage(ask, model, limit)),
    };

    let context = Context {
        provider,
        alias: ask.req.alias.clone(),
        request: ask.req.text.clone(),
        limit,
        returned: returned.and_then(Node::bool),
    };
    let answer: Answer = Box::new(move |_, raw| {
        context.read(raw).ok_or_else(|| rejected("Invalid rerank response"))
    });
    Ok((post(url, AuthStyle::Bearer, body), answer))
}

/// Voyage calls `top_n` `top_k`. Python puts it last.
fn voyage(ask: Ask<'_>, model: &str, limit: Node<'_>) -> Bytes {
    let mut body = Object::new();
    for name in ask.req.text.members().map(|(name, _)| name).filter(|name| *name != "top_n") {
        match ask.get(name) {
            _ if name == "model" => body.set(name, quoted(model)),
            Some(value) => body.set(name, value.raw()),
            None => {}
        }
    }
    if ask.get("model").is_none() {
        body.set("model", quoted(model));
    }
    body.with("top_k", limit.raw()).end()
}

struct Context {
    provider: Provider,
    alias: std::sync::Arc<str>,
    /// For the original documents.
    request: JsonText,
    limit: usize,
    returned: Option<bool>,
}

impl Context {
    fn read(&self, raw: Bytes) -> Option<Reply> {
        let text = lenient(raw)?;
        let root = Node::root(&text);
        if !root.is_object() || root.has("error") {
            return None;
        }
        let rows = match self.provider {
            Provider::Voyage => root.get("data")?,
            Provider::Jina => root.get("results")?,
            Provider::Fireworks => {
                root.get("data").filter(|n| n.is_truthy()).or_else(|| root.get("results"))?
            }
        };
        if !rows.is_array() {
            return None;
        }
        let usage = root.get("usage")?;
        let total = usage.get("total_tokens").filter(|n| n.count().is_some())?.number()?;
        let mut billed = Object::new().with("total_tokens", total);
        let (mut prompt, mut completion) = (total, "0");
        if self.provider == Provider::Fireworks {
            // LiteLLM exposes search units. Settlement also needs the total.
            billed.set("search_units", total);
            let count = |name| match usage.get(name) {
                None => Some("0"),
                Some(node) => node.count().and_then(|_| node.number()),
            };
            (prompt, completion) = (count("prompt_tokens")?, count("completion_tokens")?);
        }
        let id = root.get("id");
        if !id.is_none_or(filled) {
            return None;
        }

        let documents: Vec<Node<'_>> =
            Node::root(&self.request).get("documents")?.items().collect();
        let mut indexes = Indexes::new(documents.len());
        let mut results = Vec::with_capacity(self.limit);
        for row in rows.items() {
            let index = indexes.take(row.get("index")?)?;
            let score = row.get("relevance_score").filter(|n| n.is_finite())?;
            let mut item =
                Object::new().with("index", index.to_string()).with("relevance_score", score.raw());
            let document = row.get("document");
            if let Some(mut document) = document {
                if document.is_object() {
                    document = document.get("text")?;
                }
                if !filled(document) {
                    return None;
                }
            }
            if self.returned.unwrap_or(document.is_some()) {
                // The original text, even if the provider cut it or left it out.
                let original = documents.get(index)?.raw();
                item.set("document", Object::new().with("text", original).end());
            }
            results.push(item.end());
        }
        if results.len() != self.limit {
            return None;
        }

        let tokens =
            Object::new().with("input_tokens", prompt).with("output_tokens", completion).end();
        let meta = Object::new().with("billed_units", billed.end()).with("tokens", tokens).end();
        let id = id.map_or_else(|| format!("\"{}\"", uuid4()).into_bytes(), |n| n.raw().to_vec());
        let body = Object::new()
            .with("id", id)
            .with("model", quoted(&self.alias))
            .with("results", array(results))
            .with("meta", &meta)
            .end();
        let meta = JsonText::provider(meta).ok()?;
        let counters = Counters { meta: Some(Node::root(&meta)), ..Counters::default() };
        Some(Reply { body, measured: read_counters(Operation::Rerank, counters) })
    }
}

/// A random identifier, as `str(uuid.uuid4())`.
fn uuid4() -> String {
    let bits = rand::random::<u128>() & !(0xf << 76) & !(0x3 << 62) | (0x4 << 76) | (0x2 << 62);
    let hex = format!("{bits:032x}");
    let part = |from: usize, to: usize| hex.get(from..to).unwrap_or_default();
    [part(0, 8), part(8, 12), part(12, 16), part(16, 20), part(20, 32)].join("-")
}

#[cfg(test)]
mod tests {
    #[test]
    fn identifiers() {
        let id = super::uuid4();
        let bytes = id.as_bytes();
        assert_eq!((id.len(), bytes.get(14)), (36, Some(&b'4')), "{id}");
        assert!(matches!(bytes.get(19), Some(b'8' | b'9' | b'a' | b'b')), "{id}");
        assert_ne!(id, super::uuid4());
    }
}
