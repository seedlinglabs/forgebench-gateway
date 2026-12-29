//! `multipart/form-data` bodies.
//!
//! The server has the whole body in memory, so files are slices of it, not copies. The rules
//! are those of Starlette and python-multipart: at most 8 headers of 4,224 bytes per part, and
//! 1 MiB per text field. A part without its closing boundary is left out, so the caller's
//! check for required fields refuses a cut body.

use bytes::Bytes;
use gw_types::{GatewayError, Upload, UploadFile};
use memchr::{memchr, memmem};

const MAX_HEADER_COUNT: usize = 8;
const MAX_HEADER_SIZE: usize = 4096 + 128;
const MAX_BOUNDARY: usize = 256;
const MAX_FIELD_SIZE: usize = 1024 * 1024;

/// How many parts of each kind a route accepts.
#[derive(Clone, Copy, Debug)]
#[allow(missing_docs)]
pub struct Limits {
    pub files: usize,
    pub fields: usize,
}

/// Parse a complete body. `content_type` is the request header as sent. Limit the size of the
/// body before this. Every error is a local 400.
pub fn parse(content_type: &[u8], body: &Bytes, limits: Limits) -> Result<Upload, GatewayError> {
    let mime = content_type.split(|&c| c == b';').next().unwrap_or_default();
    if !trim(mime).eq_ignore_ascii_case(b"multipart/form-data") {
        return Err(GatewayError::request("Expected multipart/form-data"));
    }
    read(content_type, body, limits)
        .ok_or_else(|| GatewayError::request("Invalid multipart request"))
}

#[derive(Clone, Copy)]
enum Charset {
    Utf8,
    Ascii,
    Latin1,
}

impl Charset {
    /// Python decodes with any codec it knows. Refuse the rare ones instead of guessing.
    fn new(name: &[u8]) -> Option<Self> {
        let name = String::from_utf8_lossy(name).to_ascii_lowercase().replace('_', "-");
        match &*name {
            "utf-8" | "utf8" => Some(Self::Utf8),
            "us-ascii" | "ascii" => Some(Self::Ascii),
            "iso-8859-1" | "latin-1" | "latin1" => Some(Self::Latin1),
            _ => None,
        }
    }

    /// Text that isn't valid in the charset is read as Latin-1.
    fn decode(self, text: &[u8]) -> String {
        let valid = match self {
            Self::Utf8 => true,
            Self::Ascii => text.is_ascii(),
            Self::Latin1 => false,
        };
        std::str::from_utf8(text).ok().filter(|_| valid).map_or_else(|| latin1(text), str::to_owned)
    }
}

fn latin1(text: &[u8]) -> String {
    text.iter().map(|&c| char::from(c)).collect()
}

/// Whitespace as Python's `str.strip()` sees it in Latin-1 text.
fn trim(mut b: &[u8]) -> &[u8] {
    let space = |c: &u8| matches!(c, 9..=13 | 28..=32 | 0x85 | 0xa0);
    while let Some((_, rest)) = b.split_first().filter(|(c, _)| space(c)) {
        b = rest;
    }
    while let Some((_, rest)) = b.split_last().filter(|(c, _)| space(c)) {
        b = rest;
    }
    b
}

/// The parameters of a header value: lowercase names and unquoted values, in order.
fn options(value: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    for segment in segments(value).into_iter().skip(1) {
        let at = memchr(b'=', &segment);
        let (key, value) = segment.split_at(at.unwrap_or(segment.len()));
        let mut value = value.get(1..).unwrap_or_default().to_vec();
        // RFC 7578 forbids the extended `name*=` syntax. The plain name counts.
        if key.contains(&b'*') {
            continue;
        }
        if let [b'"', inside @ .., b'"'] = &*value {
            value = replace(&replace(inside, b"\\\\", b"\\"), b"\\\"", b"\"");
        }
        // Internet Explorer sent the full path of the file.
        if key == b"filename"
            && (value.get(1..3) == Some(b":\\") || value.starts_with(b"\\\\"))
            && let Some(name) = value.rsplit(|&c| c == b'\\').next()
        {
            value = name.to_vec();
        }
        out.push((key.to_vec(), value));
    }
    out
}

fn option<'a>(options: &'a [(Vec<u8>, Vec<u8>)], name: &[u8]) -> Option<&'a [u8]> {
    options.iter().rev().find(|(key, _)| key == name).map(|(_, value)| &**value)
}

fn replace(text: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let (mut out, mut at) = (Vec::with_capacity(text.len()), 0);
    while let Some(hit) = memmem::find(&text[at..], from) {
        out.extend_from_slice(&text[at..at + hit]);
        out.extend_from_slice(to);
        at += hit + from.len();
    }
    out.extend_from_slice(&text[at..]);
    out
}

