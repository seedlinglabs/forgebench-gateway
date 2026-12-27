//! Multipart uploads: which parts a route takes, and how large they may be.
//!
//! `gw-wire` splits the body. Files are slices of it, so an upload never costs more memory than
//! its own size plus the text fields, and those are at most 16 of 1 MiB.

use bytes::Bytes;
use gw_types::{ErrorKind, GatewayError, Upload};
use gw_wire::multipart::{self, Limits};
use memchr::memmem;

/// Default of `VOICE_MAX_UPLOAD_BYTES`, for the whole body of an audio upload.
pub const MAX_AUDIO_BYTES: usize = 26_214_400;
/// For the whole body of an image edit.
pub const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

const AUDIO_FIELDS: [&str; 7] = [
    "model",
    "file",
    "language",
    "prompt",
    "response_format",
    "diarize",
    "timestamp_granularities",
];

fn refuse<T>(message: &'static str) -> Result<T, GatewayError> {
    Err(GatewayError::request(message))
}

/// The alias a form names. The first field counts, and a valid upload has only one.
pub fn alias(upload: &Upload) -> Option<&str> {
    field(upload, "model")
}

pub(crate) fn field<'a>(upload: &'a Upload, name: &str) -> Option<&'a str> {
    upload.fields.iter().find(|(key, _)| key == name).map(|(_, value)| &**value)
}

/// Refuse in Python's order: type of the body, its boundary, its size, its content.
fn parse(
    content_type: &[u8],
    body: &Bytes,
    limit: usize,
    parts: Limits,
) -> Result<Upload, GatewayError> {
    if body.len() > limit {
        // An empty body is valid, so this checks only the header.
        multipart::parse(content_type, &Bytes::new(), parts)?;
        return Err(GatewayError::local(ErrorKind::Request, 413, "Upload too large"));
    }
    multipart::parse(content_type, body, parts)
}

/// The upload of a transcription or translation. `limit` is `VOICE_MAX_UPLOAD_BYTES`.
///
/// # Errors
/// 400 for a malformed or unsuitable form, 413 for a body over the limit.
pub fn audio(content_type: &[u8], body: &Bytes, limit: usize) -> Result<Upload, GatewayError> {
    let upload = parse(content_type, body, limit, Limits { files: 1, fields: 6 })?;
    let mut names: Vec<&str> = upload.fields.iter().map(|(name, _)| &**name).collect();
    names.extend(upload.files.iter().map(|file| &*file.name));
    names.sort_unstable();
    if names.windows(2).any(|pair| matches!(pair, [a, b] if a == b))
        || names.iter().any(|name| !AUDIO_FIELDS.contains(name))
    {
        return refuse("Duplicate or unsupported fields");
    }
    match upload.files.first() {
        Some(file)
            if file.name == "file"
                && file.filename.as_ref().is_some_and(|name| !name.is_empty())
                && !file.data.is_empty() =>
        {
            Ok(upload)
        }
        _ => refuse("Expected a nonempty audio file"),
    }
}

/// The upload of an image edit: 1 to 16 images, a mask and up to 16 text fields.
///
/// # Errors
/// 400 for a malformed or unsuitable form, 413 for a body over the limit.
pub fn images(content_type: &[u8], body: &Bytes) -> Result<Upload, GatewayError> {
    let upload = parse(content_type, body, MAX_IMAGE_BYTES, Limits { files: 17, fields: 16 })?;
    let has = |name: &str| {
        upload.fields.iter().any(|(key, _)| key == name)
            || upload.files.iter().any(|file| file.name == name)
    };
    if has("image") && has("image[]") {
        return refuse("Use only one image field spelling");
    }
    let (fields, files) = (upload.fields.len(), upload.files.len());
    let grouped = std::iter::repeat_n(false, fields).chain(std::iter::repeat_n(true, files));
    if check_parts(&upload, grouped).is_err() {
        // The first bad part decides the message, and `Upload` doesn't keep the order.
        check_parts(&upload, order(content_type, body, fields + files).into_iter())?;
        return refuse("Invalid multipart request");
    }
    let images = upload.files.iter().filter(|file| file.name != "mask").count();
    if !(1..=16).contains(&images) {
        return refuse("Expected 1 to 16 images");
    }
    Ok(upload)
}

