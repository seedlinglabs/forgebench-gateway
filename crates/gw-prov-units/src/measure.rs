//! How much a call is expected to use, and what it used.
//!
//! The rules of `_request` and `_outcome` in Python's `unit_execution.py`, for the operations of
//! this crate, and of `_verified_tokens` in `embeddings_pricing.py`.

use crate::node::Node;
use crate::text::{indexes, list_of, nonempty};
use bytes::Bytes;
use gw_size::{estimate_tokens, inline_bytes, pdf_pages};
use gw_types::{JsonText, Operation, Proof, State, TokenUsage, UnitKind};

/// The quantity to reserve. `None` if it can't be told, and then a metered call is refused.
pub(crate) fn estimate(op: Operation, body: Node<'_>) -> Option<(UnitKind, u64)> {
    let input = body.get("input");
    let (unit, quantity) = match op {
        Operation::Embeddings => (UnitKind::Tokens, embedding_tokens(input?)?),
        Operation::Moderations => {
            let input = input?;
            let tokens = if input.is_string() { text_tokens(input)? } else { texts(input)? };
            (UnitKind::Tokens, tokens)
        }
        Operation::Rerank => {
            let (query, documents) = (body.get("query")?, body.get("documents")?);
            if !nonempty(query) || documents.items().next().is_none() {
                return None;
            }
            let mut tokens = text_tokens(query)?;
            for item in documents.items() {
                let text = if item.is_string() { item } else { item.get("text")? };
                let more = if nonempty(text) { text_tokens(text)? } else { return None };
                tokens = tokens.checked_add(more)?;
            }
            (UnitKind::Tokens, tokens)
        }
        Operation::Ocr => (UnitKind::Pages, pages(body)?),
        _ => return None,
    };
    (quantity > 0).then_some((unit, quantity))
}

fn text_tokens(node: Node<'_>) -> Option<u64> {
    node.text().map(|text| estimate_tokens(&text))
}

/// A list of texts, none of them empty.
fn texts(node: Node<'_>) -> Option<u64> {
    if !list_of(node, nonempty) {
        return None;
    }
    node.items().try_fold(0u64, |sum, item| sum.checked_add(text_tokens(item)?))
}

fn length(node: Node<'_>) -> u64 {
    node.items().count() as u64
}

fn embedding_tokens(input: Node<'_>) -> Option<u64> {
    if input.is_string() {
        text_tokens(input)
    } else if indexes(input) {
        Some(length(input))
    } else if list_of(input, indexes) {
        Some(input.items().map(length).sum())
    } else {
        texts(input)
    }
}

fn pages(body: Node<'_>) -> Option<u64> {
    if let Some(pages) = body.get("pages") {
        return indexes(pages).then(|| length(pages));
    }
    let document = body.get("document")?;
    if document.get("type").is_some_and(|t| t.is("image_url"))
        && document.get("image_url").is_some_and(Node::is_truthy)
    {
        return Some(1);
    }
    let inline = inline_bytes(&document.get("document_url")?.text()?, None)?;
    if inline.mime.eq_ignore_ascii_case("application/pdf") { pdf_pages(&inline.data) } else { None }
}

/// What a reply says it used: Python's `UnitOutcome`.
///
/// Most of these calls have no price a policy can express, so their [`Proof`] stays unknown.
/// Minute limits still replace their estimate with `actual`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Measured {
    /// Used amount in the call's own unit.
    pub actual: Option<u128>,
    /// Input tokens.
    pub prompt: Option<u128>,
    /// Output tokens.
    pub completion: Option<u128>,
    /// All tokens.
    pub total: Option<u128>,
    /// Rerank searches.
    pub search_units: Option<u128>,
    /// The counters contradict each other. Neither money nor minutes may follow them.
    pub unverified: bool,
}

/// Where the counters of a reply are.
#[derive(Clone, Copy, Default)]
pub(crate) struct Counters<'a> {
    pub(crate) usage: Option<Node<'a>>,
    pub(crate) meta: Option<Node<'a>>,
    pub(crate) usage_info: Option<Node<'a>>,
    pub(crate) pages: Option<Node<'a>>,
}

impl<'a> Counters<'a> {
    pub(crate) fn of(reply: Node<'a>) -> Self {
        Self {
            usage: reply.get("usage"),
            meta: reply.get("meta"),
            usage_info: reply.get("usage_info"),
            pages: reply.get("pages"),
        }
    }
}