/// Split at the semicolons outside quotes, exactly like CPython's `_parseparam`.
fn segments(value: &[u8]) -> Vec<Vec<u8>> {
    let len = value.len() as isize;
    let find = |from: isize| -> isize {
        let from = usize::try_from(from).unwrap_or(0);
        value.get(from..).and_then(|rest| memchr(b';', rest)).map_or(-1, |at| (from + at) as isize)
    };
    // A Python slice: negative positions count from the end.
    let slice = |from: isize, to: isize| -> &[u8] {
        let at = |i: isize| (if i < 0 { i + len } else { i }).clamp(0, len) as usize;
        value.get(at(from)..at(to)).unwrap_or_default()
    };
    let mut out = Vec::new();
    let mut start = 0isize;
    loop {
        let mut end = find(start);
        let (mut index, mut quotes) = (start, 0isize);
        while end >= 0 {
            let part = slice(index, end);
            let escaped = memmem::find_iter(part, b"\\\"").count();
            quotes += part.iter().filter(|&&c| c == b'"').count() as isize - escaped as isize;
            if quotes % 2 == 0 {
                break;
            }
            (end, index) = (index, find(end + 1));
        }
        let end = if end < 0 { len } else { end };
        let part = slice(start, end);
        out.push(match memchr(b'=', part) {
            None => trim(part).to_vec(),
            Some(at) => {
                let name = trim_end(&part[..at]).to_ascii_lowercase();
                let segment = [&*name, b"=", trim_start(&part[at + 1..])].concat();
                trim(&segment).to_vec()
            }
        });
        if value.get(end as usize) != Some(&b';') {
            return out;
        }
        start = end + 1;
    }
}

fn trim_start(b: &[u8]) -> &[u8] {
    let kept = trim(b);
    // `kept` starts where the leading space ends.
    b.iter().position(|c| Some(c) == kept.first()).and_then(|at| b.get(at..)).unwrap_or(kept)
}

fn trim_end(b: &[u8]) -> &[u8] {
    let kept = trim(b);
    b.iter().rposition(|c| Some(c) == kept.last()).and_then(|at| b.get(..=at)).unwrap_or(kept)
}

fn token(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)
}

/// `None` if the body is invalid.
fn read(content_type: &[u8], body: &Bytes, limits: Limits) -> Option<Upload> {
    let parameters = options(content_type);
    let charset = option(&parameters, b"charset").map_or(Some(Charset::Utf8), Charset::new)?;
    let boundary = option(&parameters, b"boundary").filter(|b| b.len() <= MAX_BOUNDARY)?;
    let delimiter = [b"\r\n--", boundary].concat();
    let mut upload = Upload::default();
    let mut at = 0;
    // Line ends may come first, and with them anything up to a hyphen.
    if matches!(body.first(), Some(b'\r' | b'\n')) {
        let Some(hyphen) = memchr(b'-', body) else { return Some(upload) };
        at = hyphen;
    }
    // A body that ends early, here and below, only loses what isn't complete.
    let opening = delimiter.get(2..)?;
    let rest = body.get(at..)?;
    if rest.len() < opening.len() {
        return opening.starts_with(rest).then_some(upload);
    }
    if !rest.starts_with(opening) {
        return None;
    }
    at += opening.len();
    match (body.get(at), body.get(at + 1)) {
        (None, _) | (Some(b'-'), None | Some(b'-')) | (Some(b'\r'), None) => return Some(upload),
        (Some(b'\r'), Some(b'\n')) => at += 2,
        _ => return None,
    }
    let finder = memmem::Finder::new(&delimiter);
    loop {
        let Some(part) = headers(body, &mut at)? else { return Some(upload) };
        let disposition = options(part.disposition.unwrap_or_default());
        let name = charset.decode(option(&disposition, b"name")?);
        let filename = option(&disposition, b"filename").map(|f| charset.decode(f));
        if filename.is_some() && upload.files.len() >= limits.files
            || filename.is_none() && upload.fields.len() >= limits.fields
        {
            return None;
        }
        let start = at;
        let (data, last) = loop {
            let Some(hit) = finder.find(body.get(at..)?) else {
                // Unfinished. Python would still have refused a field that is too long.
                let long = filename.is_none()
                    && body.len() - start - partial(&body[start..], &delimiter) > MAX_FIELD_SIZE;
                return (!long).then_some(upload);
            };
            let after = at + hit + delimiter.len();
            let end = at + hit;
            at = after;
            match body.get(after..after + 2) {
                Some(b"\r\n") => break (start..end, false),
                Some(b"--") => break (start..end, true),
                _ => {}
            }
        };
        at += 2;
        if filename.is_some() {
            let mime = part.mime.map(latin1);
            upload.files.push(UploadFile { name, filename, mime, data: body.slice(data) });
        } else if data.len() > MAX_FIELD_SIZE {
            return None;
        } else {
            upload.fields.push((name, charset.decode(&body[data])));
        }
        if last {
            return Some(upload);
        }
    }
}