/// Check the parts in the given order, where true stands for the next file.
fn check_parts(upload: &Upload, order: impl Iterator<Item = bool>) -> Result<(), GatewayError> {
    let mut seen: Vec<&str> = Vec::with_capacity(17);
    let (mut fields, mut files) = (upload.fields.iter(), upload.files.iter());
    for is_file in order {
        let (name, file, value) = if is_file {
            let Some(file) = files.next() else { continue };
            (&*file.name, Some(file), "")
        } else {
            let Some((name, value)) = fields.next() else { continue };
            (&**name, None, &**value)
        };
        if seen.contains(&name) {
            return refuse("Duplicate edit parameter");
        }
        match (name, file) {
            ("image" | "image[]" | "mask", file) => {
                let named = |name: &String| !name.is_empty();
                if file.is_none_or(|f| f.data.is_empty() || !f.filename.as_ref().is_some_and(named))
                {
                    return refuse("Expected an uploaded image");
                }
                if name != "mask" {
                    // Several images share one name.
                    continue;
                }
            }
            (_, Some(_)) => return refuse("Unexpected file field"),
            ("n" | "output_compression", None) => {
                if !(1..=3).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return refuse("Invalid numeric edit parameter");
                }
            }
            _ => {}
        }
        seen.push(name);
    }
    Ok(())
}

/// Which parts are files, in the order of a body that `multipart::parse` accepted.
fn order(content_type: &[u8], body: &[u8], count: usize) -> Vec<bool> {
    let mut out = Vec::with_capacity(count);
    let mut walk = || -> Option<()> {
        let start = match body.first()? {
            b'\r' | b'\n' => memchr::memchr(b'-', body)?,
            _ => 0,
        };
        let opening = body.get(start..start + memmem::find(body.get(start..)?, b"\r\n")?)?;
        let delimiter = [b"\r\n", opening].concat();
        let finder = memmem::Finder::new(&delimiter);
        let mut at = start + delimiter.len();
        while out.len() < count {
            let head = memmem::find(body.get(at..)?, b"\r\n\r\n")? + 4;
            // Let the parser read these headers in a form of their own.
            let one = [opening, b"\r\n", body.get(at..at + head)?, &delimiter, b"--"].concat();
            let one = multipart::parse(content_type, &one.into(), Limits { files: 1, fields: 1 });
            at += head;
            loop {
                at += finder.find(body.get(at..)?)? + delimiter.len();
                match body.get(at..at + 2)? {
                    b"\r\n" | b"--" => break,
                    _ => {}
                }
            }
            at += 2;
            out.push(!one.ok()?.files.is_empty());
        }
        Some(())
    };
    // It stops early only for a body that was never parsed.
    let _ = walk();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TYPE: &[u8] = b"multipart/form-data; boundary=B";

    fn body(parts: &[(&str, &str)]) -> Bytes {
        let mut out = String::new();
        for (head, data) in parts {
            out += &format!("--B\r\nContent-Disposition: form-data; {head}\r\n\r\n{data}\r\n");
        }
        (out + "--B--\r\n").into()
    }

    fn message<T: std::fmt::Debug>(result: Result<T, GatewayError>) -> (Option<u16>, String) {
        let error = result.unwrap_err();
        (error.status, error.message)
    }

    #[test]
    fn the_first_bad_part_decides() {
        let file = ("name=prompt; filename=a", "x");
        let text = ("name=prompt", "x");
        let bad = ("name=n", "1234");
        for (parts, want) in [
            ([file, text], "Unexpected file field"),
            ([text, file], "Duplicate edit parameter"),
            ([bad, file], "Invalid numeric edit parameter"),
            ([file, bad], "Unexpected file field"),
        ] {
            assert_eq!(message(images(TYPE, &body(&parts))), (Some(400), want.to_owned()));
        }
    }

    #[test]
    fn size_comes_after_the_header() {
        let large = Bytes::from(vec![b'-'; 11]);
        assert_eq!(message(audio(TYPE, &large, 10)), (Some(413), "Upload too large".to_owned()));
        assert_eq!(message(audio(b"multipart/form-data", &large, 10)).0, Some(400));
        assert_eq!(message(audio(TYPE, &large, 11)).0, Some(400));
    }
}
