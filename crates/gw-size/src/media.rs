//! Attachment sizes and their ceilings per provider (`gateway_core/media_sizing.py`).
//!
//! The limits are the providers' published ones. The Python module holds the links.

use crate::audio::looks_like_audio;
use crate::base64::{decode_padded, decode_strict};
use crate::document::{inline_bytes, pdf_pages, split_data_uri};
use gw_types::Value;

/// The longest text a speech call may ask for, in characters.
pub const MAX_SPEECH_CHARACTERS: usize = 40_000;
/// What one image costs at Claude's highest resolution.
pub const CLAUDE_IMAGE_TOKENS: u64 = 4784;
/// Gemini's rate for input audio.
pub const AUDIO_TOKENS_PER_SECOND: u64 = 32;

/// Width and height in pixels.
pub type Dims = (u32, u32);

const ASSUMED_AUDIO_BYTES_PER_SECOND: f64 = 4000.0;
const WAV_HEAD_B64_CHARS: usize = 4096;
const GEMINI_MAX_IMAGES: usize = 3600;
const GEMINI_MAX_PDF_PAGES: u64 = 1000;
const GEMINI_PDF_TOKENS_PER_PAGE: u64 = 258;
const GEMINI3_PDF_TOKENS_PER_PAGE: u64 = 1120;
const GEMINI_MAX_AUDIO_SECONDS: f64 = 9.5 * 3600.0;
const CLAUDE_PDF_TEXT_TOKENS_PER_PAGE: u64 = 3000;
const OPENAI_MAX_IMAGES: usize = 1500;
/// An image's size is in its header. Never decode more.
const PEEK_BYTES: usize = 4 * 1024 * 1024;

/// Which published limits apply to a model name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Limits {
    Claude,
    /// Gemini 3 and later.
    Gemini3,
    /// Before Gemini 3 on Vertex AI.
    VertexGemini,
    /// Before Gemini 3 in the Gemini API, which counts tiles.
    Gemini,
    OpenAi,
    Unknown,
}

fn limits(model: &str) -> Limits {
    let m = model.to_lowercase();
    if m.contains("claude") {
        Limits::Claude
    } else if m.contains("gemini") {
        if gemini_major(&m) >= 3 {
            Limits::Gemini3
        } else if m.starts_with("vertex-") && !m.starts_with("vertex-express-") {
            Limits::VertexGemini
        } else {
            Limits::Gemini
        }
    } else if is_openai(&m) {
        Limits::OpenAi
    } else {
        Limits::Unknown
    }
}

/// The first `gemini-(\d+)`, or 0.
fn gemini_major(m: &str) -> u64 {
    m.match_indices("gemini-")
        .find_map(|(at, prefix)| {
            let digits = m.get(at + prefix.len()..)?;
            let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
            let digits = digits.get(..end).filter(|d| !d.is_empty())?;
            Some(digits.parse().unwrap_or(u64::MAX))
        })
        .unwrap_or(0)
}

/// `(^|[-/.])(gpt|o[1-9])(-|\d|$)`.
fn is_openai(m: &str) -> bool {
    let b = m.as_bytes();
    (0..b.len()).any(|at| {
        let starts = at == 0 || matches!(b.get(at - 1), Some(b'-' | b'/' | b'.'));
        let after = match b.get(at..) {
            Some([b'g', b'p', b't', after @ ..]) | Some([b'o', b'1'..=b'9', after @ ..]) => after,
            _ => return false,
        };
        // `$` also matches before a final line feed.
        starts && matches!(after, [] | [b'\n'] | [b'-' | b'0'..=b'9', ..])
    })
}

/// 258 tokens for a small image, else 258 for each tile.
fn gemini_tiles(dims: Option<Dims>) -> Option<u128> {
    let (w, h) = dims?;
    if w <= 384 && h <= 384 {
        return Some(258);
    }
    let crop = (f64::from(w.min(h)) / 1.5).floor().max(1.0);
    let tiles = |side: u32| (f64::from(side) / crop).ceil() as u128;
    Some(258 * tiles(w) * tiles(h))
}

/// The most tokens one image can cost. `None` if the provider publishes no limit.
fn image_token_bound(limits: Limits, low_detail: bool, dims: Option<Dims>) -> Option<u128> {
    match limits {
        Limits::Claude => Some(u128::from(CLAUDE_IMAGE_TOKENS)),
        Limits::Gemini3 => Some(2000),
        Limits::VertexGemini => Some(258),
        Limits::Gemini => gemini_tiles(dims),
        Limits::OpenAi => Some(if low_detail { 2833 } else { 73_800 }),
        Limits::Unknown => None,
    }
}

