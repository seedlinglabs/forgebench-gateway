//! Exact token counts from local tiktoken vocabularies (`gateway_core/offline_tokenizer.py`).
//!
//! The patterns, vocabulary digests and model list come from tiktoken 0.12.0, MIT License,
//! Copyright (c) 2022 OpenAI, Shantanu Jain. `NOTICE.md` holds the licence text.
//!
//! tiktoken splits text with a backtracking regular expression. The two patterns are written out
//! by hand here: no extra dependency, and no input that makes them slow.

use crate::base64::decode_strict;
use crate::unicode::{Class, class};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};
use std::io::Read;
use std::path::Path;

const MAX_VOCABULARY_BYTES: u64 = 4 * 1024 * 1024;
/// Characters per chunk. The proxy the gateway replaces cuts there too, so counts match its
/// counts, and one long word can't cost much.
const CHUNK: usize = 1024;

/// Exact names. A prefix would also match invented snapshots.
const O200K_MODELS: [&str; 55] = [
    "chatgpt-4o-latest",
    "gpt-4o",
    "gpt-4o-2024-05-13",
    "gpt-4o-2024-08-06",
    "gpt-4o-2024-11-20",
    "gpt-4o-mini",
    "gpt-4o-mini-2024-07-18",
    "gpt-4o-search-preview",
    "gpt-4o-search-preview-2025-03-11",
    "gpt-4o-mini-search-preview",
    "gpt-4o-mini-search-preview-2025-03-11",
    "gpt-4.1",
    "gpt-4.1-2025-04-14",
    "gpt-4.1-mini",
    "gpt-4.1-mini-2025-04-14",
    "gpt-4.1-nano",
    "gpt-4.1-nano-2025-04-14",
    "gpt-4.5-preview",
    "gpt-4.5-preview-2025-02-27",
    "gpt-5",
    "gpt-5-2025-08-07",
    "gpt-5-chat-latest",
    "gpt-5-mini",
    "gpt-5-mini-2025-08-07",
    "gpt-5-nano",
    "gpt-5-nano-2025-08-07",
    "gpt-5-search-api",
    "gpt-5-search-api-2025-10-14",
    "gpt-5.1",
    "gpt-5.1-2025-11-13",
    "gpt-5.1-chat-latest",
    "gpt-5.2",
    "gpt-5.2-2025-12-11",
    "gpt-5.2-chat-latest",
    "gpt-5.3-chat-latest",
    "gpt-5.4",
    "gpt-5.4-2026-03-05",
    "gpt-5.4-mini",
    "gpt-5.4-mini-2026-03-17",
    "gpt-5.4-nano",
    "gpt-5.4-nano-2026-03-17",
    "gpt-5.5",
    "gpt-5.5-2026-04-23",
    "o1",
    "o1-2024-12-17",
    "o1-preview",
    "o1-preview-2024-09-12",
    "o1-mini",
    "o1-mini-2024-09-12",
    "o3",
    "o3-2025-04-16",
    "o3-mini",
    "o3-mini-2025-01-31",
    "o4-mini",
    "o4-mini-2025-04-16",
];

/// Why a vocabulary can't be used. The operator sees it at startup.
#[derive(Debug)]
#[allow(missing_docs)]
pub enum VocabularyError {
    /// Missing or unreadable.
    Read { file: &'static str, error: std::io::Error },
    /// Larger than 4 MiB.
    TooLarge { file: &'static str },
    /// Not the published file.
    Digest { file: &'static str },
}

impl fmt::Display for VocabularyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { file, error } => write!(f, "cannot read {file}: {error}"),
            Self::TooLarge { file } => write!(f, "tokenizer vocabulary exceeds 4 MiB: {file}"),
            Self::Digest { file } => {
                write!(f, "SHA-256 mismatch for tokenizer vocabulary: {file}")
            }
        }
    }
}
impl std::error::Error for VocabularyError {}

