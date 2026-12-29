//! Checks and rewrites a batch input. Ported from `batch_input.py` and `prepare` in
//! `batch_contract.py`.
//!
//! The upload is checked once when it arrives and again when a batch is made from it, from the
//! bytes that the provider then has. One line is parsed at a time.

use crate::error::{EVIDENCE, Error, INVALID, Result, evidence, valid};
use crate::text::{digest, get, is_blank, object, only, same, token};
use bytes::Bytes;
use gw_prov_openai::OpenAiChat;
use gw_size::{estimate_tokens, usage_from_messages};
use gw_types::{
    ApiRequest, Destination, Family, JsonText, Operation, PyStyle, Secret, Target, Translator,
    Value, py_dumps,
};
use std::collections::HashSet;
use std::time::Duration;

/// How large a batch may be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Limits {
    /// Of the upload, and again of the rewritten file.
    pub max_file_bytes: usize,
    /// Requests in one file.
    pub max_lines: usize,
}

/// What every line of a batch asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum Endpoint {
    Chat,
    Embeddings,
}

impl Endpoint {
    /// The path, as it is written in the file.
    pub fn path(self) -> &'static str {
        match self {
            Self::Chat => "/v1/chat/completions",
            Self::Embeddings => "/v1/embeddings",
        }
    }

    pub(crate) fn read(path: &str) -> Option<Self> {
        [Self::Chat, Self::Embeddings].into_iter().find(|endpoint| endpoint.path() == path)
    }
}

/// The longest vector of a model, which is also its default.
pub(crate) fn width(upstream: &str) -> u64 {
    if upstream == "text-embedding-3-small" { 1536 } else { 3072 }
}

/// What a whole input may cost at most.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Totals {
    pub requests: u64,
    pub prompt: u64,
    pub completion: u64,
}

pub(crate) struct Upload {
    /// For the provider: its own model name, and row IDs that mean nothing to it.
    pub wire: Bytes,
    /// What every later step compares with. Holds the client's row IDs.
    pub binding: Value,
}

