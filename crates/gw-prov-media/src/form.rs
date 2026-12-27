//! `multipart/form-data` bodies for providers, laid out as httpx writes them.

use bytes::Bytes;
use gw_types::{Body, Splice, UploadFile};
use std::hash::{BuildHasher, RandomState};

pub(crate) struct Form {
    boundary: String,
    /// Everything before the largest file, that file, and everything after it.
    before: Vec<u8>,
    file: Bytes,
    after: Vec<u8>,
}

impl Form {
    pub(crate) fn new() -> Self {
        Self::with_boundary(boundary())
    }

    fn with_boundary(boundary: String) -> Self {
        Self { boundary, before: Vec::new(), file: Bytes::new(), after: Vec::new() }
    }

    fn head(&mut self, name: &str, rest: &str) {
        let head = format!(
            "--{}\r\nContent-Disposition: form-data; name=\"{name}\"{rest}\r\n\r\n",
            self.boundary
        );
        self.tail().extend_from_slice(head.as_bytes());
    }

    fn tail(&mut self) -> &mut Vec<u8> {
        if self.file.is_empty() { &mut self.before } else { &mut self.after }
    }

    /// `name` comes from a fixed list, so it needs no escapes.
    pub(crate) fn field(&mut self, name: &str, value: &str) {
        self.head(name, "");
        self.tail().extend_from_slice(value.as_bytes());
        self.tail().extend_from_slice(b"\r\n");
    }

    /// The file name and the type passed a check that leaves nothing to escape. `whole` sends
    /// the content as it lies in the upload. Only one file of a form can have that.
    pub(crate) fn file(&mut self, name: &str, file: &UploadFile, mime: &str, whole: bool) {
        let filename = file.filename.as_deref().unwrap_or_default();
        self.head(name, &format!("; filename=\"{filename}\"\r\nContent-Type: {mime}"));
        if whole && self.file.is_empty() {
            self.file = file.data.clone();
        } else {
            self.tail().extend_from_slice(&file.data);
        }
        self.tail().extend_from_slice(b"\r\n");
    }

    /// The value of the content type, and the body.
    pub(crate) fn finish(mut self) -> (String, Body) {
        let end = format!("--{}--\r\n", self.boundary);
        self.tail().extend_from_slice(end.as_bytes());
        let len = self.file.len();
        let mut body = Splice::new(self.file);
        body.replace(0..0, self.before.into());
        body.replace(len..len, self.after.into());
        (format!("multipart/form-data; boundary={}", self.boundary), Body::Spliced(body))
    }
}

/// 128 bits that a client can't predict, so no upload can contain them: SipHash with keys from
/// the operating system.
fn boundary() -> String {
    let random = RandomState::new();
    format!("{:016x}{:016x}", random.hash_one(0), random.hash_one(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_not_copied() {
        let data = Bytes::from_static(b"\x00\x01");
        let file = UploadFile {
            name: "file".into(),
            filename: Some("a.wav".into()),
            mime: None,
            data: data.clone(),
        };
        let mut form = Form::with_boundary("B".into());
        form.field("model", "m");
        form.file("file", &file, "audio/wav", true);
        form.file("mask", &file, "image/png", true);
        let (mime, body) = form.finish();
        assert_eq!(mime, "multipart/form-data; boundary=B");
        assert!(body.parts().iter().any(|part| part.as_ptr() == data.as_ptr()));
        assert_eq!(
            &body.to_bytes()[..],
            b"--B\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm\r\n\
            --B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
            Content-Type: audio/wav\r\n\r\n\x00\x01\r\n\
            --B\r\nContent-Disposition: form-data; name=\"mask\"; filename=\"a.wav\"\r\n\
            Content-Type: image/png\r\n\r\n\x00\x01\r\n--B--\r\n"
        );
        assert_ne!(boundary(), boundary());
    }
}
