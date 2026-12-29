//! Operations whose reply goes to the client whole: only the model name is replaced.
//!
//! `json_operations.py` and `mistral_moderation.py`, which follow LiteLLM 1.105.1.

use crate::Reply;
use crate::measure::{Counters, read};
use crate::node::Node;
use crate::request::{Answer, Ask, Refused, post, refuse, rejected, require, set_member};
use crate::text::{filled, indexes, is_filled, list_of, nonempty, quoted};
use crate::vectors::lenient;
use bytes::Bytes;
use gw_types::{
    AuthStyle, Body, GatewayError, JsonText, Operation, Outbound, PyStyle, Splice, Value, py_dumps,
};

const NOT_JSON: &str = "Invalid JSON from provider";
const UNEXPECTED: &str = "Unexpected provider response";

/// The checks before those of an operation.
pub(crate) fn names(ask: Ask<'_>) -> Refused<()> {
    require(ask.has_model_text(), "model")?;
    require(ask.has_key(), "credential")
}

fn renamed(ask: Ask<'_>, url: &str) -> Outbound {
    post(url, AuthStyle::Bearer, Body::Spliced(ask.renamed(&ask.target.model)))
}

/// A provider's reply, ready to be passed on.
struct Whole {
    text: JsonText,
    /// False if a number is beyond the range of a double. Python can read those, not write them.
    finite: bool,
}

impl Whole {
    /// Repeated members are refused. A repeated usage field must never decide a price.
    fn strict(raw: Bytes) -> Option<Self> {
        Some(Self { text: JsonText::client(raw).ok()?, finite: true })
    }

    /// The last of repeated members wins, and the others don't reach the client.
    fn lenient(raw: Bytes) -> Option<Self> {
        let mut text = lenient(raw)?;
        if text.ambiguous() {
            let mut single = Vec::with_capacity(text.bytes().len());
            write(&text.value(), &mut single);
            text = JsonText::provider(single.into()).ok()?;
        }
        let finite = JsonText::client(text.bytes().clone()).is_ok();
        Some(Self { text, finite })
    }

    fn root(&self) -> Node<'_> {
        Node::root(&self.text)
    }

    fn reply(&self, op: Operation, alias: &str, mut edits: Splice) -> Refused<Reply> {
        if !self.finite {
            return Err(GatewayError::reply_rejected(
                "Upstream response could not be encoded as JSON",
            ));
        }
        set_member(&mut edits, self.root(), "model", quoted(alias).into());
        Ok(Reply { body: edits.to_bytes(), measured: read(op, Counters::of(self.root())) })
    }

    fn edits(&self) -> Splice {
        Splice::new(self.text.bytes().clone())
    }
}

/// Compact JSON with the source text of every number.
fn write(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Number(number) => out.extend_from_slice(number.as_str().as_bytes()),
        Value::Array(items) => {
            out.push(b'[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(b',');
                }
                write(item, out);
            }
            out.push(b']');
        }
        Value::Object(members) => {
            out.push(b'{');
            for (at, (name, item)) in members.iter().enumerate() {
                if at > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(quoted(name).as_bytes());
                out.push(b':');
                write(item, out);
            }
            out.push(b'}');
        }
        // Constants and strings always have a JSON form.
        other => out.extend(py_dumps(other, PyStyle::CompactUnicode).unwrap_or_default().bytes()),
    }
}

/// An object without `error` that has this list.
fn expect(whole: &Whole, list: &str) -> Refused<()> {
    let root = whole.root();
    let fine = root.get(list).is_some_and(Node::is_array) && !root.has("error");
    if fine { Ok(()) } else { Err(rejected(UNEXPECTED)) }
}

pub(crate) fn embeddings_reply(raw: Bytes, alias: &str) -> Refused<Reply> {
    let whole = Whole::strict(raw).ok_or_else(|| rejected(NOT_JSON))?;
    expect(&whole, "data")?;
    whole.reply(Operation::Embeddings, alias, whole.edits())
}

fn moderation_count(ask: Ask<'_>) -> Refused<usize> {
    ask.options(&["input"], &[], &[])?;
    let input = ask.get("input").filter(|n| nonempty(*n) || list_of(*n, nonempty));
    match input {
        Some(input) if input.is_string() => Ok(1),
        Some(input) => Ok(input.items().count()),
        None => refuse("Invalid or unsupported moderation input"),
    }
}

