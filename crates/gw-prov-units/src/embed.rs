//! Cohere and Voyage embeddings (`text_embeddings.py`), which follow LiteLLM 1.105.1.

use crate::node::Node;
use crate::request::{Answer, Ask, Refused, check, choice, is_positive, post, refuse, rejected};
use crate::text::{Object, array, filled, list_of, quoted};
use crate::vectors::{Indexes, Row, byte_width, decode, float_width, lenient, reply};
use bytes::Bytes;
use gw_types::{AuthStyle, Body, Outbound};
use std::borrow::Cow;

/// Cohere's encodings. Voyage's data types are the same without `base64`.
const ENCODINGS: [&str; 6] = ["float", "base64", "int8", "uint8", "binary", "ubinary"];

pub(crate) fn build(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    let cohere = match ask.target.family.0 {
        "cohere" => true,
        "voyage" | "voyageai" => false,
        _ => return refuse("Unsupported embedding provider"),
    };
    check(ask.has_names(), "Invalid embedding model")?;
    check(ask.has_key(), "Invalid credential")?;
    let Some(input) =
        ask.get("input").filter(|n| if n.is_string() { filled(*n) } else { list_of(*n, filled) })
    else {
        return refuse("Expected nonempty text input");
    };
    let mut body = Object::new().with("model", quoted(&ask.target.model));
    let mut size_field = "dimensions";
    if ask.get("output_dimension").is_some() {
        check(ask.get("dimensions").is_none(), "Specify only one dimension parameter")?;
        size_field = "output_dimension";
    }
    if let Some(size) = ask.get(size_field) {
        check(is_positive(size), "Invalid dimensions")?;
        body.set("output_dimension", size.raw());
    }
    let encoding = if cohere {
        cohere_fields(ask, input, &mut body)?
    } else {
        voyage_fields(ask, input, &mut body)?
    };
    let common = ["input", "dimensions", "encoding_format", "input_type"];
    // "dimensions" and "output_dimension" never come together.
    let own: &[&str] = if cohere {
        &["output_dimension", "truncate", "embedding_types"]
    } else {
        &["output_dimension", "truncation", "output_dtype"]
    };
    check(ask.only(&[&common, own]), "Unsupported embedding request fields")?;
    let url = if cohere {
        "https://api.cohere.ai/v2/embed"
    } else {
        "https://api.voyageai.com/v1/embeddings"
    };
    let count = if input.is_string() { 1 } else { input.items().count() };
    let alias = ask.req.alias.clone();
    let answer: Answer = Box::new(move |_, raw| {
        read(raw, &alias, cohere, count, encoding)
            .ok_or_else(|| rejected("Invalid embedding response"))
    });
    Ok((post(url, AuthStyle::Bearer, Body::Owned(body.end())), answer))
}

/// Adds Cohere's members and returns the encoding of the vectors.
fn cohere_fields(ask: Ask<'_>, input: Node<'_>, body: &mut Object) -> Refused<&'static str> {
    let mode = match ask.get("input_type") {
        None => Some("search_document"),
        Some(node) => {
            choice(node, &["search_document", "search_query", "classification", "clustering"])
        }
    };
    let Some(mode) = mode else { return refuse("Invalid Cohere input_type") };
    let texts = if input.is_string() {
        Cow::Owned(array([input.raw()]))
    } else {
        Cow::Borrowed(input.raw())
    };
    body.set("texts", texts);
    body.set("input_type", quoted(mode));
    let format = ask.get("encoding_format");
    let types = ask.get("embedding_types");
    if let Some(types) = types {
        check(format.is_none(), "Specify only one encoding parameter")?;
        check(types.is_array(), "Expected a list of embedding types")?;
    }
    let mut encoding = "float";
    if let Some(mut asked) = types.or(format) {
        // The gateway returns exactly one vector per input.
        if asked.is_array() {
            let mut items = asked.items();
            let (Some(only), None) = (items.next(), items.next()) else {
                return refuse("Expected one embedding type");
            };
            asked = only;
        }
        encoding = match choice(asked, &ENCODINGS) {
            Some(encoding) => encoding,
            None => return refuse("Unsupported Cohere embedding type"),
        };
        body.set("embedding_types", array([quoted(encoding)]));
    }
    if let Some(truncate) = ask.get("truncate") {
        let known = choice(truncate, &["NONE", "START", "END"]).is_some();
        check(known, "Invalid truncate")?;
        body.set("truncate", truncate.raw());
    }
    Ok(encoding)
}

fn voyage_fields(ask: Ask<'_>, input: Node<'_>, body: &mut Object) -> Refused<&'static str> {
    let format = ask.get("encoding_format");
    let base64 = format.is_some_and(|n| n.is("base64"));
    check(format.is_none_or(|n| base64 || n.is("float")), "Unsupported encoding_format")?;
    let mut encoding = "float";
    if let Some(node) = ask.get("output_dtype") {
        encoding = match choice(node, &ENCODINGS) {
            Some(kind) if kind != "base64" => kind,
            _ => return refuse("Invalid Voyage output_dtype"),
        };
        body.set("output_dtype", node.raw());
    }
    body.set("input", input.raw());
    let kind = ask.get("input_type");
    let known = kind.is_none_or(|n| choice(n, &["query", "document"]).is_some());
    check(known, "Invalid Voyage input_type")?;
    let truncation = ask.get("truncation");
    check(truncation.is_none_or(|n| n.bool().is_some()), "Invalid truncation")?;
    for (name, node) in
        [("input_type", kind), ("truncation", truncation), ("encoding_format", format)]
    {
        if let Some(node) = node {
            body.set(name, node.raw());
        }
    }
    Ok(if base64 { "base64" } else { encoding })
}

fn read(
    raw: Bytes,
    alias: &str,
    cohere: bool,
    count: usize,
    encoding: &str,
) -> Option<crate::Reply> {
    let text = lenient(raw)?;
    let root = Node::root(&text);
    if !root.is_object() || root.has("error") {
        return None;
    }
    let (vectors, tokens) = if cohere {
        let mut vectors = root.get("embeddings")?;
        if vectors.is_object() {
            vectors = vectors.get(encoding)?;
        } else if !matches!(encoding, "float" | "base64") {
            return None;
        }
        (vectors, root.get("meta")?.get("billed_units")?.get("input_tokens")?)
    } else {
        (root.get("data")?, root.get("usage")?.get("total_tokens")?)
    };
    tokens.count()?;
    if !vectors.is_array() {
        return None;
    }
    let mut indexes = Indexes::new(count);
    let mut rows = Vec::with_capacity(count);
    for (at, row) in vectors.items().enumerate() {
        let (index, vector) = if cohere {
            (at, row)
        } else {
            (indexes.take(row.get("index")?)?, row.get("embedding")?)
        };
        match encoding {
            "base64" => drop(decode(vector)?),
            "int8" | "binary" => drop(byte_width(vector, -128)?),
            "uint8" | "ubinary" => drop(byte_width(vector, 0)?),
            _ => drop(float_width(vector)?),
        }
        rows.push(Row { index, vector: vector.raw().into() });
    }
    if rows.len() != count {
        return None;
    }
    let tokens = tokens.number()?;
    reply(alias, &rows, Some((tokens, tokens)))
}