/// Every image of a request. `None` is unbounded.
pub(crate) fn image_tokens_bound(
    model: Option<&str>,
    images: usize,
    low_detail: usize,
    dims: &[Option<Dims>],
    context_window: Option<u64>,
) -> Option<u128> {
    if images == 0 {
        return Some(0);
    }
    let limits = model.map(limits);
    let cap = match limits {
        Some(Limits::Claude) if context_window.is_some_and(|w| w <= 200_000) => 100,
        Some(Limits::Claude) => 600,
        Some(Limits::Gemini3 | Limits::VertexGemini | Limits::Gemini) => GEMINI_MAX_IMAGES,
        Some(Limits::OpenAi) => OPENAI_MAX_IMAGES,
        Some(Limits::Unknown) | None => images,
    };
    let mut each = Vec::with_capacity(images.max(dims.len()));
    for i in 0..images.max(dims.len()) {
        let low = i < low_detail;
        each.push(match limits {
            Some(limits) => image_token_bound(limits, low, dims.get(i).copied().flatten())?,
            // Without a model: the dearest of the providers above.
            None if low => u128::from(CLAUDE_IMAGE_TOKENS),
            None => 73_800,
        });
    }
    // The provider refuses a request with more images. Count the dearest ones.
    each.sort_unstable_by(|a, b| b.cmp(a));
    Some(each.iter().take(cap).sum())
}

/// The dearest of OpenAI's two size rules. Images are only ever made smaller: patches of 32 pixels
/// cost up to 2.46 tokens each, and tile models take at most 8 tiles.
fn openai_image_tokens(dims: Option<Dims>) -> u64 {
    let Some((w, h)) = dims else { return 73_800 };
    let patches = (u64::from(w.div_ceil(32)) * u64::from(h.div_ceil(32))).min(30_000);
    (patches * 246).div_ceil(100).max(1445)
}

/// The most tokens that all images of a request are billed as. `None` if no rule is published.
///
/// The family decides where it can, because the operator chooses Azure's deployment names. What a
/// client asks for with `detail` doesn't count: on patch models `low` can cost more than `high`.
/// Python's `billed_image_tokens` believes `low` for OpenAI models at other providers.
#[must_use]
pub fn billed_image_tokens(family: &str, model: &str, dims: &[Option<Dims>]) -> Option<u64> {
    if family == "azure" || (family == "openai" && model.contains("gpt-4o-mini")) {
        return (dims.len() as u64).checked_mul(73_800);
    }
    if family == "openai" {
        return dims.iter().try_fold(0_u64, |sum, d| sum.checked_add(openai_image_tokens(*d)));
    }
    let model = if family == "anthropic" { "claude" } else { model };
    let total = image_tokens_bound(Some(model), dims.len(), 0, dims, None)?;
    u64::try_from(total).ok()
}

/// Every PDF of a request. `None` is unbounded.
pub(crate) fn pdf_tokens_bound(
    model: Option<&str>,
    pages: &[Option<u64>],
    context_window: Option<u64>,
) -> Option<u128> {
    if pages.is_empty() {
        return Some(0);
    }
    match limits(model?) {
        found @ (Limits::Gemini3 | Limits::VertexGemini | Limits::Gemini) => {
            let per_page = if found == Limits::Gemini3 {
                GEMINI3_PDF_TOKENS_PER_PAGE
            } else {
                GEMINI_PDF_TOKENS_PER_PAGE
            };
            let cap = GEMINI_MAX_PDF_PAGES;
            Some(pages.iter().map(|p| u128::from(p.unwrap_or(cap).min(cap) * per_page)).sum())
        }
        Limits::Claude => {
            let cap = if context_window.is_some_and(|w| w < 1_000_000) { 100 } else { 600 };
            // The limit is on the whole request.
            let total: u128 = pages.iter().map(|p| u128::from(p.unwrap_or(cap))).sum();
            let per_page = CLAUDE_PDF_TEXT_TOKENS_PER_PAGE + CLAUDE_IMAGE_TOKENS;
            Some(total.min(u128::from(cap)) * u128::from(per_page))
        }
        _ => None,
    }
}

/// Every sound clip of a request, in tokens. `None` is unbounded.
pub(crate) fn audio_tokens_bound(model: Option<&str>, seconds: &[Option<f64>]) -> Option<f64> {
    if !model.is_some_and(|m| m.to_lowercase().contains("gemini")) {
        return None;
    }
    let total = py_sum(seconds.iter().map(|s| s.unwrap_or(GEMINI_MAX_AUDIO_SECONDS)));
    Some(total.min(GEMINI_MAX_AUDIO_SECONDS) * AUDIO_TOKENS_PER_SECOND as f64)
}