/// OpenAI moderation.
pub(crate) fn openai_moderation(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    names(ask)?;
    let count = moderation_count(ask)?;
    let alias = ask.req.alias.clone();
    let answer: Answer = Box::new(move |_, raw| {
        let whole = Whole::strict(raw).ok_or_else(|| rejected(NOT_JSON))?;
        expect(&whole, "results")?;
        let root = whole.root();
        let results = || root.get("results").into_iter().flat_map(Node::items);
        if results().count() != count
            || !results().all(|item| item.get("flagged").is_some_and(|n| n.bool().is_some()))
        {
            return Err(rejected("Incomplete moderation response"));
        }
        let named = ["id", "model"].iter().all(|name| root.get(name).is_none_or(is_label));
        if !named || !results().all(has_valid_categories) {
            return Err(rejected("Invalid moderation response"));
        }
        whole.reply(Operation::Moderations, &alias, whole.edits())
    });
    Ok((renamed(ask, "https://api.openai.com/v1/moderations"), answer))
}

fn is_label(node: Node<'_>) -> bool {
    node.text().is_some_and(|text| is_filled(&text) && gw_types::text::is_printable(&text))
}

/// Categories that only text can violate.
const TEXT_ONLY: [&str; 7] = [
    "harassment",
    "harassment/threatening",
    "hate",
    "hate/threatening",
    "illicit",
    "illicit/violent",
    "sexual/minors",
];
/// Categories whose flag may be null.
const NULLABLE: [&str; 2] = ["illicit", "illicit/violent"];

fn has_valid_categories(item: Node<'_>) -> bool {
    let valid = |field: &str, test: &dyn Fn(Node<'_>, Node<'_>) -> bool| {
        item.get(field).is_none_or(|map| {
            let mut members = map.members().peekable();
            members.peek().is_some()
                && members.all(|(name, value)| is_label(name) && test(name, value))
        })
    };
    let one_of = |name: Node<'_>, list: &[&str]| list.iter().any(|known| name.is(known));
    valid("categories", &|name, flag| {
        flag.bool().is_some() || flag.is_null() && one_of(name, &NULLABLE)
    }) && valid("category_scores", &|_, score| {
        score.number().and_then(|n| n.parse::<f64>().ok()).is_some_and(|n| (0.0..=1.0).contains(&n))
    }) && valid("category_applied_input_types", &|name, kinds| {
        kinds.is_array()
            && kinds.items().all(|k| k.is("text") || k.is("image") && !one_of(name, &TEXT_ONLY))
    })
}

/// Mistral moderation. A result without `flagged` gets it from its categories.
pub(crate) fn mistral_moderation(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    names(ask)?;
    let count = moderation_count(ask)?;
    let alias = ask.req.alias.clone();
    let answer: Answer = Box::new(move |_, raw| {
        let whole = Whole::lenient(raw).ok_or_else(|| rejected(NOT_JSON))?;
        let mut edits = whole.edits();
        if judge(whole.root(), count, &mut edits).is_none() {
            return Err(rejected("Invalid moderation response"));
        }
        whole.reply(Operation::Moderations, &alias, edits)
    });
    Ok((renamed(ask, "https://api.mistral.ai/v1/moderations"), answer))
}

fn judge(root: Node<'_>, count: usize, edits: &mut Splice) -> Option<()> {
    let results = root.get("results").filter(|n| n.is_array())?;
    if root.has("error") || results.items().count() != count {
        return None;
    }
    for item in results.items() {
        let flagged = item.get("flagged");
        if let Some(categories) = item.get("categories") {
            if !categories.members().all(|(_, flag)| flag.bool().is_some()) {
                return None;
            }
            categories.members().next()?;
            // The provider decides per category. Never invent a score threshold.
            let any = categories.members().any(|(_, flag)| flag.bool() == Some(true));
            match flagged {
                None => set_member(edits, item, "flagged", any.to_string().into()),
                Some(flagged) if any && flagged.bool() == Some(false) => return None,
                Some(flagged) => drop(flagged.bool()?),
            }
        } else {
            flagged?.bool()?;
        }
    }
    root.get("usage").is_none_or(is_moderation_usage).then_some(())
}

fn is_moderation_usage(usage: Node<'_>) -> bool {
    // `Err` is a bad or contradictory count.
    let count = |names: &[&str]| {
        let mut found: Option<&str> = None;
        for value in names.iter().filter_map(|name| usage.get(name)) {
            let value = value.digits().ok_or(())?;
            if *found.get_or_insert(value) != value {
                return Err(());
            }
        }
        Ok(found)
    };
    let (Ok(prompt), Ok(completion), Ok(total)) = (
        count(&["prompt_tokens", "input_tokens"]),
        count(&["completion_tokens", "output_tokens"]),
        count(&["total_tokens"]),
    ) else {
        return false;
    };
    match total {
        None => prompt.is_some(),
        // The documented total can exceed the two parts.
        Some(total) => {
            let sum = sum(prompt.unwrap_or("0"), completion.unwrap_or("0"));
            (total.len(), total) >= (sum.len(), &*sum)
        }
    }
}

