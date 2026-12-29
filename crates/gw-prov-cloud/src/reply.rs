//! What the readers of all four formats share.

use crate::node::{Node, Text};
use gw_types::{BufferedReply, Family, GatewayError, Operation, Outcome, Proof, State, Value};
use gw_wire::observe;
use std::time::{SystemTime, UNIX_EPOCH};

/// The end of a complete reply with this usage, and what of it may be charged.
pub(crate) fn completed(family: Family, usage: Option<&Node<'_>>) -> Outcome {
    let members = usage.map(|usage| ("usage".to_owned(), usage.to_value()));
    let body = Value::Object(members.into_iter().collect());
    observe::buffered(Operation::Chat, family, &body).outcome(Some(200))
}

/// A reply in the client's format. `odd` replies were generated and are billed, but no JSON text
/// can carry them. The error then holds the proof.
pub(crate) fn finish(
    body: String,
    odd: bool,
    outcome: Outcome,
) -> Result<BufferedReply, GatewayError> {
    if odd {
        let error = GatewayError::reply_rejected("Upstream response could not be encoded as JSON");
        return Err(GatewayError { proof: outcome.proof, ..error });
    }
    Ok(BufferedReply { status: 200, mime: "application/json", body: body.into(), outcome })
}

/// The outcome of a stream that reported no error but can't prove its usage.
pub(crate) const UNPROVEN: Outcome =
    Outcome { state: State::Complete, status: Some(200), proof: Proof::Unknown };

/// The provider reported a failure inside a 2xx reply.
pub(crate) fn reported_error(reply: &Node<'_>, message: &str) -> Result<(), GatewayError> {
    let failed = reply.get("error").is_some_and(Node::truthy)
        || reply.get("type").is_some_and(|kind| kind.is("error"));
    if failed { Err(GatewayError::provider(502, message)) } else { Ok(()) }
}

/// Unix seconds.
pub(crate) fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

/// `chatcmpl-` and a version 4 UUID in hex.
pub(crate) fn completion_id() -> String {
    let random: u128 = rand::random();
    let id = random & !(0xf << 76) & !(0x3 << 62) | 4 << 76 | 2 << 62;
    format!("chatcmpl-{id:032x}")
}

/// Join text parts without decoding them.
pub(crate) fn push_joined(parts: &[Text<'_>], out: &mut String) {
    out.push('"');
    parts.iter().for_each(|part| out.push_str(part.inner()));
    out.push('"');
}