/// Python 3.12's `sum` of floats, which carries the rounding error along.
fn py_sum(values: impl Iterator<Item = f64>) -> f64 {
    let (mut sum, mut lost) = (0.0f64, 0.0f64);
    for x in values {
        let next = sum + x;
        lost += if sum.abs() >= x.abs() { (sum - next) + x } else { (x - next) + sum };
        sum = next;
    }
    if lost != 0.0 && lost.is_finite() { sum + lost } else { sum }
}

/// Decoded size of an inline `text/*` file, at least as large as its tokens.
pub(crate) fn text_file_bytes(file: &Value) -> Option<u64> {
    let data = file.get("file_data")?.as_str().filter(|d| d.starts_with("data:text/"))?;
    Some(after_comma_chars(data) * 3 / 4)
}

/// `len(text.split(",", 1)[-1])`.
pub(crate) fn after_comma_chars(text: &str) -> u64 {
    let payload = text.split_once(',').map_or(text, |(_, payload)| payload);
    chars(payload)
}

fn chars(text: &str) -> u64 {
    if text.is_ascii() { text.len() as u64 } else { text.chars().count() as u64 }
}

fn array<const N: usize>(raw: &[u8], at: usize) -> Option<[u8; N]> {
    raw.get(at..)?.first_chunk().copied()
}

/// Pixels from a PNG, GIF, JPEG or WebP header. The numbers are the file's claim: they can be 0.
///
/// Python's `image_dims`.
#[must_use]
pub fn image_dims(raw: &[u8]) -> Option<Dims> {
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        let (w, h) = (array(raw, 16)?, array(raw, 20)?);
        return Some((u32::from_be_bytes(w), u32::from_be_bytes(h)));
    }
    let u16_le = |at| array(raw, at).map(u16::from_le_bytes).map(u32::from);
    if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        return Some((u16_le(6)?, u16_le(8)?));
    }
    if raw.starts_with(b"RIFF") && raw.get(8..12) == Some(b"WEBP") {
        return match &array::<4>(raw, 12)? {
            b"VP8X" => {
                let u24 = |at| array(raw, at).map(|[a, b, c]| 1 + u32::from_le_bytes([a, b, c, 0]));
                Some((u24(24)?, u24(27)?))
            }
            b"VP8 " => Some((u16_le(26)? & 0x3FFF, u16_le(28)? & 0x3FFF)),
            b"VP8L" => {
                let bits = u32::from_le_bytes(array(raw, 21)?);
                Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1))
            }
            _ => None,
        };
    }
    if raw.starts_with(b"\xff\xd8") { jpeg_dims(raw) } else { None }
}

fn jpeg_dims(raw: &[u8]) -> Option<Dims> {
    let mut at = 2;
    // Bound the walk for long runs of padding or empty segments.
    for _ in 0..256 {
        let [first, marker, length @ .., _, h1, h2, w1, w2] = array::<9>(raw, at)?;
        if first != 0xFF {
            return None;
        }
        match marker {
            0xFF => at += 1,
            0xD8 | 0x01 | 0xD0..=0xD7 => at += 2,
            _ => {
                let length = usize::from(u16::from_be_bytes(length));
                if length < 2 || at + 2 + length > raw.len() || matches!(marker, 0x00 | 0xD9 | 0xDA)
                {
                    return None;
                }
                if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                    let side = |a, b| u32::from(u16::from_be_bytes([a, b]));
                    return (length >= 11).then(|| (side(w1, w2), side(h1, h2)));
                }
                at += 2 + length;
            }
        }
    }
    None
}

/// Pixels of an inline image, if both sides are known and not zero.
///
/// Python's `inline_image_dims`.
#[must_use]
pub fn inline_image_dims(uri: &str) -> Option<Dims> {
    let raw = inline_bytes(uri, Some(PEEK_BYTES))?.data;
    image_dims(&raw).filter(|(w, h)| *w > 0 && *h > 0)
}

