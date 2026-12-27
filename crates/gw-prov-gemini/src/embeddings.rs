//! Text embeddings: `embedContent` and `batchEmbedContents` on AI Studio, `predict` on Vertex.

use crate::Host;
use crate::chat::{plain_key, token_key, vertex_base};
use crate::json::{
    Bad, J, Members, R, Str, find, obj, only, parse, parse_checked, utf8, whole, write_str,
};
use base64::Engine;
use bytes::Bytes;
use gw_size::estimate_tokens;
use gw_types::{
    ApiRequest, AuthStyle, Body, BufferedReply, Call, GatewayError, Operation, Outbound, Outcome,
    Prepared, PromptBound, Proof, ReplyHead, ReplyReader, State, StreamStage, Target, TokenUsage,
    Translator, UnitKind,
};
use std::borrow::Cow;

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
/// The title is sent once per input. This bounds the copies, not the client's own request.
const MAX_TITLES: usize = 4 * 1024 * 1024;
const INVALID: &str = "Invalid embedding response";

/// Embeddings of family `gemini` or `vertex`.
#[derive(Clone, Copy, Debug)]
pub struct Embeddings {
    vertex: bool,
}

impl Embeddings {
    /// A translator for AI Studio or Vertex AI. Vertex Express has no embeddings, so `None`.
    #[must_use]
    pub const fn new(host: Host) -> Option<Self> {
        match host {
            Host::Developer => Some(Self { vertex: false }),
            Host::Vertex => Some(Self { vertex: true }),
            Host::Express => None,
        }
    }
}

fn known(model: &str) -> bool {
    let prefixes = [
        "gemini-embedding-",
        "text-multilingual-embedding-",
        "text-embedding-",
        "embedding-",
        "textembedding-gecko@",
    ];
    prefixes.iter().filter_map(|prefix| model.strip_prefix(prefix)).any(|name| {
        name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    })
}

/// Python's `not text.strip()`. It also strips four separators Rust doesn't call whitespace.
fn blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}'))
}

fn text<'j, 'a>(value: Option<&'j J<'a>>) -> Option<&'j Str<'a>> {
    value.and_then(|value| value.str().ok()).filter(|text| !blank(&text.decode()))
}

/// What admission counts: tokens of text, or the given token IDs.
fn units(input: Option<&J<'_>>) -> Option<u64> {
    let ids = |value: &J<'_>| match value {
        J::Arr(items) if !items.is_empty() => items
            .iter()
            .all(|item| item.int().is_some_and(|n| !n.starts_with('-') || n == "-0"))
            .then_some(items.len() as u64),
        _ => None,
    };
    let estimate = |text: &Str<'_>| estimate_tokens(&text.decode());
    let count = match input? {
        J::Str(text) => estimate(text),
        J::Arr(items) if !items.is_empty() => {
            if let Some(count) = ids(&J::Arr(items.clone())) {
                count
            } else if items.iter().all(|item| matches!(item, J::Str(text) if !text.is_empty())) {
                items.iter().filter_map(|item| item.str().ok()).map(estimate).sum()
            } else {
                items.iter().map(ids).sum::<Option<u64>>()?
            }
        }
        _ => return None,
    };
    (count > 0).then_some(count)
}

