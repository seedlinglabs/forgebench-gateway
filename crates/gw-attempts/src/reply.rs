//! What the client gets: buffered replies, errors and the headers around both.

use bytes::Bytes;
use gw_types::{
    Call, ClaimAnswer, Dialect, Family, GatewayError, JsonText, Operation, Proof, PyStyle,
    Rendered, State, StoredReply, StreamStage, TOOL_RESPONSE_BLOCKED, UnitKind, Value, py_dumps,
    render,
};
use gw_wire::observe::{Observed, buffered};

use crate::admission::Settled;

/// The layers between the provider's reply, in the client's base format, and the client: tool
/// checks, hiding the usage event, and conversion to Messages or Google format.
///
/// Settlement never waits for them and never depends on them.
pub trait Shape: Send + Sync {
    /// Check or convert a complete reply. The call is settled by now, so an error is a finished
    /// refusal: the client must not send again, and a repeat gets no replay.
    fn buffered(&self, reply: Bytes) -> Result<Bytes, GatewayError> {
        Ok(reply)
    }

    /// Wrap a stream. `inner` holds the translator, the reply contract and the usage observer.
    fn stream(&self, inner: Box<dyn StreamStage>) -> Box<dyn StreamStage> {
        inner
    }

    /// Replace an error before it is shown, for example a broken reply contract by a blocked
    /// tool reply.
    fn refine(&self, error: GatewayError) -> GatewayError {
        error
    }

    /// The error page.
    fn page(&self, error: &GatewayError, dialect: Dialect) -> Rendered {
        render(error, dialect)
    }
}

/// No layers.
#[derive(Clone, Copy, Debug, Default)]
pub struct Plain;
impl Shape for Plain {}

/// What to do with an idempotency claim once this reply is known.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Keep {
    /// Store it for a repeat.
    Replay,
    /// The provider answered, but the answer can't be replayed.
    Finished,
    /// The request failed. The key depends on whether anything was sent.
    Failed,
}

pub(crate) struct Page {
    pub status: u16,
    pub mime: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub keep: Keep,
}

impl Page {
    pub fn success(status: u16, mime: &str, body: Bytes) -> Self {
        // Python keeps only JSON replies.
        let keep = if mime == "application/json" { Keep::Replay } else { Keep::Failed };
        Self { status, mime: mime.to_owned(), headers: Vec::new(), body, keep }
    }

    /// Say where the reply came from, and keep other caches away from it.
    pub fn cached(&mut self, status: &str) {
        let header = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        self.headers.push(header("x-forgebench-cache", status));
        self.headers.push(header("cache-control", "private, no-store"));
    }

    pub fn error(error: GatewayError, shape: &dyn Shape, dialect: Dialect, done: bool) -> Self {
        let error = shape.refine(error);
        let page = shape.page(&error, dialect);
        let blocked = error.code.as_deref() == Some(TOOL_RESPONSE_BLOCKED);
        Self {
            status: page.status,
            mime: "application/json".to_owned(),
            headers: page.headers.into_iter().map(|(n, v)| (n.to_owned(), v)).collect(),
            body: page.body,
            keep: if done || blocked { Keep::Finished } else { Keep::Failed },
        }
    }

    pub fn replayed(reply: StoredReply) -> Self {
        Self {
            status: reply.status,
            mime: reply.mime,
            headers: vec![("idempotent-replayed".to_owned(), "true".to_owned())],
            body: reply.body,
            keep: Keep::Failed,
        }
    }

