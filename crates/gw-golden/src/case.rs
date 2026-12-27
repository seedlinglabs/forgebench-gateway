//! Loading cases. The file format is in FORMAT.md.

use crate::json::{self, Value};
use base64::Engine;
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct LoadError {
    pub file: PathBuf,
    pub what: String,
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.file.display(), self.what)
    }
}

impl std::error::Error for LoadError {}

pub type Headers = Vec<(String, String)>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Accounting {
    /// A SQLite budget with prices. `held` and `charged` are real.
    Policy,
    /// Calls and outcomes were observed. There is no price.
    Hooks,
    /// Nothing was metered.
    None,
}

/// A key the case registers before the request.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Client {
    pub key: String,
    pub client: String,
    pub models: Vec<String>,
    pub operations: Option<Vec<String>>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ClientRequest {
    pub method: String,
    /// With its query.
    pub path: String,
    pub headers: Headers,
    pub body: Vec<u8>,
}

/// What a provider received.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Sent {
    pub method: String,
    pub url: String,
    /// Lowercase names. The credential header is included.
    pub headers: Headers,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    Clean,
    /// The connection is lost after the last chunk.
    Cut,
    /// Nothing more arrives.
    Idle,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Reply {
    Answer {
        status: u16,
        headers: Headers,
        chunks: Vec<Vec<u8>>,
        end: End,
    },
    /// No response: `connect`, `connect_timeout`, `write`, `read` or `read_timeout`.
    Fail(String),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Exchange {
    pub expect: Sent,
    pub reply: Reply,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Response {
    pub status: u16,
    pub headers: Headers,
    /// The whole body. For a stream, every write joined.
    pub body: Vec<u8>,
    /// False when the gateway broke off the connection.
    pub clean: bool,
}

/// `Call` of INTERFACES.md section 5, with plain types.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Call {
    pub op: String,
    pub alias: String,
    pub family: String,
    pub upstream_model: String,
    pub stream: bool,
    /// `None` when the call is counted in `units`.
    pub tokens: Option<TokenCall>,
    /// The unit and its decimal quantity, such as `("audio_seconds", "0.1")`.
    pub units: Option<(String, String)>,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct TokenCall {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub bound_text: u64,
    pub unbounded: bool,
    pub has_media: bool,
    pub cache_writes: bool,
    pub requested_output: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Proof {
    Unsent,
    Unknown,
    Final { prompt: u64, completion: u64 },
    FinalUnits(String),
    LocalReplay { delivered: u64 },
}

impl fmt::Display for Proof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Proof::Unsent => f.write_str("unsent"),
            Proof::Unknown => f.write_str("unknown"),
            Proof::Final { prompt, completion } => write!(f, "final {prompt} {completion}"),
            Proof::FinalUnits(units) => write!(f, "final_units {units}"),
            Proof::LocalReplay { delivered } => write!(f, "local_replay {delivered}"),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Outcome {
    /// `complete`, `failed`, `interrupted` or `incomplete`.
    pub state: String,
    pub status: Option<u16>,
    pub proof: Proof,
}

/// One admitted send.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Attempt {
    pub call: Call,
    pub held: Option<u128>,
    pub outcome: Option<Outcome>,
    pub charged: Option<u128>,
}

/// What a different split may change. Only broken streams are ever sensitive.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Sensitive {
    No,
    /// How many events go out before the failure.
    Response,
    /// Also whether the final usage is still read after the failure, and so the charge.
    Charge,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Case {
    pub id: String,
    pub python: String,
    pub now: i64,
    pub env: Vec<(String, String)>,
    pub accounting: Accounting,
    pub policy: Option<Value>,
    pub clients: Vec<Client>,
    pub request: ClientRequest,
    pub provider: Vec<Exchange>,
    pub response: Response,
    pub attempts: Vec<Attempt>,
    /// What changes in Python itself when this broken stream's bytes are cut elsewhere.
    pub split_sensitive: Sensitive,
}

impl Case {
    /// True if a provider was asked to stream. These cases are replayed at every split.
    pub fn streams(&self) -> bool {
        self.provider.iter().any(|exchange| match &exchange.reply {
            Reply::Answer { headers, .. } => header(headers, "content-type").is_some_and(|v| {
                v.starts_with("text/event-stream")
                    || v.starts_with("application/vnd.amazon.eventstream")
            }),
            Reply::Fail(_) => false,
        }) || header(&self.response.headers, "content-type")
            .is_some_and(|v| v.starts_with("text/event-stream"))
    }

    /// The provider prefix, the first part of the ID.
    pub fn family(&self) -> &str {
        self.id.split('/').next().unwrap_or_default()
    }

    /// The operation, the second part of the ID.
    pub fn operation(&self) -> &str {
        self.id.split('/').nth(1).unwrap_or_default()
    }

    pub fn replies(&self) -> Vec<Reply> {
        self.provider.iter().map(|e| e.reply.clone()).collect()
    }
}

pub fn header<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
    headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// The case files under a corpus directory, sorted.
pub fn files(corpus: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut open = vec![corpus.to_path_buf()];
    while let Some(directory) = open.pop() {
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                open.push(path);
            } else if path.extension().is_some_and(|e| e == "json") {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Load every case whose ID matches `pattern`, where `*` matches anything.
pub fn load_all(corpus: &Path, pattern: &str) -> Result<Vec<Case>, LoadError> {
    let list =
        files(corpus).map_err(|e| LoadError { file: corpus.to_path_buf(), what: e.to_string() })?;
    let id = |file: &Path| {
        let name = file.strip_prefix(corpus).unwrap_or(file).with_extension("");
        name.to_string_lossy().replace('\\', "/")
    };
    let list: Vec<PathBuf> =
        list.into_iter().filter(|file| crate::glob(pattern, &id(file))).collect();
    crate::spread(&list, |file| {
        let case = load(corpus, file)?;
        if case.id != id(file) {
            return Err(LoadError { file: file.clone(), what: format!("holds case {}", case.id) });
        }
        Ok(case)
    })
    .into_iter()
    .collect()
}

pub fn load(corpus: &Path, file: &Path) -> Result<Case, LoadError> {
    let fail = |what: String| LoadError { file: file.to_path_buf(), what };
    let text = std::fs::read_to_string(file).map_err(|e| fail(e.to_string()))?;
    parse(corpus, &text).map_err(fail)
}

/// Read a case from text. `corpus` is where `blobs/` lives.
pub fn parse(corpus: &Path, text: &str) -> Result<Case, String> {
    let root = json::parse(text).map_err(|e| e.to_string())?;
    let reader = Reader { corpus };
    reader.case(&root)
}

struct Reader<'a> {
    corpus: &'a Path,
}

type Read<T> = Result<T, String>;

fn need<'a>(value: &'a Value, name: &str) -> Read<&'a Value> {
    value.get(name).ok_or_else(|| format!("no {name}"))
}

fn text(value: &Value, name: &str) -> Read<String> {
    need(value, name)?.as_str().map(str::to_owned).ok_or_else(|| format!("{name} is not a string"))
}

fn flag(value: &Value, name: &str) -> Read<bool> {
    match need(value, name)? {
        Value::Bool(b) => Ok(*b),
        _ => Err(format!("{name} is not a boolean")),
    }
}

fn list<'a>(value: &'a Value, name: &str) -> Read<&'a [Value]> {
    need(value, name)?.as_array().ok_or_else(|| format!("{name} is not a list"))
}