/// Fast and not keyed. The table holds a fixed, published vocabulary, so nobody can make its
/// entries collide.
#[derive(Default)]
struct Fold(u64);
impl Hasher for Fold {
    fn write(&mut self, bytes: &[u8]) {
        for part in bytes.chunks(8) {
            let word = part.iter().fold(0u64, |w, b| w << 8 | u64::from(*b));
            self.write_u64(word ^ (part.len() as u64) << 56);
        }
    }
    fn write_u64(&mut self, word: u64) {
        let mixed = (self.0 ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = mixed ^ mixed >> 29;
    }
    fn write_usize(&mut self, _: usize) {}
    fn finish(&self) -> u64 {
        self.0
    }
}
type Ranks = HashMap<Box<[u8]>, u32, BuildHasherDefault<Fold>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pattern {
    Cl100k,
    O200k,
}

/// One vocabulary.
pub struct Encoding {
    ranks: Ranks,
    pattern: Pattern,
}

impl fmt::Debug for Encoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Encoding({:?}, {} tokens)", self.pattern, self.ranks.len())
    }
}

/// Both vocabularies. Load once and share.
#[derive(Debug)]
pub struct OfflineTokenizers {
    cl100k: Encoding,
    o200k: Encoding,
}

impl OfflineTokenizers {
    /// Read `cl100k_base.tiktoken` and `o200k_base.tiktoken` and check their digests.
    ///
    /// # Errors
    /// If a file is missing, too large or not the published one.
    pub fn load(directory: &Path) -> Result<Self, VocabularyError> {
        Ok(Self {
            cl100k: Encoding::load(
                directory,
                "cl100k_base.tiktoken",
                "223921b76ee99bde995b7ff738513eef100fb51d18c93597a113bcffe865b2a7",
                Pattern::Cl100k,
            )?,
            o200k: Encoding::load(
                directory,
                "o200k_base.tiktoken",
                "446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d",
                Pattern::O200k,
            )?,
        })
    }

    /// Select by the provider's own model name. Unknown ones get `cl100k_base`.
    #[must_use]
    pub fn for_model(&self, model: &str) -> &Encoding {
        if O200K_MODELS.contains(&model) { &self.o200k } else { &self.cl100k }
    }
}

