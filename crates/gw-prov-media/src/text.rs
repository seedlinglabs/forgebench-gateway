//! Text checks as Python makes them.

use crate::unicode;
use gw_types::{PyStyle, Secret, Value, py_dumps};

/// `str.isspace`. Rust leaves out the four separators below the space.
fn space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `str.strip()`.
pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(space)
}

/// `bool(text.strip())`.
pub(crate) fn visible(text: &str) -> bool {
    text.chars().any(|c| !space(c))
}

/// `_text(value, limit)` of `transcription.py`. The limit is in characters.
pub(crate) fn short(text: &str, limit: usize) -> bool {
    visible(text) && !text.contains('\0') && text.chars().nth(limit).is_none()
}

/// A key that can stand in a header.
pub(crate) fn credential(key: &Secret) -> bool {
    let key = key.expose();
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic())
}

/// The extension of `[\w -][\w .-]{0,248}\.EXTENSION`, for a name of up to 255 bytes.
pub(crate) fn extension(name: &str) -> Option<&str> {
    let (stem, extension) = name.rsplit_once('.')?;
    let mut chars = stem.chars();
    let first = chars.next()?;
    let part = |c: char| c == ' ' || c == '-' || unicode::word(c);
    (name.len() <= 255
        && part(first)
        && chars.clone().count() <= 248
        && chars.all(|c| c == '.' || part(c)))
    .then_some(extension)
}

/// A file name of an accepted audio format.
pub(crate) fn audio_name(name: &str) -> bool {
    const FORMATS: [&str; 9] = ["flac", "m4a", "mp3", "mp4", "mpeg", "mpga", "ogg", "wav", "webm"];
    extension(name).is_some_and(|e| FORMATS.iter().any(|f| e.eq_ignore_ascii_case(f)))
}

/// `audio/…`, `video/mp4`, `video/webm` or `application/octet-stream`, without parameters.
pub(crate) fn audio_type(mime: &str) -> bool {
    subtype(mime, |sub| {
        (1..=64).contains(&sub.len())
            && sub.starts_with(|c: char| c.is_ascii_alphanumeric())
            && sub.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
    })
}

/// The same with Deepgram's looser rule for `audio/…`.
pub(crate) fn deepgram_type(mime: &str) -> bool {
    subtype(mime, |sub| {
        !sub.is_empty() && sub.bytes().all(|b| b.is_ascii_alphanumeric() || b".+_-".contains(&b))
    })
}

fn subtype(mime: &str, audio: impl Fn(&str) -> bool) -> bool {
    match mime.split_at_checked(6) {
        Some((kind, sub)) if kind.eq_ignore_ascii_case("audio/") => audio(sub),
        _ => ["video/mp4", "video/webm", "application/octet-stream"]
            .iter()
            .any(|known| mime.eq_ignore_ascii_case(known)),
    }
}

/// Two letters.
pub(crate) fn language(text: &str) -> bool {
    text.len() == 2 && text.bytes().all(|b| b.is_ascii_alphabetic())
}

/// A JSON string.
pub(crate) fn quoted(text: &str) -> String {
    // A string always prints.
    py_dumps(&Value::from(text), PyStyle::CompactUnicode).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        for good in ["a.wav", "-.MP3", " x.y.ogg", "über_1.flac", "٣.webm", "a..wav"] {
            assert!(audio_name(good), "{good}");
        }
        for bad in ["", ".wav", "wav", "a.txt", "a/b.wav", ".a.wav", "a\n.wav", "a.wav ", "Ⓐ.wav"]
        {
            assert!(!audio_name(bad), "{bad}");
        }
        assert!(audio_name(&("a".repeat(249) + ".wav")));
        assert!(!audio_name(&("a".repeat(250) + ".wav")));
        assert!(!audio_name(&("é".repeat(126) + ".wav")));
    }

    #[test]
    fn types_and_text() {
        assert!(audio_type("AUDIO/x-wav") && audio_type("video/WebM"));
        assert!(!audio_type("audio/") && !audio_type("audio/a_b") && !audio_type("video/ogg"));
        assert!(!audio_type("audio/wav; codecs=1") && deepgram_type("audio/_"));
        assert!(!audio_type("audioé") && !visible("\x1f\u{85}\u{3000}"));
        assert!(short("éé", 2) && !short("ééé", 2) && !short("a\0", 9));
        assert_eq!(strip("\x1c a \u{2028}"), "a");
        assert_eq!(quoted("a\"\n€"), r#""a\"\n€""#);
    }
}
