//! The provider's own request ID, for reconciling a charge later. Ports the transport half of
//! `gateway_core/budget_evidence.py`.

use gw_types::Family;

/// The provider and its ID, if this reply can hold one. Other providers and URLs give `None`.
pub(crate) fn request_id<'a>(
    family: Family,
    url: &str,
    headers: &'a [(String, String)],
    secrets: &[&str],
) -> Option<(&'static str, Option<&'a str>)> {
    let (provider, name, valid): (_, _, fn(&str) -> bool) = match (family.0, url) {
        (
            "openai",
            "https://api.openai.com/v1/chat/completions"
            | "https://api.openai.com/v1/responses"
            | "https://api.openai.com/v1/responses/compact"
            | "https://api.openai.com/v1/embeddings"
            | "https://api.openai.com/v1/audio/speech",
        ) => ("openai", "x-request-id", openai),
        ("anthropic", "https://api.anthropic.com/v1/messages") => {
            ("anthropic", "request-id", anthropic)
        }
        _ => return None,
    };
    let mut values = headers.iter().filter(|(n, _)| n == name).map(|(_, v)| &**v);
    let id =
        values.next().filter(|id| values.next().is_none() && valid(id) && !overlaps(id, secrets));
    Some((provider, id))
}

fn openai(id: &str) -> bool {
    id.strip_prefix("req_").is_some_and(|id| {
        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn anthropic(id: &str) -> bool {
    id.strip_prefix("req_01").is_some_and(|id| {
        id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric() && !b"0OIl".contains(&b))
    })
}

/// The ID holds a secret, or shares eight characters in a row with one.
fn overlaps(id: &str, secrets: &[&str]) -> bool {
    let id = id.to_ascii_lowercase();
    secrets.iter().filter(|s| !s.is_empty()).any(|secret| {
        let secret = secret.to_lowercase();
        id.contains(&secret)
            || id.as_bytes().windows(8).any(|w| secret.as_bytes().windows(8).any(|s| s == w))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_one_valid_id() {
        let url = "https://api.openai.com/v1/responses";
        let id = format!("req_{}", "0a".repeat(16));
        let header = |v: &str| ("x-request-id".to_owned(), v.to_owned());
        let find = |url, headers: &[_], secrets: &[&str]| {
            request_id(Family("openai"), url, headers, secrets)
                .map(|(p, id)| (p, id.map(str::to_owned)))
        };
        assert_eq!(find(url, &[header(&id)], &["key"]), Some(("openai", Some(id.clone()))));
        assert_eq!(find(url, &[header(&id), header(&id)], &[]), Some(("openai", None)));
        assert_eq!(find(url, &[header("req_x")], &[]), Some(("openai", None)));
        assert_eq!(find(url, &[header(&id)], &["xx0A0a0a0ayy"]), Some(("openai", None)));
        assert_eq!(find("https://api.openai.com/v1/x", &[header(&id)], &[]), None);
    }
}