fn check_title(title: Option<&J<'_>>, count: usize) -> Result<(), &'static str> {
    let title = text(title).ok_or("Expected a retrieval document title and text inputs")?;
    let copies = count.saturating_sub(1);
    let small = |size: usize| size.saturating_mul(copies) <= MAX_TITLES;
    // Quotes included, as JSON holds it.
    if copies == 0 || small(title.len()) && small(title.clone().canonical().raw().len() + 2) {
        Ok(())
    } else {
        Err("Repeated embedding titles exceed the batch byte limit")
    }
}

/// The provider's body and the number of inputs.
fn encode(body: &Members<'_>, model: &str, vertex: bool) -> Result<(String, usize), &'static str> {
    if !only(
        body,
        &["model", "input", "encoding_format", "dimensions", "task_type", "input_type", "title"],
    ) {
        return Err("Unsupported embedding request fields");
    }
    if find(body, "encoding_format").is_some_and(|f| !f.is("float") && !f.is("base64")) {
        return Err("Unsupported encoding_format");
    }
    let input = find(body, "input");
    let texts: &[J<'_>] = match input {
        Some(J::Arr(items)) => items,
        Some(single @ J::Str(_)) => std::slice::from_ref(single),
        _ => &[],
    };
    if texts.is_empty() || !texts.iter().all(|item| text(Some(item)).is_some()) {
        return Err("Expected nonempty text input");
    }
    if vertex && model.starts_with("gemini-embedding-") && texts.len() > 1 {
        return Err("Vertex Gemini embeddings require one text per request");
    }
    let size = find(body, "dimensions");
    if size.is_some_and(|size| size.positive().is_none()) {
        return Err("Invalid dimensions");
    }
    let (task, input_type) = (find(body, "task_type"), find(body, "input_type"));
    let task = if task.is_some() || input_type.is_some() {
        let chosen = task.or(input_type).and_then(|task| TASKS.iter().find(|name| task.is(name)));
        let Some(chosen) = chosen else { return Err("Invalid embedding task") };
        if input_type.is_some_and(|other| !other.is(chosen)) {
            return Err("Invalid embedding task");
        }
        Some(*chosen)
    } else {
        None
    };
    let title = find(body, "title");
    if title.is_some() {
        if task != Some("RETRIEVAL_DOCUMENT") {
            return Err("Expected a retrieval document title");
        }
        check_title(title, texts.len())?;
    }

    let mut options = Members::new();
    if let Some(task) = task {
        options.push((
            Str::lit(if vertex { "task_type" } else { "taskType" }),
            J::Str(Str::lit(task)),
        ));
    }
    if let Some(title) = title {
        options.push((Str::lit("title"), title.clone()));
    }
    let size = size.map(|size| (Str::lit("outputDimensionality"), size.clone()));
    let mut requests = Vec::with_capacity(texts.len());
    for input in texts {
        let mut request = if vertex {
            vec![(Str::lit("content"), input.clone())]
        } else {
            let parts = J::Arr(vec![obj([("text", input.clone())])]);
            vec![
                (Str::lit("model"), J::Str(Str::text(&format!("models/{model}")))),
                (Str::lit("content"), obj([("parts", parts)])),
            ]
        };
        request.extend(options.iter().cloned());
        if !vertex {
            request.extend(size.clone());
        }
        requests.push(J::Obj(request));
    }
    let count = requests.len();
    let payload = if vertex {
        let mut payload = obj([("instances", J::Arr(requests))]);
        if let Some(size) = size {
            payload.put("parameters", J::Obj(vec![size]));
        }
        payload
    } else if count == 1 {
        requests.pop().unwrap_or(J::Null)
    } else {
        obj([("requests", J::Arr(requests))])
    };
    let mut out = String::new();
    payload.write(&mut out).map_err(|Bad| "Invalid embedding request")?;
    Ok((out, count))
}

impl Translator for Embeddings {
    fn supports(&self, model: &str) -> bool {
        known(model)
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let refuse = GatewayError::unsupported;
        let bytes = req.text.bytes();
        let source = simdutf8::basic::from_utf8(bytes).map_err(|_| refuse("Expected JSON"))?;
        let Ok(J::Obj(body)) = parse_checked(source) else {
            return Err(refuse("Invalid embedding model"));
        };
        if !matches!(find(&body, "stream"), None | Some(J::Bool(false))) {
            return Err(refuse("Invalid stream option"));
        }
        let units = units(find(&body, "input"))
            .ok_or_else(|| refuse("Cannot determine reservation units"))?;
        let model = &*target.model;
        if text(find(&body, "model")).is_none() || !known(model) {
            return Err(refuse("Invalid embedding model"));
        }
        let key = target.key.expose();
        if !(if self.vertex { token_key(key) } else { plain_key(key) }) {
            return Err(refuse("Invalid credential"));
        }
        let (content, count) = encode(&body, model, self.vertex).map_err(refuse)?;
        let url = if self.vertex {
            let base = vertex_base(&target.destination)?;
            format!("{base}/publishers/google/models/{model}:predict")
        } else {
            let method = if count == 1 { "embedContent" } else { "batchEmbedContents" };
            format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:{method}")
        };
        Ok(Prepared {
            out: Outbound {
                url,
                headers: vec![
                    ("content-type", "application/json".to_owned()),
                    ("accept", "*/*".to_owned()),
                ],
                auth: if self.vertex { AuthStyle::Bearer } else { AuthStyle::GoogApiKey },
                body: Body::Owned(content.into()),
            },
            call: Call {
                op: Operation::Embeddings,
                alias: req.alias.clone(),
                family: target.family,
                upstream_model: model.into(),
                stream: false,
                prompt_tokens: units,
                completion_tokens: 0,
                bound: PromptBound::default(),
                requested_output: None,
                full_input: None,
                units: Some((UnitKind::Tokens, units)),
            },
            reply: Box::new(Reply {
                alias: req.alias.to_string(),
                vertex: self.vertex,
                count,
                base64: find(&body, "encoding_format").is_some_and(|f| f.is("base64")),
            }),
        })
    }
}

struct Reply {
    alias: String,
    vertex: bool,
    count: usize,
    base64: bool,
}

/// Python's `_tokens`: an integer below 2^31. Vertex can send it as `3.0`.
fn tokens(value: Option<&J<'_>>) -> R<Option<u64>> {
    let number = match value {
        None | Some(J::Null) => return Ok(None),
        Some(J::Num(number)) => number,
        Some(_) => return Err(Bad),
    };
    let count = if whole(number) {
        if number == "-0" { 0 } else { number.parse().map_err(|_| Bad)? }
    } else {
        let float: f64 = number.parse().map_err(|_| Bad)?;
        if !(float.fract() == 0.0 && (0.0..=2_147_483_647.0).contains(&float)) {
            return Err(Bad);
        }
        float as u64
    };
    if count <= 0x7fff_ffff { Ok(Some(count)) } else { Err(Bad) }
}

/// Append one vector. Numbers keep their text.
fn vector(values: &[J<'_>], base64: bool, out: &mut String) -> R<()> {
    let number = |value: &J<'_>| -> R<f64> {
        let J::Num(text) = value else { return Err(Bad) };
        text.parse::<f64>().ok().filter(|x| x.is_finite()).ok_or(Bad)
    };
    if base64 {
        let mut bytes = Vec::with_capacity(values.len() * 4);
        for value in values {
            let small = number(value)? as f32;
            // `struct.pack` refuses what a float32 can't hold.
            if !small.is_finite() {
                return Err(Bad);
            }
            bytes.extend_from_slice(&small.to_le_bytes());
        }
        out.push('"');
        base64::engine::general_purpose::STANDARD.encode_string(bytes, out);
        out.push('"');
        return Ok(());
    }
    out.push('[');
    for (i, value) in values.iter().enumerate() {
        number(value)?;
        if i > 0 {
            out.push(',');
        }
        let J::Num(text) = value else { return Err(Bad) };
        let text: &Cow<'_, str> = text;
        out.push_str(if text == "-0" { "0" } else { text });
    }
    out.push(']');
    Ok(())
}

impl Reply {
    fn read(&self, body: &J<'_>) -> R<(String, Proof)> {
        if body.get("error")?.is_some() {
            return Err(Bad);
        }
        let rows = if self.vertex {
            body.at("predictions")?.arr()?
        } else if self.count == 1 {
            std::slice::from_ref(body.at("embedding")?)
        } else {
            body.at("embeddings")?.arr()?
        };
        if rows.len() != self.count {
            return Err(Bad);
        }
        let mut out = String::from("{\"object\":\"list\",\"model\":");
        write_str(&Str::text(&self.alias), &mut out, true)?;
        out.push_str(",\"data\":[");
        let mut length = None;
        // The sum, as long as every row reports a count.
        let mut counted = Some(0u64);
        for (i, row) in rows.iter().enumerate() {
            let embedding = if self.vertex { row.at("embeddings")? } else { row };
            let values = embedding.at("values")?.arr()?;
            if values.is_empty() || *length.get_or_insert(values.len()) != values.len() {
                return Err(Bad);
            }
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!("{{\"object\":\"embedding\",\"index\":{i},\"embedding\":"));
            vector(values, self.base64, &mut out)?;
            out.push('}');
            if self.vertex {
                let count = match embedding.get("statistics")? {
                    Some(statistics) => tokens(statistics.get("token_count")?)?,
                    None => None,
                };
                counted = counted.zip(count).map(|(sum, count)| sum + count);
            }
        }
        out.push(']');
        let (prompt, total) = if self.vertex {
            if counted.is_some_and(|sum| sum > 0x7fff_ffff) {
                return Err(Bad);
            }
            (counted, counted)
        } else {
            let (prompt, total) = match body.get("usageMetadata")? {
                Some(usage) => (
                    tokens(usage.get("promptTokenCount")?)?,
                    tokens(usage.get("totalTokenCount")?)?,
                ),
                None => (None, None),
            };
            (prompt.or(total), total.or(prompt))
        };
        let mut proof = Proof::Unknown;
        if let (Some(prompt), Some(total)) = (prompt, total) {
            if total < prompt {
                return Err(Bad);
            }
            out.push_str(&format!(
                ",\"usage\":{{\"prompt_tokens\":{prompt},\"total_tokens\":{total}}}"
            ));
            // Two different counts leave open which one is billed.
            if prompt == total {
                proof = Proof::Final(TokenUsage { prompt, ..TokenUsage::default() });
            }
        }
        out.push('}');
        Ok((out, proof))
    }
}

impl ReplyReader for Reply {
    fn buffered(
        self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        let read = || self.read(&parse(utf8(&body).ok_or(Bad)?)?);
        let (text, proof) = read().map_err(|_| GatewayError::provider(502, INVALID))?;
        Ok(BufferedReply {
            status: head.status,
            mime: "application/json",
            body: text.into(),
            outcome: Outcome { state: State::Complete, status: Some(head.status), proof },
        })
    }

    fn stream(self: Box<Self>, _: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(NoStream)
    }
}

/// Embeddings are never streamed.
struct NoStream;

impl NoStream {
    fn error() -> GatewayError {
        GatewayError::provider(502, INVALID)
    }
}

impl StreamStage for NoStream {
    fn feed(&mut self, _: &[u8], _: &mut Vec<u8>) -> Result<(), GatewayError> {
        Err(Self::error())
    }
    fn finish(&mut self, _: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        Err(Self::error())
    }
    fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {}
}