impl Encoding {
    fn load(
        directory: &Path,
        file: &'static str,
        digest: &str,
        pattern: Pattern,
    ) -> Result<Self, VocabularyError> {
        let read = |error| VocabularyError::Read { file, error };
        let mut data = Vec::new();
        let source = std::fs::File::open(directory.join(file)).map_err(read)?;
        source.take(MAX_VOCABULARY_BYTES + 1).read_to_end(&mut data).map_err(read)?;
        if data.len() as u64 > MAX_VOCABULARY_BYTES {
            return Err(VocabularyError::TooLarge { file });
        }
        let found: String = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
        if found != digest {
            return Err(VocabularyError::Digest { file });
        }
        let mut ranks = Ranks::default();
        for line in data.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
            // The digest matched, so every line is good.
            let entry = line.iter().position(|b| *b == b' ').and_then(|space| {
                let (token, rank) = line.split_at_checked(space)?;
                let rank = std::str::from_utf8(rank).ok()?.trim().parse().ok()?;
                Some((decode_strict(token)?.into_boxed_slice(), rank))
            });
            let (token, rank) = entry.ok_or(VocabularyError::Digest { file })?;
            ranks.insert(token, rank);
        }
        Ok(Self { ranks, pattern })
    }

    /// Tokens of a text, cut into chunks of 1,024 characters first.
    #[must_use]
    pub fn count(&self, text: &str) -> u64 {
        let mut total = 0;
        let mut rest = text;
        while !rest.is_empty() {
            let cut = rest.char_indices().nth(CHUNK).map_or(rest.len(), |(at, _)| at);
            let (chunk, after) = rest.split_at_checked(cut).unwrap_or((rest, ""));
            total += self.chunk(chunk);
            rest = after;
        }
        total
    }

    fn chunk(&self, text: &str) -> u64 {
        let mut total = 0;
        let mut rest = text;
        while !rest.is_empty() {
            let size = match self.pattern {
                Pattern::Cl100k => cl100k_piece(rest),
                Pattern::O200k => o200k_piece(rest),
            };
            // Every branch takes at least one character. Never loop forever if that is wrong.
            let (piece, after) = rest.split_at_checked(size.max(1)).unwrap_or((rest, ""));
            total += self.piece(piece.as_bytes());
            rest = after;
        }
        total
    }

    fn rank(&self, bytes: Option<&[u8]>) -> u32 {
        bytes.and_then(|bytes| self.ranks.get(bytes)).copied().unwrap_or(u32::MAX)
    }

    /// Tokens of one piece: merge the pair with the lowest rank until there is none.
    fn piece(&self, piece: &[u8]) -> u64 {
        if piece.len() == 1 || self.ranks.contains_key(piece) {
            return 1;
        }
        // `next[i]` is where the part that starts at `i` ends, `rank[i]` the rank of joining it
        // with the part after it.
        let n = piece.len();
        let mut next: Vec<usize> = (1..=n).collect();
        let mut previous: Vec<usize> = (0..n).map(|i| i.wrapping_sub(1)).collect();
        let end = |next: &[usize], i: usize| next.get(i).copied();
        let mut rank: Vec<u32> = (0..n).map(|i| self.rank(piece.get(i..i + 2))).collect();
        let mut heap: BinaryHeap<_> = rank
            .iter()
            .enumerate()
            .filter(|(_, r)| **r != u32::MAX)
            .map(|(i, r)| Reverse((*r, i)))
            .collect();
        let mut parts = n as u64;
        while let Some(Reverse((r, i))) = heap.pop() {
            // Entries of parts that changed since are stale.
            if rank.get(i) != Some(&r) {
                continue;
            }
            let Some(middle) = end(&next, i) else { continue };
            let Some(stop) = end(&next, middle) else { continue };
            parts -= 1;
            if let Some(slot) = next.get_mut(i) {
                *slot = stop;
            }
            if let Some(slot) = rank.get_mut(middle) {
                *slot = u32::MAX;
            }
            if let Some(slot) = previous.get_mut(stop) {
                *slot = i;
            }
            let before = previous.get(i).copied().filter(|b| *b < n);
            for start in [Some(i), before].into_iter().flatten() {
                let joined = end(&next, start)
                    .and_then(|m| end(&next, m))
                    .map_or(u32::MAX, |stop| self.rank(piece.get(start..stop)));
                if let Some(slot) = rank.get_mut(start) {
                    *slot = joined;
                }
                if joined != u32::MAX {
                    heap.push(Reverse((joined, start)));
                }
            }
        }
        parts
    }
}

fn first(text: &str) -> Option<char> {
    text.chars().next()
}
fn is_letter(c: char) -> bool {
    matches!(class(c), Class::Upper | Class::Lower | Class::Letter)
}
fn is_number(c: char) -> bool {
    class(c) == Class::Number
}
/// `[^\s\p{L}\p{N}]`.
fn is_symbol(c: char) -> bool {
    !c.is_whitespace() && !is_letter(c) && !is_number(c)
}
fn is_break(c: char) -> bool {
    matches!(c, '\r' | '\n')
}
/// Bytes of the longest start of `text` in which every character passes.
fn run(text: &str, pass: impl Fn(char) -> bool) -> usize {
    text.find(|c| !pass(c)).unwrap_or(text.len())
}
fn from(text: &str, at: usize) -> &str {
    text.get(at..).unwrap_or_default()
}
/// `\p{N}{1,3}`.
fn digits(text: &str) -> usize {
    text.chars().take(3).take_while(|c| is_number(*c)).map(char::len_utf8).sum()
}
/// The end of a contraction such as `'s` or `'LL`, or 0. U+017F is an "s" without case.
fn contraction(text: &str) -> usize {
    let Some(after) = text.strip_prefix('\'') else { return 0 };
    let mut chars = after.chars();
    let lower =
        |c: Option<char>| c.map(|c| if c == '\u{17f}' { 's' } else { c.to_ascii_lowercase() });
    let one = chars.next();
    match (lower(one), lower(chars.next())) {
        (Some('s' | 'd' | 'm' | 't'), _) => 1 + one.map_or(0, char::len_utf8),
        (Some('l'), Some('l')) | (Some('v' | 'r'), Some('e')) => 3,
        _ => 0,
    }
}

