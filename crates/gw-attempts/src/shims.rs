//! Two rules of the Responses adapters that the `Translator` trait can't express yet. See
//! INTERFACE_NOTES.md.

use gw_prov_responses::Responses;
use gw_types::{Family, GatewayError, Operation, Secret, Target};

/// Everything that must be masked in errors about this target. A customer endpoint for Messages
/// has the same private names as one for Responses: its host and its model.
pub(crate) fn secrets(target: &Target, op: Operation) -> Vec<Secret> {
    let private =
        Responses::new(target.family, op).is_some() || target.family.0 == "anthropic_compatible";
    let mut all = if private { Responses::secrets(target) } else { vec![target.key.clone()] };
    all.extend(target.replicas.iter().map(|replica| replica.key.clone()));
    all
}

/// Whether an error of the provider client may quote encrypted reasoning from the request.
pub(crate) fn may_quote(family: Family, op: Operation) -> bool {
    Responses::new(family, op).is_some()
}

/// Take the provider's message out of such an error, before it is logged or shown.
pub(crate) fn withhold(
    family: Family,
    op: Operation,
    error: GatewayError,
    sent: &[u8],
) -> GatewayError {
    match Responses::new(family, op) {
        Some(responses) => responses.withhold(error, sent),
        None => error,
    }
}
