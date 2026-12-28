//! What the native gateway adds to an error for the client's sake. Python gets the same, and the
//! recordings are older. Too many cases have it for a list in `rulings.toml`, so the value itself
//! is checked against what the provider sent.

use crate::case::{Case, Reply, header};
use crate::compare::Difference;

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
            let path = case.request.path.split('?').next().unwrap_or_default();
            actual == "\"error\"" && path.starts_with("/v1/messages") && answers().next().is_some()
        }
        _ => false,
    }
}