    /// A key that can't be used now. These have their own short shape in every dialect.
    pub fn claim_refused(status: u16, code: &str, message: &str) -> Self {
        let member = |name: &str, text: &str| (name.to_owned(), Value::from(text));
        let inner = Value::Object(vec![member("code", code), member("message", message)]);
        let body = Value::Object(vec![("error".to_owned(), inner)]);
        let header = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let headers = match code {
            "idempotency_unavailable" => Vec::new(),
            "idempotency_key_in_flight" => {
                vec![header("retry-after", "1"), header("x-should-retry", "true")]
            }
            _ => vec![header("x-should-retry", "false")],
        };
        Self {
            status,
            mime: "application/json".to_owned(),
            headers,
            body: py_dumps(&body, PyStyle::CompactUnicode).unwrap_or_default().into(),
            keep: Keep::Failed,
        }
    }

    pub fn unclaimed(answer: &ClaimAnswer) -> Option<Self> {
        match answer {
            ClaimAnswer::Refused { status, code, message } => {
                Some(Self::claim_refused(*status, code, message))
            }
            _ => None,
        }
    }
}

/// The text of an idempotency fingerprint. `parts` are the path, the body and what else decides
/// the reply. A number that JSON can't hold is a 400, as in Python.
pub fn fingerprint(parts: Vec<Value>) -> Result<String, GatewayError> {
    py_dumps(&Value::Array(parts), PyStyle::CanonicalSorted)
        .map_err(|_| GatewayError::request("Expected valid JSON"))
}

/// A provider's buffered reply, kept only while a cost header is possible.
pub(crate) struct Raw<'a> {
    pub family: Family,
    pub body: &'a Bytes,
}

/// The value of `x-litellm-response-cost`, or `None` whenever the amount isn't beyond doubt: one
/// admitted send, settled with an exact amount, whose counters nobody could read differently.
pub(crate) fn cost_header(
    call: &Call,
    settled: &Settled,
    admitted: usize,
    raw: &Raw<'_>,
    units_per_usd: u64,
) -> Option<String> {
    let charged = settled.charged?;
    let status = settled.outcome.status?;
    if admitted != 1
        || call.stream
        || settled.outcome.state != State::Complete
        || !(200..300).contains(&status)
        || !matches!(settled.outcome.proof, Proof::Final(_) | Proof::FinalUnits(_))
        || units_per_usd == 0
    {
        return None;
    }
    let tokens = matches!(call.units, None | Some((UnitKind::Tokens, _)));
    let evident = match call.op {
        Operation::Embeddings => call.units.is_some() && tokens,
        Operation::Chat => strict(raw.body).is_some(),
        Operation::Messages => strict(raw.body).is_some_and(|body| {
            body.get("type").and_then(Value::as_str) == Some("message")
                && no_error(&body)
                && seen(call.op, raw.family, &body).cache_split.is_some()
        }),
        Operation::Responses | Operation::Compact => strict(raw.body).is_some_and(|body| {
            let custom = raw.family.0 == "openai_compatible_responses";
            (call.op != Operation::Responses || body.get("type").is_none())
                && no_error(&body)
                && (custom || seen(call.op, raw.family, &body).details.is_some())
        }),
        _ => false,
    };
    if !evident {
        return None;
    }
    let unit = u128::from(units_per_usd);
    let (whole, fraction) = (charged.0 / unit, charged.0 % unit);
    if fraction == 0 {
        return Some(whole.to_string());
    }
    let places = units_per_usd.ilog10() as usize;
    let text = format!("{whole}.{fraction:0places$}");
    Some(text.trim_end_matches('0').to_owned())
}

fn strict(body: &Bytes) -> Option<Value> {
    // Client rules: a repeated key or an odd number makes the counters ambiguous.
    JsonText::client(body.clone()).ok().map(|text| text.value())
}

fn no_error(body: &Value) -> bool {
    body.get("error").is_none_or(Value::is_null)
}

fn seen(op: Operation, family: Family, body: &Value) -> Observed {
    buffered(op, family, body)
}

/// The refusal for operations that only a priced policy may serve. Clients would repeat a 503.
pub(crate) fn unpriced() -> GatewayError {
    GatewayError::unsupported(
        "This model has no price for this operation, so it is unavailable with a budget",
    )
}