fn integer<T: TryFrom<i128>>(value: &Value, name: &str) -> Read<T> {
    need(value, name)?
        .as_int()
        .and_then(|n| T::try_from(n).ok())
        .ok_or_else(|| format!("{name} is not a usable integer"))
}

fn optional<T: TryFrom<i128>>(value: &Value, name: &str) -> Read<Option<T>> {
    if need(value, name)?.is_null() { Ok(None) } else { integer(value, name).map(Some) }
}

fn strings(items: &[Value]) -> Read<Vec<String>> {
    items
        .iter()
        .map(|i| i.as_str().map(str::to_owned).ok_or_else(|| "expected strings".into()))
        .collect()
}

fn headers(value: &Value) -> Read<Headers> {
    list(value, "headers")?
        .iter()
        .map(|pair| match pair.as_array() {
            Some([Value::String(name), Value::String(value)]) => Ok((name.clone(), value.clone())),
            _ => Err("a header is not a pair of strings".into()),
        })
        .collect()
}

impl Reader<'_> {
    fn bytes(&self, value: &Value) -> Read<Vec<u8>> {
        if let Some(text) = value.as_str() {
            return Ok(text.as_bytes().to_vec());
        }
        if let Some(text) = value.get("base64").and_then(Value::as_str) {
            return base64::engine::general_purpose::STANDARD
                .decode(text)
                .map_err(|e| e.to_string());
        }
        let name = text(value, "file")?;
        if name.split('/').any(|part| part == "..") || name.starts_with('/') {
            return Err(format!("{name} is outside the corpus"));
        }
        std::fs::read(self.corpus.join(&name)).map_err(|e| format!("{name}: {e}"))
    }

    fn case(&self, root: &Value) -> Read<Case> {
        let env = match need(root, "env")? {
            Value::Object(members) => members
                .iter()
                .map(|(n, v)| {
                    Ok((n.clone(), v.as_str().ok_or("env holds a non-string")?.to_owned()))
                })
                .collect::<Read<_>>()?,
            _ => return Err("env is not an object".into()),
        };
        let accounting = match text(root, "accounting")?.as_str() {
            "policy" => Accounting::Policy,
            "hooks" => Accounting::Hooks,
            "none" => Accounting::None,
            other => return Err(format!("unknown accounting {other}")),
        };
        let clients = list(root, "clients")?
            .iter()
            .map(|c| {
                Ok(Client {
                    key: text(c, "key")?,
                    client: text(c, "client")?,
                    models: strings(list(c, "models")?)?,
                    operations: match need(c, "operations")? {
                        Value::Null => None,
                        _ => Some(strings(list(c, "operations")?)?),
                    },
                })
            })
            .collect::<Read<_>>()?;
        let request = need(root, "request")?;
        let provider =
            list(root, "provider")?.iter().map(|e| self.exchange(e)).collect::<Read<_>>()?;
        let attempts = match root.get("attempts") {
            Some(_) => list(root, "attempts")?.iter().map(attempt).collect::<Read<_>>()?,
            None if need(root, "call")?.is_null() => Vec::new(),
            None => vec![attempt(root)?],
        };
        Ok(Case {
            id: text(root, "id")?,
            python: text(root, "python")?,
            now: integer(root, "now")?,
            env,
            accounting,
            policy: root.get("policy").filter(|p| !p.is_null()).cloned(),
            clients,
            request: ClientRequest {
                method: text(request, "method")?,
                path: text(request, "path")?,
                headers: headers(request)?,
                body: self.bytes(need(request, "body")?)?,
            },
            provider,
            response: self.response(need(root, "response")?)?,
            attempts,
            split_sensitive: match root.get("split_sensitive").and_then(Value::as_str) {
                None => Sensitive::No,
                Some("response") => Sensitive::Response,
                Some("charge") => Sensitive::Charge,
                Some(other) => return Err(format!("unknown split_sensitive {other}")),
            },
        })
    }

    fn exchange(&self, value: &Value) -> Read<Exchange> {
        let expect = need(value, "expect")?;
        let reply = need(value, "reply")?;
        Ok(Exchange {
            expect: Sent {
                method: text(expect, "method")?,
                url: text(expect, "url")?,
                headers: headers(expect)?,
                body: self.bytes(need(expect, "body")?)?,
            },
            reply: if reply.get("fail").is_some() {
                Reply::Fail(text(reply, "fail")?)
            } else {
                Reply::Answer {
                    status: integer(reply, "status")?,
                    headers: headers(reply)?,
                    chunks: list(reply, "chunks")?
                        .iter()
                        .map(|c| self.bytes(c))
                        .collect::<Read<_>>()?,
                    end: match text(reply, "end")?.as_str() {
                        "clean" => End::Clean,
                        "cut" => End::Cut,
                        "idle" => End::Idle,
                        other => return Err(format!("unknown end {other}")),
                    },
                }
            },
        })
    }

    fn response(&self, value: &Value) -> Read<Response> {
        let (body, clean) = if value.get("writes").is_some() {
            let mut body = Vec::new();
            for write in list(value, "writes")? {
                body.extend(self.bytes(write)?);
            }
            (body, text(value, "end")? == "clean")
        } else {
            (self.bytes(need(value, "body")?)?, true)
        };
        Ok(Response { status: integer(value, "status")?, headers: headers(value)?, body, clean })
    }
}

