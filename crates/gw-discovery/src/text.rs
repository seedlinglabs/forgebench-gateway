//! Python's idea of white space.

/// `str.isspace`. Unlike Rust, Python counts U+001C to U+001F.
pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.strip`
pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `not text.strip()`
pub(crate) fn is_blank(text: &str) -> bool {
    text.chars().all(is_space)
}