/// The sum of two counts of any length, as Python has them.
fn sum(a: &str, b: &str) -> String {
    let digit = |n: &str, at: usize| {
        n.len().checked_sub(at + 1).and_then(|i| n.as_bytes().get(i)).map_or(0, |b| b - b'0')
    };
    let (mut out, mut carry) = (Vec::new(), 0);
    for at in 0..a.len().max(b.len()) {
        let total = digit(a, at) + digit(b, at) + carry;
        out.push(char::from(b'0' + total % 10));
        carry = total / 10;
    }
    if carry > 0 {
        out.push('1');
    }
    out.iter().rev().collect()
}

/// Mistral OCR.
pub(crate) fn ocr(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    names(ask)?;
    ask.options(
        &["document", "pages"],
        &["image_limit", "image_min_size"],
        &["include_image_base64"],
    )?;
    let Some(document) = ask.get("document").filter(|n| n.is_object()) else {
        return refuse("Invalid document");
    };
    let kind = ["document_url", "image_url"]
        .into_iter()
        .find(|kind| document.get("type").is_some_and(|n| n.is(kind)));
    let Some(kind) = kind else { return refuse("Invalid or unsupported document type") };
    let known = document.members().all(|(name, _)| name.is("type") || name.is(kind));
    let Some(url) = document.get(kind).filter(|_| known) else {
        return refuse("Invalid or unsupported document fields");
    };
    let allowed = |t: &str| t.starts_with("https://") || t.starts_with("data:");
    require(url.text().is_some_and(|t| allowed(&t)), "document URL")?;
    require(ask.get("pages").is_none_or(indexes), "pages")?;
    let answer = passed_on(ask, Operation::Ocr, "pages");
    Ok((renamed(ask, "https://api.mistral.ai/v1/ocr"), answer))
}

fn passed_on(ask: Ask<'_>, op: Operation, list: &'static str) -> Answer {
    let alias = ask.req.alias.clone();
    Box::new(move |_, raw| {
        let whole = Whole::lenient(raw).ok_or_else(|| rejected(NOT_JSON))?;
        expect(&whole, list)?;
        whole.reply(op, &alias, whole.edits())
    })
}

/// Cohere rerank.
pub(crate) fn cohere_rerank(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    names(ask)?;
    ask.options(
        &["query", "documents", "rank_fields"],
        &["top_n", "max_tokens_per_doc"],
        &["return_documents"],
    )?;
    require(ask.get("query").is_some_and(filled), "query")?;
    let document =
        |n: Node<'_>| nonempty(n) || n.is_object() && n.get("text").is_some_and(nonempty);
    require(ask.get("documents").is_some_and(|n| list_of(n, document)), "documents")?;
    require(ask.get("rank_fields").is_none_or(|n| list_of(n, nonempty)), "rank_fields")?;
    let answer = passed_on(ask, Operation::Rerank, "results");
    Ok((renamed(ask, "https://api.cohere.ai/v2/rerank"), answer))
}

/// Whether an OpenAI embeddings reply names the model that was asked for.
///
/// Python shares a reply between waiting requests only then. `raw` is the provider's reply: the
/// client's has the alias.
pub fn is_from_model(raw: &Bytes, upstream_model: &str) -> bool {
    JsonText::client(raw.clone())
        .is_ok_and(|text| Node::root(&text).get("model").is_some_and(|n| n.is(upstream_model)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_total_covers_its_parts_at_any_length() {
        let nines = "9".repeat(60);
        let round = format!("1{}", "0".repeat(60));
        for (prompt, completion, total, valid) in [
            ("3", "4", "7", true),
            ("3", "4", "9", true),
            ("3", "4", "6", false),
            (&nines, "1", &round, true),
            (&nines, "2", &round, false),
            (&round, "0", &nines, false),
            ("-0", "5", "5", true),
        ] {
            let text = format!(
                r#"{{"prompt_tokens":{prompt},"completion_tokens":{completion},"total_tokens":{total}}}"#
            );
            let text = gw_types::JsonText::provider(text.into()).unwrap();
            assert_eq!(is_moderation_usage(Node::root(&text)), valid, "{prompt} {completion}");
        }
    }
}
