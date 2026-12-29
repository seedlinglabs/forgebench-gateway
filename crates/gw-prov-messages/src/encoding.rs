//! `json.loads(bytes)`: find the encoding from the first bytes, then decode.

use std::borrow::Cow;

/// UTF-8, where an unpaired surrogate takes three bytes. The error is `str()` of Python's.
pub(crate) fn decode(body: &[u8]) -> Result<Cow<'_, [u8]>, String> {
    let zero = |i: usize| body.get(i) == Some(&0);
    let (wide, big, skip) = match body {
        [0xff, 0xfe, 0, 0, ..] => (4, false, 4),
        [0, 0, 0xfe, 0xff, ..] => (4, true, 4),
        [0xff, 0xfe, ..] => (2, false, 2),
        [0xfe, 0xff, ..] => (2, true, 2),
        [0xef, 0xbb, 0xbf, rest @ ..] => return utf8(rest).map(|()| Cow::Borrowed(rest)),
        [_, _, _, _, ..] if zero(0) => (if zero(1) { 4 } else { 2 }, true, 0),
        [_, _, _, _, ..] if zero(1) => (if zero(2) && zero(3) { 4 } else { 2 }, false, 0),
        [0, _] => (2, true, 0),
        [_, 0] => (2, false, 0),
        _ => return utf8(body).map(|()| Cow::Borrowed(body)),
    };
    let body = body.get(skip..).unwrap_or_default();
    unicode(body, wide, big).map(Cow::Owned).map_err(|(at, len, what)| {
        let order = if big { "be" } else { "le" };
        let codec = format!("utf-{}-{order}", wide * 8);
        let byte = body.get(at).copied().unwrap_or_default();
        // Python counts the mark at the start.
        wrong(&codec, byte, at + skip, len, what)
    })
}

/// `str(UnicodeDecodeError)`
fn wrong(codec: &str, byte: u8, at: usize, len: usize, what: &str) -> String {
    if len == 1 {
        format!("'{codec}' codec can't decode byte 0x{byte:02x} in position {at}: {what}")
    } else {
        format!("'{codec}' codec can't decode bytes in position {at}-{}: {what}", at + len - 1)
    }
}

fn utf8(text: &[u8]) -> Result<(), String> {
    let mut from = 0;
    while let Err(error) = std::str::from_utf8(text.get(from..).unwrap_or_default()) {
        let at = from + error.valid_up_to();
        if let Some([0xed, 0xa0..=0xbf, 0x80..=0xbf]) = text.get(at..at + 3) {
            // Python lets surrogates pass here and stops at them later.
            from = at + 3;
            continue;
        }
        let byte = text.get(at).copied().unwrap_or_default();
        let (len, what) = match error.error_len() {
            None => (text.len() - at, "unexpected end of data"),
            Some(_) if !matches!(byte, 0xc2..=0xf4) => (1, "invalid start byte"),
            Some(len) => (len, "invalid continuation byte"),
        };
        return Err(wrong("utf-8", byte, at, len, what));
    }
    Ok(())
}

fn unicode(body: &[u8], wide: usize, big: bool) -> Result<Vec<u8>, (usize, usize, &'static str)> {
    let whole = body.len() / wide * wide;
    let mut units = body[..whole].chunks_exact(wide).enumerate().map(|(i, bytes)| {
        let fold = |n: u32, b: &u8| n << 8 | u32::from(*b);
        let unit = if big { bytes.iter().fold(0, fold) } else { bytes.iter().rev().fold(0, fold) };
        (i * wide, unit)
    });
    let mut out = Vec::with_capacity(body.len());
    let mut next = units.next();
    while let Some((at, unit)) = next {
        next = units.next();
        let mut code = unit;
        if wide == 2
            && (0xd800..0xdc00).contains(&unit)
            && let Some((_, low @ 0xdc00..0xe000)) = next
        {
            code = 0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
            next = units.next();
        }
        match char::from_u32(code) {
            Some(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            None if code < 0x10000 => out.extend([
                0xe0 | (code >> 12) as u8,
                0x80 | (code >> 6 & 0x3f) as u8,
                0x80 | (code & 0x3f) as u8,
            ]),
            None => return Err((at, 4, "code point not in range(0x110000)")),
        }
    }
    if whole < body.len() { Err((whole, body.len() - whole, "truncated data")) } else { Ok(out) }
}
