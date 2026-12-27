//! What admission sees of a Messages request.

use crate::json::{Kind, Node, client, strict};
use gw_size::{Api, Extra, Sizes, claude_media_sizes, completion_size, scan_request, token_sizes};
use gw_types::{ApiRequest, Call, GatewayError, JsonText, Operation, Target, Value};

/// What one pass over a plain text request tells: its sizes, and that `messages` is a list of
/// objects. `None` for anything else, such as attachments. Then each question needs its own pass.
pub(crate) struct Scan(Option<Sizes>);

impl Scan {
    /// As Anthropic's own API is sized.
    pub fn native(req: &ApiRequest) -> Self {
        Self::of(req, Api::Messages)
    }

    /// As the operator's server is sized.
    pub fn customer(req: &ApiRequest) -> Self {
        Self::of(req, Api::Chat)
    }

    fn of(req: &ApiRequest, api: Api) -> Self {
        Self(scan_request(req.text.bytes(), api).ok().map(|scanned| scanned.sizes))
    }

    /// In the format of Messages, each message has only a role and content.
    pub fn plain(&self) -> bool {
        self.0.is_some()
    }
}

/// The estimate for a request that goes to Anthropic. Assistant turns are left out, as in Python.
pub(crate) fn native(req: &ApiRequest, target: &Target, scan: Scan) -> Result<Call, GatewayError> {
    let sizes = match scan.0 {
        Some(sizes) => sizes,
        // Attachments and unusual shapes.
        None => {
            let tree = client(&req.text).ok_or_else(refused)?;
            // An image counts the same whatever its size, so don't copy it.
            let image = |node: &Node<'_>, name: &[u8]| {
                name == b"source" && node.get("type").is_some_and(|kind| kind.is("image"))
            };
            // Only at the top. `messages` can also be the name of a tool's argument.
            let top = tree.raw.len();
            let mut body = tree.value(&|node, name| node.raw.len() == top && name == b"messages");
            let messages = tree.get("messages").map_or(Value::Null, |m| m.value(&image));
            body.set("messages", messages);
            let view = gw_wire::views::anthropic_view(&body);
            let view: Vec<Value> = view
                .into_iter()
                .map(|m| message(m.role, Value::String(m.content.into_owned())))
                .collect();
            let extra = Extra::from_body(&body);
            let sizes = token_sizes(&view, &extra, &[], false).map_err(|_| refused())?;
            claude_media_sizes(sizes, &extra, body.get("messages"))
        }
    };
    Ok(call(req, target, &sizes))
}

/// The estimate for a text-only request to an operator's server. Every turn counts, as in Chat,
/// and the system prompt is one more. `prepare` has checked the shape.
pub(crate) fn customer(
    req: &ApiRequest,
    target: &Target,
    scan: Scan,
) -> Result<Call, GatewayError> {
    let mut sizes = match scan.0 {
        Some(sizes) => sizes,
        None => {
            let body = req.text.value();
            let messages = body.get("messages").and_then(Value::as_array).unwrap_or_default();
            token_sizes(messages, &Extra::from_body(&body), &[], false).map_err(|_| refused())?
        }
    };
    if let Some(system) = req.text.member_value("system") {
        let first = token_sizes(&[message("system", system)], &Extra::default(), &[], false)
            .map_err(|_| refused())?;
        sizes.prompt += first.prompt;
        sizes.bound.text += first.bound.text;
        let limit = req.text.member_value("max_tokens").unwrap_or(Value::Null);
        let mut extra = Extra::default();
        extra.set("max_tokens", &limit);
        sizes.completion = completion_size(sizes.prompt, &extra);
    }
    Ok(call(req, target, &sizes))
}

fn message(role: &str, content: Value) -> Value {
    Value::Object(vec![("role".into(), role.into()), ("content".into(), content)])
}

fn refused() -> GatewayError {
    GatewayError::unsupported("Cannot estimate this request")
}

