//! What admission learns about a request.

use crate::json::Node;
use bytes::Bytes;
use gw_size::{Api, Extra, Sizes, claude_media_sizes, scan_request, token_sizes};
use gw_types::{ApiRequest, Call, GatewayError, JsonText, Target, Value};

/// Size the client's request after [`normalize`](crate::request::normalize).
///
/// Python sizes this form, not the translated one, so the money it holds is the same. `limit` is
/// the output limit that the translation adds.
pub(crate) fn call(
    req: &ApiRequest,
    target: &Target,
    body: &Node<'_>,
    edited: bool,
    limit: Option<u64>,
) -> Result<Call, GatewayError> {
    let text = if edited {
        let mut out = Vec::with_capacity(req.text.bytes().len());
        body.write(&mut out);
        Bytes::from(out)
    } else {
        req.text.bytes().clone()
    };
    let sizes = match scan_request(&text, Api::Chat) {
        // The scan saw no output limit. This one is the only choice's.
        Ok(scanned) => {
            let completion = scanned.sizes.completion;
            Sizes { completion: limit.map_or(completion, |l| completion.min(l)), ..scanned.sizes }
        }
        Err(_) => full_sizes(text, limit, target.family.0 == "anthropic")
            .ok_or_else(|| GatewayError::request("Cannot estimate this request"))?,
    };
    let given = body.get("max_completion_tokens").or_else(|| body.get("max_tokens"));
    // Beyond 64 bits it is still a limit, and no budget covers it.
    let given = given.and_then(Node::int).map(|n| n.parse().unwrap_or(u64::MAX));
    Ok(Call {
        op: req.op,
        alias: req.alias.clone(),
        family: target.family,
        upstream_model: target.model.as_str().into(),
        stream: req.stream,
        prompt_tokens: sizes.prompt,
        completion_tokens: sizes.completion,
        bound: (&sizes.bound).into(),
        requested_output: limit.or(given),
        // Nothing that the estimate leaves out passes the translation.
        full_input: Some(sizes.prompt),
        units: None,
    })
}

/// The slow path, for attachments and rare shapes.
fn full_sizes(text: Bytes, limit: Option<u64>, claude: bool) -> Option<Sizes> {
    let mut body = JsonText::provider(text).ok()?.value();
    if let Some(limit) = limit {
        body.set("max_tokens", limit.into());
    }
    let messages = body.get("messages").and_then(Value::as_array)?;
    let extra = Extra::from_body(&body);
    let sizes = token_sizes(messages, &extra, &[], claude).ok()?;
    Some(if claude { claude_media_sizes(sizes, &extra, None) } else { sizes })
}
