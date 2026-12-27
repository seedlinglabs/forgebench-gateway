//! Character classes as Python and tiktoken see them.

use crate::unicode_tables::{CLASSES, PRINTABLE, WORD};

/// Letter classes of the tokenizer patterns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Class {
    /// Space, punctuation, symbols, controls and unassigned.
    Other,
    /// Lu and Lt.
    Upper,
    /// Ll.
    Lower,
    /// Lm and Lo.
    Letter,
    /// M. Not a letter in either pattern.
    Mark,
    /// N.
    Number,
}

pub(crate) fn class(c: char) -> Class {
    match c {
        'a'..='z' => return Class::Lower,
        'A'..='Z' => return Class::Upper,
        '0'..='9' => return Class::Number,
        '\0'..='\x7f' => return Class::Other,
        _ => {}
    }
    let at = CLASSES.partition_point(|start| start >> 3 <= c as u32);
    match at.checked_sub(1).and_then(|i| CLASSES.get(i)).map_or(0, |entry| entry & 7) {
        1 => Class::Upper,
        2 => Class::Lower,
        3 => Class::Letter,
        4 => Class::Mark,
        5 => Class::Number,
        _ => Class::Other,
    }
}

fn inside(table: &[u32], c: char) -> bool {
    table.partition_point(|start| *start <= c as u32) % 2 == 1
}

/// `\w` of a Python `str` pattern.
pub(crate) fn is_word(c: char) -> bool {
    if c.is_ascii() { c.is_ascii_alphanumeric() || c == '_' } else { inside(&WORD, c) }
}

/// `str.isprintable` for one character.
pub(crate) fn is_printable(c: char) -> bool {
    if c.is_ascii() { (' '..='~').contains(&c) } else { inside(&PRINTABLE, c) }
}