/// Read the counters of a reply that a translator of this crate returned.
/// `None` if the text isn't JSON.
pub fn measure(op: Operation, reply: &Bytes) -> Option<Measured> {
    let text = JsonText::provider(reply.clone()).ok()?;
    Some(read(op, Counters::of(Node::root(&text))))
}

pub(crate) fn read(op: Operation, from: Counters<'_>) -> Measured {
    let billed = from.meta.and_then(|m| m.get("billed_units"));
    let tokens = from.meta.and_then(|m| m.get("tokens"));
    // The first usable counter wins.
    let first = |places: &[(Option<Node<'_>>, &str)]| {
        places.iter().find_map(|(source, name)| source.and_then(|s| s.get(name))?.count())
    };
    let usage = from.usage;
    let prompt = first(&[
        (usage, "prompt_tokens"),
        (usage, "input_tokens"),
        (tokens, "input_tokens"),
        (billed, "input_tokens"),
    ]);
    let completion = first(&[
        (usage, "completion_tokens"),
        (usage, "output_tokens"),
        (tokens, "output_tokens"),
        (billed, "output_tokens"),
    ]);
    let total = first(&[(usage, "total_tokens"), (billed, "total_tokens")]);
    let actual = match op {
        Operation::Embeddings => prompt.or(total),
        Operation::Rerank | Operation::Moderations => total.or(prompt),
        Operation::Ocr => {
            first(&[(from.usage_info, "pages_processed"), (usage, "pages_processed")])
                .or_else(|| from.pages.filter(|p| p.is_array()).map(|p| u128::from(length(p))))
        }
        _ => None,
    };
    // Settlement must also see malformed or conflicting alternatives.
    let conflicts = |source: Node<'_>| {
        [
            ("input_tokens", prompt),
            ("prompt_tokens", prompt),
            ("total_tokens", total),
            ("completion_tokens", Some(0)),
            ("output_tokens", Some(0)),
        ]
        .into_iter()
        .any(|(name, expected)| {
            source.get(name).is_some_and(|n| n.count().is_none() || n.count() != expected)
        })
    };
    let unverified = op == Operation::Embeddings
        && ([usage, tokens, billed].into_iter().flatten().any(conflicts)
            || billed.is_some_and(|b| b.has("search_units"))
            || matches!((prompt, total), (Some(a), Some(b)) if a != b));
    Measured {
        actual,
        prompt,
        completion,
        total,
        search_units: first(&[(billed, "search_units")]),
        unverified,
    }
}

impl Measured {
    /// What may be charged for a call that ended like this.
    ///
    /// Only embeddings have a price. They need matching input and total counts, zero included.
    pub fn proof(&self, op: Operation, state: State, status: u16) -> Proof {
        let prompt = self.prompt.and_then(|n| u64::try_from(n).ok());
        match prompt {
            Some(prompt)
                if op == Operation::Embeddings
                    && state == State::Complete
                    && (200..300).contains(&status)
                    && !self.unverified
                    && self.total == self.prompt
                    && self.actual == self.prompt
                    && self.completion.unwrap_or(0) == 0
                    && self.search_units.is_none() =>
            {
                Proof::Final(TokenUsage { prompt, ..TokenUsage::default() })
            }
            _ => Proof::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn embeddings(reply: &'static str) -> Proof {
        let op = Operation::Embeddings;
        measure(op, &Bytes::from_static(reply.as_bytes())).unwrap_or_default().proof(
            op,
            State::Complete,
            200,
        )
    }

    #[test]
    fn only_agreeing_counters_are_proof() {
        let fine = Proof::Final(TokenUsage { prompt: 3, ..TokenUsage::default() });
        assert_eq!(embeddings(r#"{"usage":{"prompt_tokens":3,"total_tokens":3}}"#), fine);
        for reply in [
            r#"{}"#,
            r#"{"usage":{"prompt_tokens":3}}"#,
            r#"{"usage":{"total_tokens":3}}"#,
            r#"{"usage":{"prompt_tokens":3,"total_tokens":4}}"#,
            r#"{"usage":{"prompt_tokens":3,"total_tokens":3.0}}"#,
            r#"{"usage":{"prompt_tokens":3,"total_tokens":3,"completion_tokens":1}}"#,
            r#"{"usage":{"prompt_tokens":3,"total_tokens":3,"input_tokens":2}}"#,
            r#"{"usage":{"prompt_tokens":3,"total_tokens":3},"meta":{"billed_units":{"search_units":1}}}"#,
            r#"{"usage":{"prompt_tokens":99999999999999999999,"total_tokens":99999999999999999999}}"#,
        ] {
            assert_eq!(embeddings(reply), Proof::Unknown, "{reply}");
        }
    }
}