/// The name of the model at the provider, the endpoint of its alias, and whether its input must
/// never be counted too low.
pub(crate) type Lookup<'a> = &'a dyn Fn(&str) -> Option<(&'a str, Endpoint, bool)>;

/// Check a new upload and rewrite it for the provider.
pub(crate) fn upload(data: &[u8], models: Lookup<'_>, limits: Limits) -> Result<Upload> {
    let mut client_ids = Vec::new();
    let mut wire = Vec::with_capacity(data.len());
    let mut encode = |mut row: Value, id: &str, body: Value| -> Result<String> {
        // Different clients often send "row-1". The result of one upload must never pass for
        // the result of another.
        let opaque = format!("fb_{}", token::<16>());
        let key = digest(opaque.as_bytes());
        row.set("custom_id", opaque.into());
        row.set("body", body);
        let line = py_dumps(&row, PyStyle::CompactUnicode).map_err(|_| INVALID)?;
        client_ids.push((key.clone(), Value::from(id)));
        if wire.len() + line.len() + 1 > limits.max_file_bytes {
            return Err(Error::Refused(413, None));
        }
        wire.extend_from_slice(line.as_bytes());
        wire.push(b'\n');
        Ok(key)
    };
    let read = read(data, models, None, limits, &mut encode)?;
    let mut binding = object([
        ("model", read.model.as_str().into()),
        ("endpoint", read.endpoint.path().into()),
        ("digest", digest(&wire).into()),
        ("ids", read.ids.into()),
        ("client_ids", Value::Object(client_ids)),
    ]);
    if !read.vectors.is_empty() {
        binding.set("vectors", Value::Object(read.vectors));
    }
    binding.set("caps", read.caps.into());
    Ok(Upload { wire: wire.into(), binding })
}

/// Check that the provider's bytes are the upload, and count them again.
pub(crate) fn readback(
    data: &[u8],
    binding: &Value,
    models: Lookup<'_>,
    limits: Limits,
) -> Result<Totals> {
    let text = |name: &str| binding.get(name).and_then(Value::as_str).ok_or(EVIDENCE);
    evidence(digest(data) == text("digest")?)?;
    let (upstream, endpoint, strict) = models(text("model")?).ok_or(Error::Failed)?;
    let own = |model: &str| (model == upstream).then_some((upstream, endpoint, strict));
    let expected = Endpoint::read(text("endpoint")?).ok_or(EVIDENCE)?;
    let mut encode = |row: Value, id: &str, body: Value| -> Result<String> {
        // Our own translation of our own output changes nothing.
        valid(row.get("body").is_some_and(|sent| same(sent, &body)))?;
        Ok(digest(id.as_bytes()))
    };
    let read = read(data, &own, Some(expected), limits, &mut encode)?;
    let ids = Value::from(read.ids);
    evidence(binding.get("ids") == Some(&ids))?;
    if let Some(clients) = binding.get("client_ids") {
        let clients = clients.as_object().ok_or(EVIDENCE)?;
        let known: HashSet<&str> = clients.iter().map(|(id, _)| &**id).collect();
        let all = ids.as_array().unwrap_or_default();
        let mut found = all.iter().filter_map(Value::as_str);
        evidence(known.len() == all.len() && found.all(|id| known.contains(id)))?;
    }
    if let Some(vectors) = binding.get("vectors") {
        evidence(same(vectors, &Value::Object(read.vectors)))?;
    }
    let caps = Value::from(read.caps);
    evidence(binding.get("caps").is_none_or(|known| *known == caps))?;
    Ok(read.totals)
}

struct Read {
    model: String,
    endpoint: Endpoint,
    ids: Vec<Value>,
    caps: Vec<Value>,
    vectors: Vec<(String, Value)>,
    totals: Totals,
}

/// `encode` gets the row, the client's row ID and the translated body, and returns the digest of
/// the row ID that the provider sees.
fn read(
    data: &[u8],
    models: Lookup<'_>,
    expected: Option<Endpoint>,
    limits: Limits,
    encode: &mut dyn FnMut(Value, &str, Value) -> Result<String>,
) -> Result<Read> {
    const TOO_LARGE: Error = Error::Refused(413, None);
    if data.len() > limits.max_file_bytes {
        return Err(TOO_LARGE);
    }
    let mut seen = HashSet::new();
    let mut found: Option<(String, Endpoint, Chat)> = None;
    let (mut ids, mut caps, mut vectors) = (Vec::new(), Vec::new(), Vec::new());
    let mut totals = Totals { requests: 0, prompt: 0, completion: 0 };
    // Python checks the whole file for syntax and size before it looks at what a batch supports.
    let mut unsupported = false;
    for (at, line) in data.split_inclusive(|&b| b == b'\n').enumerate() {
        if at >= limits.max_lines {
            return Err(TOO_LARGE);
        }
        let text = JsonText::client(Bytes::copy_from_slice(line)).map_err(|_| INVALID)?;
        let row = text.value();
        valid(crate::text::exactly(&row, &["custom_id", "method", "url", "body"]))?;
        let member = |name: &str| row.get(name).and_then(Value::as_str).ok_or(INVALID);
        let id = member("custom_id")?.to_owned();
        let url = Endpoint::read(member("url")?).ok_or(INVALID)?;
        valid(!is_blank(&id) && member("method")? == "POST" && !seen.contains(&id))?;
        let body = row.get("body").ok_or(INVALID)?;
        let alias = body.get("model").and_then(Value::as_str).ok_or(INVALID)?;
        let (upstream, own, strict) = models(alias).filter(|_| !is_blank(alias)).ok_or(INVALID)?;
        valid(expected.is_none_or(|endpoint| endpoint == url))?;
        if let Some((model, endpoint, _)) = &found {
            valid(alias == model && url == *endpoint)?;
        } else {
            found = Some((alias.to_owned(), url, Chat::new(upstream)?));
        }
        let Some((_, _, chat)) = &found else { return Err(INVALID) };
        let long = id.chars().count() > 128;
        valid(expected.is_some() || !long)?;
        let payload = match url {
            Endpoint::Chat => {
                let span = text.member("body").ok_or(INVALID)?;
                chat.translate(text.bytes().slice(span), body, alias)?
            }
            Endpoint::Embeddings => embeddings(body, upstream)?,
        };
        let size = if own == url && !long { measure(&payload, url, strict) } else { None };
        let vector = shape(&payload, upstream).filter(|_| url == Endpoint::Embeddings);
        let key = encode(row, &id, payload)?;
        seen.insert(id);
        let (Some((prompt, cap)), true) =
            (size, vector.as_ref().is_none_or(|(_, size)| *size <= width(upstream)))
        else {
            unsupported = true;
            continue;
        };
        if let Some((encoding, size)) = vector {
            vectors.push((key.clone(), Value::Array(vec![encoding.into(), size.into()])));
        }
        ids.push(key.into());
        caps.push(cap.into());
        totals.requests += 1;
        totals.prompt = totals.prompt.checked_add(prompt).ok_or(INVALID)?;
        totals.completion += cap;
    }
    let (model, endpoint, _) = found.filter(|_| !unsupported).ok_or(INVALID)?;
    Ok(Read { model, endpoint, ids, caps, vectors, totals })
}

/// The translator of ordinary Chat requests, so that a line of a batch follows the same rules.
struct Chat {
    translator: OpenAiChat,
    target: Target,
}

/// These belong to the gateway or to one request on its own, even when null.
const CONTROLS: [&str; 8] = [
    "stream_options",
    "api_key",
    "metadata",
    "disable_fallbacks",
    "num_retries",
    "max_retries",
    // The translator would drop these two.
    "source",
    "trace_id",
];

impl Chat {
    fn new(upstream: &str) -> Result<Self> {
        let target = Target {
            family: Family("openai"),
            model: upstream.to_owned(),
            // Nothing is sent. The translator only wants to know that there is one.
            key: Secret::new("unused"),
            destination: Destination::Fixed,
            timeout: Duration::from_secs(1),
            replicas: Vec::new(),
        };
        Ok(Self { translator: OpenAiChat::new("openai").ok_or(Error::Failed)?, target })
    }

    fn translate(&self, raw: Bytes, body: &Value, alias: &str) -> Result<Value> {
        let members = body.as_object().ok_or(INVALID)?;
        valid(members.iter().all(|(name, value)| {
            !CONTROLS.contains(&&**name)
                && !value.is_null()
                && (name != "stream" || *value == Value::Bool(false))
        }))?;
        let request = ApiRequest {
            op: Operation::Chat,
            alias: alias.into(),
            stream: false,
            text: JsonText::client(raw).map_err(|_| INVALID)?,
            upload: None,
            headers: Vec::new(),
        };
        let made = self.translator.prepare(&request, &self.target).map_err(|_| INVALID)?;
        let made = JsonText::client(made.out.body.to_bytes()).map_err(|_| INVALID)?;
        let Value::Object(members) = made.value() else { return Err(INVALID) };
        // Python writes the model and the messages first.
        let rank = |name: &str| match name {
            "model" => 0,
            "messages" => 1,
            _ => 2,
        };
        let mut members = members;
        members.sort_by_key(|(name, _)| rank(name));
        Ok(Value::Object(members))
    }
}

/// `_embeddings` for OpenAI. Wider than what a batch supports, as in Python.
fn embeddings(body: &Value, upstream: &str) -> Result<Value> {
    valid(only(body, &["input", "encoding_format", "user", "model", "dimensions"]))?;
    let index = |v: &Value| v.as_number().is_some_and(|n| n.is_int() && !negative(n.as_str()));
    let text = |v: &Value| v.as_str().is_some_and(|text| !text.is_empty());
    let list = |v: &Value, test: &dyn Fn(&Value) -> bool| {
        v.as_array().is_some_and(|items| !items.is_empty() && items.iter().all(test))
    };
    let indexes = |v: &Value| list(v, &index);
    let input = body.get("input").ok_or(INVALID)?;
    valid(text(input) || list(input, &text) || indexes(input) || list(input, &indexes))?;
    valid(body.get("dimensions").is_none_or(|v| index(v) && !zero(v)))?;
    valid(body.get("user").is_none_or(text))?;
    let format = body.get("encoding_format");
    valid(format.is_none_or(|v| matches!(v.as_str(), Some("float" | "base64"))))?;
    let mut payload = body.clone();
    payload.set("model", upstream.into());
    Ok(payload)
}

fn negative(number: &str) -> bool {
    number.starts_with('-') && number != "-0"
}

fn zero(value: &Value) -> bool {
    value.as_u64() == Some(0)
}

/// Encoding and length of the vector, if the line chose either.
fn shape(body: &Value, upstream: &str) -> Option<(String, u64)> {
    let (size, encoding) = (body.get("dimensions"), body.get("encoding_format"));
    if size.is_none() && encoding.is_none() {
        return None;
    }
    let encoding = encoding.and_then(Value::as_str).unwrap_or("float");
    // More than 64 bits is certainly too long.
    Some((encoding.to_owned(), size.map_or(width(upstream), |v| v.as_u64().unwrap_or(u64::MAX))))
}

/// Prompt tokens and the cap on output, or `None` if a batch doesn't support this line. `strict`
/// never counts less input than the provider bills: one token for each byte.
fn measure(body: &Value, endpoint: Endpoint, strict: bool) -> Option<(u64, u64)> {
    if endpoint == Endpoint::Embeddings {
        // One vector for each line, and no user of the client's choice.
        let input = body.get("input")?.as_str()?;
        let fine = only(body, &["input", "model", "encoding_format", "dimensions"])
            && !is_blank(input)
            && input.len() <= 8192;
        let tokens = || if strict { input.len() as u64 } else { estimate_tokens(input).max(1) };
        return fine.then(|| (tokens(), 0));
    }
    const CAPS: [&str; 2] = ["max_completion_tokens", "max_tokens"];
    let mut caps = CAPS.iter().filter_map(|name| body.get(name));
    let (Some(cap), None) = (caps.next(), caps.next()) else { return None };
    let cap = cap.as_number().filter(|n| n.is_int())?.as_u64()?;
    let messages = body.get("messages")?.as_array()?;
    let plain = |message: &Value| {
        crate::text::exactly(message, &["role", "content"])
            && get(message, "content").is_some_and(|content| content.as_str().is_some())
            && message
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|role| matches!(role, "user" | "system" | "assistant"))
    };
    let fine = only(body, &["model", "messages", "max_tokens", "max_completion_tokens", "stream"])
        && (1..=4096).contains(&cap)
        && messages.iter().all(plain);
    if !fine {
        return None;
    }
    if strict {
        let length = py_dumps(body, PyStyle::DefaultUnicode).ok()?.len() as u64;
        return Some((gw_size::text_ceiling(length), cap));
    }
    Some((usage_from_messages(messages).ok()?, cap))
}