fn attempt(value: &Value) -> Read<Attempt> {
    let call = need(value, "call")?;
    let outcome = need(value, "outcome")?;
    let tokens = if call.get("prompt_tokens").is_some() {
        let bound = need(call, "bound")?;
        Some(TokenCall {
            prompt_tokens: integer(call, "prompt_tokens")?,
            completion_tokens: integer(call, "completion_tokens")?,
            bound_text: integer(bound, "text")?,
            unbounded: flag(bound, "unbounded")?,
            has_media: flag(bound, "has_media")?,
            cache_writes: flag(bound, "cache_writes")?,
            requested_output: optional(call, "requested_output")?,
        })
    } else {
        None
    };
    let units = match call.get("units").map(|u| (u, u.as_array())) {
        None => None,
        Some((_, Some([Value::String(unit), Value::String(quantity)]))) => {
            Some((unit.clone(), quantity.clone()))
        }
        Some((other, _)) => return Err(format!("bad units {other}")),
    };
    Ok(Attempt {
        call: Call {
            op: text(call, "op")?,
            alias: text(call, "alias")?,
            family: text(call, "family")?,
            upstream_model: text(call, "upstream_model")?,
            stream: flag(call, "stream")?,
            tokens,
            units,
        },
        held: optional(value, "held")?,
        outcome: if outcome.is_null() {
            None
        } else {
            Some(Outcome {
                state: text(outcome, "state")?,
                status: optional(outcome, "status")?,
                proof: proof(need(outcome, "proof")?)?,
            })
        },
        charged: optional(value, "charged")?,
    })
}

fn proof(value: &Value) -> Read<Proof> {
    if let Some(word) = value.as_str() {
        return match word {
            "unsent" => Ok(Proof::Unsent),
            "unknown" => Ok(Proof::Unknown),
            other => Err(format!("unknown proof {other}")),
        };
    }
    if let Some(counts) = value.get("final") {
        Ok(Proof::Final {
            prompt: integer(counts, "prompt")?,
            completion: integer(counts, "completion")?,
        })
    } else if let Some(replay) = value.get("local_replay") {
        Ok(Proof::LocalReplay { delivered: integer(replay, "delivered")? })
    } else {
        text(value, "final_units").map(Proof::FinalUnits)
    }
}
