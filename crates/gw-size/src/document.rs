//! Inline documents (`gateway_core/document_probe.py`).

use crate::base64::decode_padded;
use crate::unicode::is_word;
use memchr::memmem;

/// The bytes of a `data:<mime>;base64,...` URI.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Inline {
    /// Empty if the URI has none. The case is the client's: compare with
    /// [`str::eq_ignore_ascii_case`].
    pub mime: String,
    /// Decoded bytes.
    pub data: Vec<u8>,
}

/// Python's `inline_bytes`. `limit` stops after about that many decoded bytes.
#[must_use]
pub fn inline_bytes(uri: &str, limit: Option<usize>) -> Option<Inline> {
    let (mime, payload) = split_data_uri(uri)?;
    let mut payload = payload.as_bytes();
    if let Some(limit) = limit {
        // One character is one byte up to the first non-ASCII one, and that one is an error.
        payload = payload.get(..limit / 3 * 4).unwrap_or(payload);
    }
    Some(Inline { mime: mime.to_owned(), data: decode_padded(payload)? })
}

/// `^data:([\w.+-]+/[\w.+-]+)?(?:;[^,]*)?;base64,` without case: the media type and the payload.
pub(crate) fn split_data_uri(uri: &str) -> Option<(&str, &str)> {
    let scheme = uri.get(..5)?;
    if !scheme.eq_ignore_ascii_case("data:") {
        return None;
    }
    let after = uri.get(5..)?;
    let token = |text: &str| {
        text.find(|c| !(is_word(c) || matches!(c, '.' | '+' | '-'))).unwrap_or(text.len())
    };
    let main = token(after);
    let mut mime = 0;
    if main > 0
        && let Some(sub) = after.get(main..)?.strip_prefix('/')
        && token(sub) > 0
    {
        mime = main + 1 + token(sub);
    }
    let options = after.get(mime..)?;
    let comma = options.find(',')?;
    // Nothing but the last option matters, and the first character has to start one.
    let options = options.get(..comma)?;
    let last = options.strip_prefix(';').and_then(|_| options.rsplit(';').next())?;
    // U+017F is an "s" to Python when case is ignored.
    if !last.eq_ignore_ascii_case("base64")
        && !last.replace('\u{17f}', "s").eq_ignore_ascii_case("base64")
    {
        return None;
    }
    Some((after.get(..mime)?, after.get(mime + comma + 1..)?))
}

/// Pages of a PDF by its `/Type /Page` objects. `None` if there is none, or if some may be hidden
/// in object streams.
///
/// Python's `pdf_pages`.
#[must_use]
pub fn pdf_pages(raw: &[u8]) -> Option<u64> {
    if memmem::find(raw, b"/ObjStm").is_some() {
        return None;
    }
    let pages = memmem::find_iter(raw, b"/Type").filter(|at| {
        let after = raw.get(at + 5..).unwrap_or_default();
        let space = after.iter().take_while(|c| matches!(c, b'\t'..=b'\r' | b' ')).count();
        match after.get(space..).and_then(|rest| rest.strip_prefix(b"/Page")) {
            Some([next, ..]) => !(next.is_ascii_alphanumeric() || *next == b'_'),
            Some([]) => true,
            None => false,
        }
    });
    Some(pages.count() as u64).filter(|n| *n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_uris() {
        for (uri, want) in [
            ("data:image/png;base64,AAAA", Some(("image/png", "AAAA"))),
            ("DATA:;BASE64,", Some(("", ""))),
            ("data:a/b;x=1;q;base64,x,y", Some(("a/b", "x,y"))),
            ("data:base64,AAAA", None),
            ("data:a/b;base64;x,AAAA", None),
            ("data:a/;base64,AAAA", None),
            ("data:a/b/c;base64,AAAA", None),
            ("data:;ba\u{17f}e64,AA", Some(("", "AA"))),
            ("data:é/x;base64,AA", Some(("é/x", "AA"))),
            ("data", None),
            ("dataé;base64,", None),
        ] {
            assert_eq!(split_data_uri(uri), want, "{uri}");
        }
    }

    #[test]
    fn pages() {
        assert_eq!(pdf_pages(b"/Type /Page /Type/Pages /Type\n/Page>"), Some(2));
        assert_eq!(pdf_pages(b"/Type /Page"), Some(1));
        assert_eq!(pdf_pages(b"/Type /Page /ObjStm"), None);
        assert_eq!(pdf_pages(b""), None);
    }
}