fn call(req: &ApiRequest, target: &Target, sizes: &Sizes) -> Call {
    let counting = req.op == Operation::CountTokens;
    Call {
        op: req.op,
        alias: req.alias.clone(),
        family: target.family,
        upstream_model: target.model.as_str().into(),
        stream: req.stream,
        prompt_tokens: sizes.prompt,
        completion_tokens: if counting { 0 } else { sizes.completion },
        bound: (&sizes.bound).into(),
        requested_output: if counting { None } else { requested_output(&req.text) },
        full_input: None,
        units: None,
    }
}

/// The client's output limit, unless another field makes it ambiguous.
fn requested_output(body: &JsonText) -> Option<u64> {
    let member = |name: &str| body.member(name).and_then(|span| body.bytes().get(span));
    if ["n", "max_completion_tokens", "max_output_tokens"].iter().any(|n| member(n).is_some()) {
        return None;
    }
    let limit = strict(member("max_tokens")?)?;
    match (limit.count(), &limit.kind) {
        (Some(0), _) => None,
        // Python has no upper bound. Such a hold is refused in any case.
        (None, Kind::Int) if !limit.raw.starts_with(b"-") => Some(u64::MAX),
        (count, _) => count,
    }
}

/// Every input token of a Messages request, for a deployment's `max_input_tokens`.
///
/// `call` is the one from `prepare`. Its estimate leaves out assistant turns and the output
/// schema. Pools need this, so a request with anything but text is refused, as is every request
/// when a pool limits tokens. Call it only for pools with such a limit.
pub fn deployment_input_tokens(body: &JsonText, call: &Call) -> Result<u64, GatewayError> {
    let refuse = |what: &str| {
        GatewayError::unsupported(format!("Deployment TPM and max_input_tokens {what}"))
    };
    let tree = client(body)
        .filter(is_text_request)
        .ok_or_else(|| refuse("support only text Chat, Messages and Responses requests"))?;
    let value = body.value();
    let mut omitted = Vec::new();
    let messages = value.get("messages").and_then(Value::as_array).unwrap_or_default();
    for turn in messages.iter().filter(|m| m.get("role").and_then(Value::as_str) != Some("user")) {
        let content = turn.get("content").cloned().unwrap_or(Value::Null);
        let calls: Vec<Value> = content
            .as_array()
            .unwrap_or_default()
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
            .cloned()
            .collect();
        let calls = if calls.is_empty() { Value::Null } else { Value::Array(calls) };
        omitted
            .push(Value::Object(vec![("content".into(), content), ("tool_calls".into(), calls)]));
    }
    let schema = tree.some("output_config").and_then(|_| value.get("output_config"));
    if omitted.is_empty() && schema.is_none() {
        return Ok(call.prompt_tokens);
    }
    let mut extra = Extra::default();
    if let Some(schema) = schema {
        extra.set("response_format", schema);
    }
    let rest = token_sizes(&omitted, &extra, &[], false)
        .map_err(|_| refuse("cannot estimate this request"))?;
    Ok(call.prompt_tokens.saturating_add(rest.prompt))
}

/// Whether a Messages request holds only text, tool calls and text results.
fn is_text_request(body: &Node<'_>) -> bool {
    let modalities = body
        .some("modalities")
        .is_none_or(|m| matches!(m.array(), Some([only]) if only.is("text")));
    modalities
        && body.some("audio").is_none()
        && is_text(body.get("system"))
        && body
            .get("messages")
            .and_then(Node::array)
            .unwrap_or_default()
            .iter()
            .all(|message| message.some("audio").is_none() && is_text(message.get("content")))
}

fn is_text(content: Option<&Node<'_>>) -> bool {
    let Some(content) = content else { return true };
    match &content.kind {
        Kind::Null | Kind::Text { .. } => true,
        Kind::Array(parts) => parts.iter().all(|part| match part.get("type") {
            Some(kind) if kind.is("text") => part.get("text").is_some_and(Node::is_text),
            Some(kind) if kind.is("tool_use") => true,
            Some(kind) if kind.is("tool_result") => is_text(part.get("content")),
            _ => false,
        }),
        _ => false,
    }
}