/// Length of the longest end of `data` that could be the start of a boundary line.
fn partial(data: &[u8], delimiter: &[u8]) -> usize {
    let could = |tail: &[u8]| match tail.strip_prefix(delimiter) {
        Some(after) => matches!(after, b"" | b"\r" | b"-"),
        None => delimiter.starts_with(tail),
    };
    let most = data.len().min(delimiter.len() + 1);
    (1..=most).rev().find(|n| could(&data[data.len() - n..])).unwrap_or(0)
}

#[derive(Default)]
struct Part<'a> {
    disposition: Option<&'a [u8]>,
    mime: Option<&'a [u8]>,
}

/// Read the headers of one part and move `at` to its data. `Some(None)` if the body ends first.
fn headers<'a>(body: &'a [u8], at: &mut usize) -> Option<Option<Part<'a>>> {
    let mut part = Part::default();
    let mut count = 0;
    loop {
        let rest = body.get(*at..)?;
        match rest {
            [] | [b'\r'] => return Some(None),
            [b'\r', b'\n', ..] => {
                *at += 2;
                return Some(Some(part));
            }
            [b'\r', ..] => return None,
            _ => {}
        }
        count += 1;
        let colon = memchr(b':', rest);
        let name = &rest[..colon.unwrap_or(rest.len())];
        if count > MAX_HEADER_COUNT || !name.iter().copied().all(token) || colon == Some(0) {
            return None;
        }
        if name.len() + usize::from(colon.is_some()) > MAX_HEADER_SIZE {
            return None;
        }
        let Some(colon) = colon else { return Some(None) };
        let line = &rest[colon + 1..];
        let end = memchr(b'\r', line);
        let raw = &line[..end.unwrap_or(line.len())];
        if colon + 1 + raw.len() > MAX_HEADER_SIZE {
            return None;
        }
        let Some(end) = end else { return Some(None) };
        let value = &raw[raw.iter().position(|&c| c != b' ').unwrap_or(raw.len())..];
        match line.get(end + 1) {
            None => return Some(None),
            Some(b'\n') => *at += colon + 1 + end + 2,
            Some(_) => return None,
        }
        if name.eq_ignore_ascii_case(b"content-disposition") {
            part.disposition = Some(value);
        } else if name.eq_ignore_ascii_case(b"content-type") && part.mime.is_none() {
            part.mime = Some(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TYPE: &[u8] = b"multipart/form-data; boundary=B";
    const LIMITS: Limits = Limits { files: 1, fields: 2 };

    fn get(body: &'static [u8]) -> Result<Upload, GatewayError> {
        parse(TYPE, &Bytes::from_static(body), LIMITS)
    }

    #[test]
    fn files_are_slices_and_every_cut_loses_only_whole_parts() {
        let body: &'static [u8] =
            b"--B\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\na\r\n\
            --B\r\ncontent-disposition: form-data; name=file; filename=\"a;b.wav\"\r\n\
            Content-Type: audio/wav\r\n\r\nxx\r\n--B\ryy\r\n--B--\r\nepilogue";
        let upload = get(body).unwrap();
        assert_eq!(upload.fields, [("model".to_owned(), "a".to_owned())]);
        let file = &upload.files[0];
        assert_eq!(
            (file.filename.as_deref(), file.mime.as_deref()),
            (Some("a;b.wav"), Some("audio/wav"))
        );
        assert_eq!(&file.data[..], b"xx\r\n--B\ryy");
        assert!(body.as_ptr_range().contains(&file.data.as_ptr()));
        for cut in 0..body.len() {
            let part = get(&body[..cut]).unwrap();
            assert!(part.fields.len() <= 1 && part.files.len() <= 1);
        }
    }

    #[test]
    fn refusals() {
        let field = "--B\r\nContent-Disposition: form-data; name=a\r\n\r\n\r\n".repeat(3) + "--B--";
        for body in ["x", "--C\r\n", "--B\r\n\r\n", "--B\r\n:a\r\n", "--B\r\nA B:\r\n", &field] {
            let body = Bytes::copy_from_slice(body.as_bytes());
            assert_eq!(parse(TYPE, &body, LIMITS).unwrap_err().status, Some(400), "{body:?}");
        }
        for header in [
            &b"multipart/form-data"[..],
            b"text/plain; boundary=B",
            b"multipart/form-data; boundary=B; charset=utf-16",
        ] {
            assert!(parse(header, &Bytes::new(), LIMITS).is_err());
        }
    }
}
