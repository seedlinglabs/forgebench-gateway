//! What a failed or finished send proves about its cost. Every rule that turns an event into a
//! [`Proof`] is in this file.

use bytes::Bytes;
use gw_types::{
    AttemptCx, Call, ErrorKind, GatewayError, JsonText, Operation, Outcome, Proof, Sent, State,
    UnitKind, Value,
};
use gw_wire::observe::buffered;

/// The code of [`gw_wire::contract::violation_error`].
const CONTRACT: &str = "upstream_contract_violation";

/// The message of every reader for a complete reply that no JSON text can hold, as in Python.
const NOT_ENCODED: &str = "Upstream response could not be encoded as JSON";

/// The outcome of a send that ended in `error` before the client was given anything.
///
/// - Nothing was sent, and both the error and the client say so: [`Proof::Unsent`]. This is the
///   approved difference from Python, which keeps the hold unless the refusal was a local 400.
/// - A stream: [`Proof::Unknown`]. Usage in an error is never the verified end of a stream.
/// - A buffered call: the counters that the reader verified, if any.
///
/// A provider's status by itself never releases money. [`turned_away`] is the one exception.
pub fn outcome_of_error(call: &Call, cx: &AttemptCx, error: &GatewayError) -> Outcome {
    let proof = if cx.sent() == Sent::No && error.sent == Sent::No {
        Proof::Unsent
    } else {
        match error.proof {
            Proof::Final(_) | Proof::FinalUnits(_) if !call.stream => error.proof,
            _ => Proof::Unknown,
        }
    };
    Outcome { state: State::Failed, status: error.status, proof }
}

/// A complete reply that can't be shown, for example because no JSON text can hold it, was still
/// a complete reply. Python records it as one and charges it. Without proof only the record
/// changes: [`Proof::Unknown`] keeps the hold in every state.
pub(crate) fn complete_if_billed(outcome: Outcome, error: &GatewayError, status: u16) -> Outcome {
    let billed = matches!(outcome.proof, Proof::Final(_) | Proof::FinalUnits(_));
    let whole = billed || error.message == NOT_ENCODED;
    if !whole || error.code.as_deref() == Some(CONTRACT) {
        return outcome;
    }
    Outcome { state: State::Complete, status: Some(status), ..outcome }
}

/// The outcome of a send that nobody waited for. `cx` is `None` if the send never began.
pub fn outcome_of_abandoned(cx: Option<&AttemptCx>) -> Outcome {
    let unsent = cx.is_none_or(|cx| cx.sent() == Sent::No);
    let proof = if unsent { Proof::Unsent } else { Proof::Unknown };
    Outcome { state: State::Interrupted, status: None, proof }
}

/// The provider was too busy and said so in a complete error reply without usage. It bills
/// nothing for that, so the hold is released (the owner's decision of 28 December). The client
/// that read the reply is the only witness: `gw_http_client::too_busy` has the exact answers.
///
/// Reported usage always wins, and a second send of the same attempt that may be billed too.
pub(crate) fn turned_away(cx: Option<&AttemptCx>, outcome: &Outcome) -> bool {
    outcome.proof == Proof::Unknown && cx.is_some_and(AttemptCx::turned_away)
}

/// The last word before money moves. No outcome reaches a store without passing here.
///
/// This is the only place that releases an attempt which was sent, see [`turned_away`]. Otherwise
/// `Unsent` stands only while the client agrees that it wrote nothing. A mistake in a caller can
/// therefore keep a hold too long, but never release one that may have been billed.
pub(crate) fn settled_outcome(call: &Call, cx: Option<&AttemptCx>, outcome: Outcome) -> Outcome {
    if turned_away(cx, &outcome) {
        return Outcome { proof: Proof::Unsent, ..outcome };
    }
    let sent = cx.is_some_and(|cx| cx.sent() == Sent::Maybe);
    let proof = match outcome.proof {
        Proof::Unsent | Proof::LocalReplay { .. } if sent => Proof::Unknown,
        proof => accept_reported_usage(call, proof),
    };
    Outcome { proof, ..outcome }
}

/// **The place for a plausibility check on reported usage.**
///
/// Python charges verified counters at face value, however large, and so does this function. The
/// ruling requested in PORT_MAP.md ("implausible provider usage") would return
/// [`Proof::Unknown`] here when `proof` is far above the bounds in `call`. The hold then stays
/// pending, the minute estimate stands and no cost header is sent, without any other change.
pub(crate) fn accept_reported_usage(_call: &Call, proof: Proof) -> Proof {
    proof
}

/// The proof in a complete Chat reply that broke the reply contract.
///
/// Python charges it, because the provider did the work and reported it. That holds only for
/// buffered replies: a rejected stream has no verified end, so its hold stays pending. The
/// reader for OpenAI-format Chat returns this error without the usage.
pub(crate) fn proof_of_broken_contract(call: &Call, error: &GatewayError, raw: &Bytes) -> Proof {
    let broken = error.code.as_deref() == Some(CONTRACT) && error.proof == Proof::Unknown;
    if !broken || call.stream || call.op != Operation::Chat {
        return error.proof;
    }
    JsonText::provider(raw.clone())
        .map_or(Proof::Unknown, |body| buffered(call.op, call.family, &body.value()).proof())
}

/// Tokens for the minute limit from a buffered reply without proof. Python replaces its estimate
/// in two cases: a Chat reply that reports only a total, and unit calls, most of which have no
/// price, so that their counters are measured for the limit alone.
pub(crate) fn counted_tokens(call: &Call, reply: &Bytes) -> Option<u64> {
    match call.units {
        Some((UnitKind::Tokens, _)) => {
            let seen = gw_prov_units::measure(call.op, reply)?;
            seen.actual.filter(|_| !seen.unverified).and_then(|n| u64::try_from(n).ok())
        }
        None if call.op == Operation::Chat && !call.stream => {
            let usage = JsonText::provider(reply.clone()).ok()?.member_value("usage")?;
            let absent = |name| usage.get(name).is_none_or(Value::is_null);
            let total = usage.get("total_tokens").and_then(Value::as_u64);
            total.filter(|_| absent("prompt_tokens") && absent("completion_tokens"))
        }
        _ => None,
    }
}

/// Whether this failure counts against the replica that caused it. Limits, refusals and
/// connections cut short by the client's own timeout don't.
pub(crate) fn replica_failed(error: &GatewayError, by_client: bool, shortened: bool) -> bool {
    match error.kind {
        ErrorKind::Provider => error.status.is_some_and(|s| s == 429 || (500..600).contains(&s)),
        // Python blames the provider for a reply it can't decode, not for a lost connection
        // after the head and not for an answer that this one request didn't allow.
        ErrorKind::ReplyRejected => !by_client && error.code.as_deref() != Some(CONTRACT),
        ErrorKind::Transport if by_client && error.sent == Sent::No => {
            error.message.starts_with("ConnectError")
                || error.message.starts_with("ProxyError")
                || (error.message.starts_with("ConnectTimeout") && !shortened)
        }
        _ => false,
    }
}