/// What the client uploaded, made from the provider's bytes: its own row IDs and model name.
/// Call it only with bytes whose digest was compared.
pub(crate) fn public(wire: &[u8], binding: &Value, limit: usize) -> Result<Vec<u8>> {
    let model = binding.get("model").ok_or(EVIDENCE)?;
    let clients = binding.get("client_ids").map(crate::text::index);
    let mut out = Vec::with_capacity(wire.len());
    for line in wire.split_inclusive(|&b| b == b'\n') {
        let text = JsonText::client(Bytes::copy_from_slice(line)).map_err(|_| Error::Failed)?;
        let mut row = text.value();
        let mut body = row.get("body").cloned().ok_or(Error::Failed)?;
        body.set("model", model.clone());
        if let Some(clients) = &clients {
            let id = row.get("custom_id").and_then(Value::as_str).ok_or(Error::Failed)?;
            let client = *clients.get(&*digest(id.as_bytes())).ok_or(Error::Failed)?;
            row.set("custom_id", client.clone());
        }
        row.set("body", body);
        let line = py_dumps(&row, PyStyle::CompactUnicode).map_err(|_| Error::Failed)?;
        if out.len() + line.len() + 1 > limit {
            return Err(Error::Refused(413, None));
        }
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    Ok(out)
}
