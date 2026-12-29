//! Embedding vectors: checked, never rewritten.

use crate::Reply;
use crate::measure::{Counters, read};
use crate::node::Node;
use crate::text::{Object, array, quoted};
use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use bytes::Bytes;
use gw_types::{JsonText, Operation};

/// `base64.b64decode(validate=True)`: exact padding, and bits after the last byte are ignored.
const PYTHON_BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

/// Decoded base64 text of at least one byte.
pub(crate) fn decode(node: Node<'_>) -> Option<Vec<u8>> {
    PYTHON_BASE64.decode(node.text()?.as_bytes()).ok().filter(|raw| !raw.is_empty())
}

/// The number of elements if there is at least one and all of them pass.
fn count(vector: Node<'_>, test: impl Fn(Node<'_>) -> bool) -> Option<usize> {
    let mut count = 0;
    for item in vector.items() {
        if !test(item) {
            return None;
        }
        count += 1;
    }
    (count > 0).then_some(count)
}

/// The width of a list of finite numbers.
pub(crate) fn float_width(vector: Node<'_>) -> Option<usize> {
    count(vector, |n| n.is_finite())
}

/// The width of a vector of little-endian floats in base64.
pub(crate) fn base64_width(vector: Node<'_>) -> Option<usize> {
    let raw = decode(vector)?;
    let (floats, rest) = raw.as_chunks::<4>();
    (rest.is_empty() && floats.iter().all(|f| f32::from_le_bytes(*f).is_finite()))
        .then_some(floats.len())
}

/// The width of a list of integers from `low` to `low + 255`.
pub(crate) fn byte_width(vector: Node<'_>, low: i128) -> Option<usize> {
    count(vector, |n| n.int().is_some_and(|n| (low..=low + 255).contains(&n)))
}

/// A list of numbers as little-endian floats in base64. The numbers are rounded as in C.
pub(crate) fn pack(vector: Node<'_>) -> Option<String> {
    let mut raw = Vec::with_capacity(vector.raw().len() / 3);
    for item in vector.items() {
        // Python refuses a number that doesn't fit.
        let value = item.number()?.parse::<f64>().ok()? as f32;
        raw.extend_from_slice(&Some(value).filter(|v| v.is_finite())?.to_le_bytes());
    }
    Some(PYTHON_BASE64.encode(raw))
}

/// One vector of a reply.
pub(crate) struct Row<'a> {
    pub(crate) index: usize,
    /// JSON.
    pub(crate) vector: std::borrow::Cow<'a, [u8]>,
}

/// Indexes from 0 to one below the number of inputs, each used once.
pub(crate) struct Indexes(Vec<bool>);

impl Indexes {
    pub(crate) fn new(count: usize) -> Self {
        Self(vec![false; count])
    }

    pub(crate) fn take(&mut self, node: Node<'_>) -> Option<usize> {
        let index = usize::try_from(node.count()?).ok()?;
        let seen = self.0.get_mut(index)?;
        (!std::mem::replace(seen, true)).then_some(index)
    }
}

/// The client's reply. `usage` holds the raw input and total counts.
pub(crate) fn reply(alias: &str, rows: &[Row<'_>], usage: Option<(&str, &str)>) -> Option<Reply> {
    let data = array(rows.iter().map(|row| {
        Object::new()
            .with("object", "\"embedding\"")
            .with("index", row.index.to_string())
            .with("embedding", &row.vector)
            .end()
    }));
    let mut answer =
        Object::new().with("object", "\"list\"").with("model", quoted(alias)).with("data", data);
    let mut measured = crate::Measured::default();
    if let Some((prompt, total)) = usage {
        let usage = Object::new().with("prompt_tokens", prompt).with("total_tokens", total).end();
        answer.set("usage", &usage);
        let text = JsonText::provider(usage).ok()?;
        let usage = Some(Node::root(&text));
        measured = read(Operation::Embeddings, Counters { usage, ..Counters::default() });
    }
    Some(Reply { body: answer.end(), measured })
}

/// Python reads replies with a byte order mark, except where it checks for repeated members.
pub(crate) fn lenient(body: Bytes) -> Option<JsonText> {
    let start = if body.starts_with(b"\xef\xbb\xbf") { 3 } else { 0 };
    JsonText::provider(body.slice(start..)).ok()
}