/// Seconds of a WAV of `size` bytes from its first bytes. Only plain formats at the rates of
/// speech count, so that a forged header can't shrink the estimate to nothing.
fn wav_seconds(head: &[u8], size: u64) -> Option<f64> {
    if !head.starts_with(b"RIFF") || !looks_like_audio(head) {
        return None;
    }
    let mut at = 12usize;
    loop {
        let id = array::<4>(head, at)?;
        let length = u32::from_le_bytes(array(head, at + 4)?) as usize;
        if &id == b"fmt "
            && length >= 16
            && let Some(f) = array::<16>(head, at + 8)
        {
            let [t1, t2, c1, c2, r1, r2, r3, r4, _, _, _, _, _, _, b1, b2] = f;
            let tag = u16::from_le_bytes([t1, t2]);
            let channels = u64::from(u16::from_le_bytes([c1, c2]));
            let rate = u64::from(u32::from_le_bytes([r1, r2, r3, r4]));
            let bits = u64::from(u16::from_le_bytes([b1, b2]));
            let plain = matches!(tag, 1 | 3 | 0xFFFE)
                && (1..=2).contains(&channels)
                && (8000..=48000).contains(&rate)
                && matches!(bits, 8 | 16 | 24 | 32);
            return plain.then(|| size as f64 / (rate * channels * bits / 8) as f64);
        }
        at = at.checked_add(8 + length + (length & 1))?;
    }
}

/// One `input_audio` part: seconds from a WAV header if there is a good one, and the estimate.
/// Only the header is decoded.
pub(crate) fn audio_part(part: &Value) -> (Option<f64>, f64) {
    let Some(data) = part.get("data").and_then(Value::as_str) else { return (None, 0.0) };
    let size = chars(data.trim_end_matches('=')) * 3 / 4;
    let wav =
        part.get("format").and_then(Value::as_str).is_some_and(|f| f.eq_ignore_ascii_case("wav"));
    let seconds = if wav {
        let head = data.as_bytes();
        let head = head.get(..WAV_HEAD_B64_CHARS).unwrap_or(head);
        decode_padded(head).and_then(|head| wav_seconds(&head, size))
    } else {
        None
    };
    (seconds, seconds.unwrap_or(size as f64 / ASSUMED_AUDIO_BYTES_PER_SECOND))
}

/// Pages of a native Messages document, which is base64 without a URI around it.
pub(crate) fn claude_pdf_pages(data: Option<&str>) -> Option<u64> {
    pdf_pages(&decode_strict(data?.as_bytes())?)
}

/// What a `file` part is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FilePart {
    /// A PDF. `None` if its pages can't be counted.
    Pdf(Option<u64>),
    Other,
}

pub(crate) fn pdf_part(file: &Value) -> FilePart {
    let data = file.get("file_data").and_then(Value::as_str);
    // Look at the type first: other files need not be decoded, only checked.
    if let Some(data) = data
        && let Some((mime, _)) = split_data_uri(data)
        && let Some(inline) = inline_bytes(data, None)
    {
        return if mime.eq_ignore_ascii_case("application/pdf") {
            FilePart::Pdf(pdf_pages(&inline.data))
        } else {
            FilePart::Other
        };
    }
    // A PDF by reference: only the provider's limit per request applies.
    let named = file.get("filename").and_then(Value::as_str).is_some_and(|name| {
        let name = name.as_bytes();
        name.len() >= 4
            && name.get(name.len() - 4..).is_some_and(|end| end.eq_ignore_ascii_case(b".pdf"))
    });
    if named { FilePart::Pdf(None) } else { FilePart::Other }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models() {
        for (name, want) in [
            ("anthropic-claude-x", Limits::Claude),
            ("gemini-pro-gemini-3-flash", Limits::Gemini3),
            ("Vertex-Gemini-2.5-pro", Limits::VertexGemini),
            ("vertex-express-gemini-2.5", Limits::Gemini),
            ("gemini", Limits::Gemini),
            ("openai/gpt-4o", Limits::OpenAi),
            ("o3", Limits::OpenAi),
            ("o3x", Limits::Unknown),
            ("foo3", Limits::Unknown),
            ("gpt\n", Limits::OpenAi),
            ("gpt\nx", Limits::Unknown),
            ("", Limits::Unknown),
        ] {
            assert_eq!(limits(name), want, "{name}");
        }
    }

    #[test]
    fn sums_like_python_3_12() {
        assert_eq!(py_sum([0.1; 10].into_iter()), 1.0);
        assert_eq!(py_sum([1.0, 1e100, 1.0, -1e100].into_iter()), 2.0);
        assert_eq!(py_sum([f64::MAX, f64::MAX].into_iter()), f64::INFINITY);
    }

    #[test]
    fn the_documented_tile_example() {
        assert_eq!(gemini_tiles(Some((960, 540))), Some(6 * 258));
        assert_eq!(gemini_tiles(Some((384, 384))), Some(258));
        assert_eq!(gemini_tiles(None), None);
        assert!(gemini_tiles(Some((u32::MAX, 1))).is_some());
    }
}
