//! Gemini and Vertex text embeddings (`google_embeddings.py`), which follow LiteLLM 1.105.1.

use crate::node::Node;
use crate::request::{Answer, Ask, Refused, check, choice, is_positive, post, refuse, rejected};
use crate::text::{Object, array, filled, is_filled, quoted};
use crate::vectors::{Row, float_width, lenient, pack, reply};
use bytes::Bytes;
use gw_types::{AuthStyle, Body, Destination, Outbound};

const TASKS: [&str; 8] = [
    "RETRIEVAL_DOCUMENT",
    "RETRIEVAL_QUERY",
    "SEMANTIC_SIMILARITY",
    "CLASSIFICATION",
    "CLUSTERING",
    "QUESTION_ANSWERING",
    "FACT_VERIFICATION",
    "CODE_RETRIEVAL_QUERY",
];

/// The title is sent once per input. The copies are bounded apart from the request's own size.
const MAX_REPEATED_TITLE_BYTES: usize = 4 * 1024 * 1024;

/// `(?:gemini-embedding-|text-(?:multilingual-)?embedding-|embedding-|textembedding-gecko@)`
/// and then `[a-zA-Z0-9][a-zA-Z0-9_.-]*`.
pub(crate) fn is_embedding_model(model: &str) -> bool {
    [
        "gemini-embedding-",
        "text-embedding-",
        "text-multilingual-embedding-",
        "embedding-",
        "textembedding-gecko@",
    ]
    .iter()
    .filter_map(|prefix| model.strip_prefix(prefix))
    .any(|rest| {
        rest.starts_with(|c: char| c.is_ascii_alphanumeric())
            && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    })
}

/// `[A-Za-z0-9._~+/-]+=*`
fn is_token(key: &str) -> bool {
    let body = key.trim_end_matches('=');
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_alphanumeric() || b"._~+/-".contains(&b))
}

/// `[a-z][a-z0-9-]{4,28}[a-z0-9]`, or a number of up to 19 digits that doesn't start with 0.
fn is_project(name: &str) -> bool {
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        return !name.starts_with('0')
            && name.len() <= 19
            && name.bytes().all(|b| b.is_ascii_digit());
    }
    (6..=30).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `[a-z]+-[a-z]+[1-9][0-9]*`, short enough for a DNS label with `-aiplatform`.
fn is_region(name: &str) -> bool {
    let Some((area, rest)) = name.split_once('-') else { return false };
    let zone = rest.trim_end_matches(|c: char| c.is_ascii_digit());
    let number = rest.get(zone.len()..).unwrap_or_default();
    let letters = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase());
    name.len() + "-aiplatform".len() <= 63
        && letters(area)
        && letters(zone)
        && number.starts_with(|c: char| ('1'..='9').contains(&c))
}

pub(crate) fn build(ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
    let vertex = match ask.target.family.0 {
        "gemini" => false,
        "vertex" => true,
        _ => return refuse("Unsupported embedding provider"),
    };
    let model = &ask.target.model;
    check(is_filled(&ask.req.alias) && is_embedding_model(model), "Invalid embedding model")?;
    let key = if vertex { is_token(ask.target.key.expose()) } else { ask.has_key() };
    check(key, "Invalid credential")?;
    let (body, count) = payload(ask, vertex)?;
    let (url, auth) = if vertex {
        let (project, location) = match &ask.target.destination {
            Destination::Vertex { project, location } => (project.as_str(), location.as_str()),
            _ => ("", ""),
        };
        check(is_project(project), "Invalid Vertex project")?;
        check(is_region(location), "Invalid Vertex region")?;
        let url = format!(
            "https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/\
             {location}/publishers/google/models/{model}:predict"
        );
        (url, AuthStyle::Bearer)
    } else {
        let method = if count == 1 { "embedContent" } else { "batchEmbedContents" };
        let host = "https://generativelanguage.googleapis.com/v1beta/models";
        (format!("{host}/{model}:{method}"), AuthStyle::GoogApiKey)
    };
    let alias = ask.req.alias.clone();
    let base64 = ask.get("encoding_format").is_some_and(|n| n.is("base64"));
    let answer: Answer = Box::new(move |_, raw| {
        read(raw, &alias, vertex, count, base64)
            .ok_or_else(|| rejected("Invalid embedding response"))
    });
    Ok((post(url, auth, Body::Owned(body)), answer))
}

