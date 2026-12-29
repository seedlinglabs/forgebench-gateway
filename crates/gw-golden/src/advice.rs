//! What the native gateway adds to an error for the client's sake. Python gets the same, and the
//! recordings are older. Too many cases have it for a list in `exceptions.toml`, so the value itself
//! is checked against what the provider sent.

use crate::case::{Case, Reply, header};
use crate::compare::Difference;
use crate::json::{Value, parse};

fn on_messages(case: &Case) -> bool {
    let path = case.request.path.split('?').next().unwrap_or_default();
    matches!(path, "/v1/messages" | "/v1/messages/count_tokens")
}

/// Our own 400 that holds nothing but a message. Python da69989 puts Anthropic's envelope around
/// it, `{"type":"error","error":{"type":"invalid_request_error","message":...}}`.
fn is_bare_refusal(case: &Case) -> bool {
    let body = std::str::from_utf8(&case.response.body).ok().and_then(|text| parse(text).ok());
    let holds_only = |value: &Value, name: &str| match value {
        Value::Object(members) => matches!(&members[..], [(only, _)] if only == name),
        _ => false,
    };
    case.response.status == 400
        && case.provider.is_empty()
        && body.is_some_and(|body| {
            holds_only(&body, "error")
                && body.get("error").is_some_and(|error| holds_only(error, "message"))
        })
}

/// Whether this difference is exactly one of the additions, with the right value.
pub(crate) fn is_added(case: &Case, difference: &Difference) -> bool {
    let answers = || {
        case.provider.iter().filter_map(|exchange| match &exchange.reply {
            Reply::Answer { status, headers, .. } => Some((*status, headers)),
            Reply::Fail(_) => None,
        })
    };
    let (part, actual) = (&*difference.part, &*difference.actual);
    if difference.expected != "(absent)" || case.response.status < 300 {
        return false;
    }
    match part {
        "response.headers.x-upstream-request-id" => {
            const NAMES: [&str; 5] = [
                "x-request-id",
                "request-id",
                "apim-request-id",
                "x-amzn-requestid",
                "x-goog-request-id",
            ];
            answers().any(|(_, headers)| {
                NAMES.iter().find_map(|name| header(headers, name)) == Some(actual)
            })
        }
        // The provider has done the work, or advises against another try itself. Or we refused the
        // key or a grant, which isn't a limit that is missing.
        "response.headers.x-should-retry" => {
            let refused = case.provider.is_empty()
                && matches!(case.response.status, 401 | 403)
                && !["limit unavailable", "budget unavailable"]
                    .iter()
                    .any(|text| String::from_utf8_lossy(&case.response.body).contains(text));
            actual == "false"
                && (refused
                    || answers().any(|(status, headers)| {
                        (200..300).contains(&status)
                            || header(headers, "x-should-retry") == Some("false")
                    }))
        }
        "response.body.type" => {
            actual == "\"error\""
                && on_messages(case)
                && (answers().next().is_some() || is_bare_refusal(case))
        }
        "response.body.error.type" => {
            actual == "\"invalid_request_error\"" && on_messages(case) && is_bare_refusal(case)
        }
        _ => false,
    }
}
