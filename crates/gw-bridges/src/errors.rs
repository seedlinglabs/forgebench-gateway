//! Errors for Messages clients of a Chat provider.

use gw_types::{Dialect, ErrorKind, GatewayError, Rendered, TOOL_RESPONSE_BLOCKED, render};

/// Shown when a provider answered and the answer has no form in the client's format.
pub(crate) const NOT_CONVERTED: &str = "Upstream response could not be converted";

/// What Chat translators say of a reply that JSON can't hold. Python finds that out in this
/// bridge, so its clients see the text above.
const NOT_ENCODED: &str = "Upstream response could not be encoded as JSON";

/// The code of [`gw_wire::contract::violation_error`].
const CONTRACT: &str = "upstream_contract_violation";

/// The error response for a Messages client whose request went to a Chat provider.
///
/// It differs from [`render`]: every error has Anthropic's full shape, and a provider's own text
/// is replaced, because it speaks of a request the client never wrote. Google clients need no
/// such function, since `render` already hides provider texts from them.
pub fn messages_error(error: &GatewayError) -> Rendered {
    let blocked = error.code.as_deref() == Some(TOOL_RESPONSE_BLOCKED);
    let mut shown = GatewayError { sent: error.sent, proof: error.proof, ..error.clone() };
    match error.kind {
        ErrorKind::Limit | ErrorKind::Unavailable => {}
        ErrorKind::Request | ErrorKind::Auth | ErrorKind::Permission | ErrorKind::NotFound => {}
        ErrorKind::ReplyRejected if blocked => {}
        kind => {
            // The gateway's own texts say something the client can use.
            let own = matches!(kind, ErrorKind::Unsupported | ErrorKind::Transport)
                || error.message == NOT_CONVERTED
                || error.code.as_deref() == Some(CONTRACT);
            if error.message == NOT_ENCODED {
                shown.message = NOT_CONVERTED.to_owned();
            } else if !own {
                shown.message = "Upstream request failed".to_owned();
            }
            if kind != ErrorKind::Provider {
                shown.retry_after = None;
            }
            shown.code = None;
            shown.kind = ErrorKind::Limit;
        }
    }
    // The limit shape is exactly `{"type":"error","error":{"message","type"}}`.
    let mut rendered = render(&shown, Dialect::Anthropic);
    if error.kind == ErrorKind::ReplyRejected && !blocked {
        rendered.headers.push(("x-should-retry", "false".to_owned()));
    }
    rendered
}