fn payload(ask: Ask<'_>, vertex: bool) -> Refused<(Bytes, usize)> {
    let known = ["input", "encoding_format", "dimensions", "task_type", "input_type", "title"];
    check(ask.only(&[&known]), "Unsupported embedding request fields")?;
    let format = ask.get("encoding_format");
    let known = format.is_none_or(|n| n.is("float") || n.is("base64"));
    check(known, "Unsupported encoding_format")?;
    let texts: Vec<Node<'_>> = match ask.get("input") {
        Some(input) if input.is_string() => vec![input],
        Some(input) => input.items().collect(),
        None => Vec::new(),
    };
    check(!texts.is_empty() && texts.iter().all(|t| filled(*t)), "Expected nonempty text input")?;
    let model = &ask.target.model;
    if vertex && model.starts_with("gemini-embedding-") && texts.len() > 1 {
        return refuse("Vertex Gemini embeddings require one text per request");
    }
    let size = ask.get("dimensions");
    check(size.is_none_or(is_positive), "Invalid dimensions")?;
    let (task, input) = (ask.get("task_type"), ask.get("input_type"));
    let chosen = task.or(input).map(|n| choice(n, &TASKS));
    if chosen == Some(None) || input.is_some_and(|n| Some(choice(n, &TASKS)) != chosen) {
        return refuse("Invalid embedding task");
    }
    let task = chosen.flatten();
    let title = match ask.get("title") {
        None => None,
        Some(title) => {
            check(task == Some("RETRIEVAL_DOCUMENT"), "Expected a retrieval document title")?;
            Some(repeated_title(title, texts.len())?)
        }
    };

    let options = |mut item: Object| {
        if let Some(task) = task {
            item.set(if vertex { "task_type" } else { "taskType" }, quoted(task));
        }
        if let Some(title) = &title {
            item.set("title", title);
        }
        item
    };
    if vertex {
        let instances = texts.iter().map(|t| options(Object::new().with("content", t.raw())).end());
        let mut body = Object::new().with("instances", array(instances));
        if let Some(size) = size {
            let size = Object::new().with("outputDimensionality", size.raw()).end();
            body.set("parameters", size);
        }
        return Ok((body.end(), texts.len()));
    }
    let model = quoted(&format!("models/{model}"));
    let mut requests = texts.iter().map(|text| {
        let part = Object::new().with("text", text.raw()).end();
        let content = Object::new().with("parts", array([part])).end();
        let mut item = options(Object::new().with("model", &model).with("content", content));
        if let Some(size) = size {
            item.set("outputDimensionality", size.raw());
        }
        item.end()
    });
    let body = match texts.len() {
        1 => requests.next().unwrap_or_default(),
        _ => Object::new().with("requests", array(requests)).end(),
    };
    Ok((body, texts.len()))
}

/// The title as JSON, if its copies stay within the limit.
fn repeated_title(title: Node<'_>, count: usize) -> Refused<String> {
    let Some(text) = title.text().filter(|t| is_filled(t)) else {
        return refuse("Expected a retrieval document title and text inputs");
    };
    // Written anew, because escapes in the client's text could multiply its size.
    let text = quoted(&text);
    let fits = text
        .len()
        .checked_mul(count.saturating_sub(1))
        .is_some_and(|size| size <= MAX_REPEATED_TITLE_BYTES);
    check(fits, "Repeated embedding titles exceed the batch byte limit")?;
    Ok(text)
}

