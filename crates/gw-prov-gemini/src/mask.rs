//! Hide credentials in text that came from a provider. A copy of `gw-http-client`'s function,
//! because a translator must not depend on the client. See INTERFACE_NOTES.md.

/// `text` with each secret and anything that looks like a key replaced.
pub(crate) fn mask<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>) -> String {
    let mut secrets: Vec<&str> = secrets.into_iter().filter(|s| !s.is_empty()).collect();
    // A key that starts with another key must not leave its tail behind.
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut text = text.to_owned();
    for secret in secrets {
        if text.contains(secret) {
            text = text.replace(secret, "***");
        }
    }
    for (find, with) in [
        (bearer as fn(&str) -> Option<usize>, "Bearer ***"),
        (|s| key(s, "sk-", 8, |b| b == b'_' || b == b'-'), "***"),
        (|s| key(s, "AIza", 20, |b| b == b'_' || b == b'-'), "***"),
    ] {
        text = substitute(text, find, with);
    }
    text
}

/// Replace every match that starts at a word boundary. `find` gives the length of a match.
fn substitute(text: String, find: fn(&str) -> Option<usize>, with: &str) -> String {
    let (mut out, mut copied, mut at, mut word) = (String::new(), 0, 0, false);
    while let Some(c) = text[at..].chars().next() {
        match if word { None } else { find(&text[at..]) } {
            Some(n) => {
                out.push_str(&text[copied..at]);
                out.push_str(with);
                at += n;
                copied = at;
                word = text[..at].chars().next_back().is_some_and(is_word);
            }
            None => {
                at += c.len_utf8();
                word = is_word(c);
            }
        }
    }
    if copied == 0 {
        return text;
    }
    out.push_str(&text[copied..]);
    out
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Length of `prefix` and at least `least` more characters of a key.
fn key(text: &str, prefix: &str, least: usize, extra: fn(u8) -> bool) -> Option<usize> {
    let n = text
        .strip_prefix(prefix)?
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || extra(*b))
        .count();
    (n >= least).then_some(prefix.len() + n)
}

fn bearer(text: &str) -> Option<usize> {
    let (word, rest) = text.split_at_checked(6)?;
    let token =
        rest.trim_start_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c));
    if !word.eq_ignore_ascii_case("bearer") || token.len() == rest.len() {
        return None;
    }
    Some(text.len() - token.len() + key(token, "", 8, |b| b"._~+/=-".contains(&b))?)
}