/// ` ?[^\s\p{L}\p{N}]+` and then characters that pass `tail`.
fn symbols(text: &str, tail: impl Fn(char) -> bool) -> usize {
    let space = usize::from(text.starts_with(' '));
    let body = run(from(text, space), is_symbol);
    if body == 0 {
        return 0;
    }
    let at = space + body;
    at + run(from(text, at), tail)
}

/// The white space at the start of a text: up to its last line break, or all of it at the end of
/// the text, or all but the last character. The rest goes with the next word.
fn space(text: &str, all_at_end_first: bool) -> usize {
    let all = run(text, char::is_whitespace);
    let head = text.get(..all).unwrap_or_default();
    if all_at_end_first && all == text.len() {
        return all;
    }
    if let Some(at) = head.rfind(is_break) {
        return at + 1;
    }
    if all == text.len() {
        return all;
    }
    match head.char_indices().next_back() {
        Some((at @ 1.., _)) => at,
        _ => all,
    }
}

/// Bytes of the next match of
/// `'(?i:[sdmt]|ll|ve|re)|[^\r\n\p{L}\p{N}]?+\p{L}++|\p{N}{1,3}+| ?[^\s\p{L}\p{N}]++[\r\n]*+|\s++$|\s*[\r\n]|\s+(?!\S)|\s`.
fn cl100k_piece(text: &str) -> usize {
    let Some(c) = first(text) else { return 0 };
    let short = contraction(text);
    if short > 0 {
        return short;
    }
    if is_number(c) {
        return digits(text);
    }
    let prefix = if is_letter(c) || is_break(c) { 0 } else { c.len_utf8() };
    let letters = run(from(text, prefix), is_letter);
    if letters > 0 {
        return prefix + letters;
    }
    match symbols(text, is_break) {
        0 => space(text, true),
        n => n,
    }
}

/// `[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]`.
fn is_head(c: char) -> bool {
    matches!(class(c), Class::Upper | Class::Letter | Class::Mark)
}
/// `[\p{Ll}\p{Lm}\p{Lo}\p{M}]`.
fn is_tail(c: char) -> bool {
    matches!(class(c), Class::Lower | Class::Letter | Class::Mark)
}

/// `HEAD*TAIL+`, with the backtracking that lets the head give characters back.
fn lower_word(text: &str) -> usize {
    let head = run(text, is_head);
    let tail = run(from(text, head), is_tail);
    if tail > 0 {
        return head + tail;
    }
    let last = text.get(..head).unwrap_or_default().char_indices().rfind(|(_, c)| is_tail(*c));
    last.map_or(0, |(at, c)| at + c.len_utf8())
}

/// `HEAD+TAIL*`.
fn upper_word(text: &str) -> usize {
    let head = run(text, is_head);
    if head == 0 { 0 } else { head + run(from(text, head), is_tail) }
}

/// Bytes of the next match of tiktoken's `o200k_base` pattern.
fn o200k_piece(text: &str) -> usize {
    let Some(c) = first(text) else { return 0 };
    if is_number(c) {
        return digits(text);
    }
    let prefix = if is_letter(c) || is_break(c) { 0 } else { c.len_utf8() };
    for word in [lower_word, upper_word] {
        // The optional first character is tried first. A mark can be one, or part of the word.
        for skip in [prefix, 0] {
            let size = word(from(text, skip));
            if size > 0 {
                let at = skip + size;
                return at + contraction(from(text, at));
            }
        }
    }
    match symbols(text, |c| is_break(c) || c == '/') {
        0 => space(text, false),
        n => n,
    }
}