/// A count of up to 31 bits. Vertex can write whole counts as floats. `None` is a bad value.
fn tokens(node: Option<Node<'_>>) -> Option<Option<i64>> {
    let Some(node) = node.filter(|n| !n.is_null()) else { return Some(None) };
    let count = match node.int() {
        Some(count) => i64::try_from(count).ok()?,
        None => {
            let value = node.number()?.parse::<f64>().ok()?;
            let whole = value.fract() == 0.0 && (0.0..=f64::from(i32::MAX)).contains(&value);
            if whole { value as i64 } else { return None }
        }
    };
    in_range(count).then_some(Some(count))
}

fn in_range(count: i64) -> bool {
    (0..=i64::from(i32::MAX)).contains(&count)
}

fn read(raw: Bytes, alias: &str, vertex: bool, count: usize, base64: bool) -> Option<crate::Reply> {
    let text = lenient(raw)?;
    let root = Node::root(&text);
    if !root.is_object() || root.has("error") {
        return None;
    }
    let single = !vertex && count == 1;
    let found: Vec<Node<'_>> = if single {
        vec![root.get("embedding")?]
    } else {
        let list = root.get(if vertex { "predictions" } else { "embeddings" })?;
        list.items().collect()
    };
    if found.len() != count {
        return None;
    }
    let mut width = None;
    let mut rows = Vec::with_capacity(count);
    // The sum over all rows, as long as each one has a count.
    let mut sum = Some(0i64);
    for (index, row) in found.into_iter().enumerate() {
        let embedding = if vertex { row.get("embeddings")? } else { row };
        let vector = embedding.get("values")?;
        let found = float_width(vector)?;
        if *width.get_or_insert(found) != found {
            return None;
        }
        if vertex {
            let count = match embedding.get("statistics") {
                None => None,
                Some(stats) if stats.is_object() => tokens(stats.get("token_count"))?,
                Some(_) => return None,
            };
            sum = sum.zip(count).and_then(|(a, b)| a.checked_add(b));
        }
        let vector = if base64 {
            // Google sends lists. OpenAI's clients expect little-endian floats.
            format!("\"{}\"", pack(vector)?).into_bytes().into()
        } else {
            vector.raw().into()
        };
        rows.push(Row { index, vector });
    }
    let usage = if vertex {
        if sum.is_some_and(|n| !in_range(n)) {
            return None;
        }
        sum.map(|n| (n, n))
    } else {
        let (prompt, total) = match root.get("usageMetadata") {
            None => (None, None),
            Some(usage) if usage.is_object() => {
                (tokens(usage.get("promptTokenCount"))?, tokens(usage.get("totalTokenCount"))?)
            }
            Some(_) => return None,
        };
        let pair = prompt.or(total).zip(total.or(prompt));
        if pair.is_some_and(|(prompt, total)| total < prompt) {
            return None;
        }
        pair
    };
    let usage = usage.map(|(prompt, total)| (prompt.to_string(), total.to_string()));
    reply(alias, &rows, usage.as_ref().map(|(prompt, total)| (prompt.as_str(), total.as_str())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for (model, want) in [
            ("gemini-embedding-001", true),
            ("text-multilingual-embedding-002", true),
            ("textembedding-gecko@003", true),
            ("embedding-", false),
            ("embedding-_a", false),
            ("gemini-embedding-1/x", false),
            ("gemini-2.5-pro", false),
        ] {
            assert_eq!(is_embedding_model(model), want, "{model}");
        }
        assert!(is_token("ya29.a-b_c==") && !is_token("==") && !is_token("a=b") && !is_token("é"));
        assert!(is_project("golden-project") && is_project("123") && !is_project("0123"));
        assert!(
            !is_project("abcde") && !is_project("abcdef-") && !is_project("12345678901234567890")
        );
        assert!(is_region("us-central1") && is_region("europe-west10") && !is_region("us-east"));
        assert!(!is_region("global") && !is_region("us-east01") && !is_region("us-e-ast1"));
    }
}
