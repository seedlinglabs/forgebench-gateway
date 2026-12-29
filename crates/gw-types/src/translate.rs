//! Section 6: bytes in, bytes out. Nothing here does I/O.

use crate::{Body, Call, Family, GatewayError, JsonText, Operation, Outcome, Secret, Target};
use bytes::Bytes;
use std::collections::HashMap;
use std::fmt;

/// Where the credential goes. The client fills it in.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum AuthStyle {
    /// `authorization: Bearer KEY`
    Bearer,
    /// `x-api-key: KEY`
    XApiKey,
    /// `api-key: KEY`
    ApiKey,
    /// `x-goog-api-key: KEY`
    GoogApiKey,
    /// `xi-api-key: KEY`
    XiApiKey,
    /// `authorization: Token KEY`
    DeepgramToken,
}

/// A request to a provider, without its credential.
#[derive(Clone)]
pub struct Outbound {
    /// Absolute URL.
    pub url: String,
    /// Lowercase names. Never host, content-length, authorization or any key header.
    pub headers: Vec<(&'static str, String)>,
    /// Where the client puts the key.
    pub auth: AuthStyle,
    /// The body.
    pub body: Body,
}

impl fmt::Debug for Outbound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Outbound")
            .field("url", &self.url)
            .field("headers", &self.headers)
            .field("auth", &self.auth)
            .field("body", &self.body)
            .finish()
    }
}

/// Validated input.
#[derive(Clone, Debug)]
pub struct ApiRequest {
    /// What the client asked for.
    pub op: Operation,
    /// Public alias.
    pub alias: std::sync::Arc<str>,
    /// Whether the client asked for a stream.
    pub stream: bool,
    /// The client's body, parsed. For an upload, an empty object.
    pub text: JsonText,
    /// Set only for multipart uploads.
    pub upload: Option<Upload>,
    /// Only headers a translator may read: `anthropic-version`, `anthropic-beta`.
    pub headers: Vec<(String, String)>,
}

/// A parsed multipart body.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Upload {
    /// Text fields in order.
    pub fields: Vec<(String, String)>,
    /// Files in order.
    pub files: Vec<UploadFile>,
}

impl fmt::Debug for Upload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Field values can hold a prompt.
        let names: Vec<_> = self.fields.iter().map(|(name, _)| name).collect();
        f.debug_struct("Upload").field("fields", &names).field("files", &self.files).finish()
    }
}

/// One uploaded file.
#[derive(Clone, PartialEq, Eq)]
pub struct UploadFile {
    /// Form field.
    pub name: String,
    /// Name given by the client.
    pub filename: Option<String>,
    /// Type given by the client.
    pub mime: Option<String>,
    /// Content.
    pub data: Bytes,
}

impl fmt::Debug for UploadFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadFile")
            .field("name", &self.name)
            .field("mime", &self.mime)
            .field("len", &self.data.len())
            .finish_non_exhaustive()
    }
}

/// A translated request with the reader for its reply.
pub struct Prepared {
    /// What to send.
    pub out: Outbound,
    /// Sized from the body the provider gets, not from the client's.
    pub call: Call,
    /// Turns the reply back.
    pub reply: Box<dyn ReplyReader>,
}

impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prepared")
            .field("out", &self.out)
            .field("call", &self.call)
            .finish_non_exhaustive()
    }
}

/// One wire format and operation.
pub trait Translator: Send + Sync {
    /// Checked at startup by `check` and again per request.
    fn supports(&self, model: &str) -> bool;
    /// Pure. Every error here is a 400 with [`Sent::No`](crate::Sent::No). Build it with
    /// [`GatewayError::unsupported`].
    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError>;
    /// A second body after one specific provider refusal. Only Anthropic uses it, to
    /// retry without old thinking blocks. `sent` is what the provider refused.
    fn recover(&self, _error: &GatewayError, _sent: &[u8]) -> Option<Bytes> {
        None
    }
    /// Everything that [`mask`](crate::mask) must hide in errors about this target. The pipeline
    /// puts it into [`AttemptCx::secrets`](crate::AttemptCx::secrets) before the send.
    ///
    /// By default the keys of the target and its replicas. Adapters add private names, such as a
    /// customer's host, where Python hides them. Short names damage unrelated words, so no other
    /// adapter does.
    fn secrets(&self, target: &Target) -> Vec<Secret> {
        std::iter::once(target).chain(&target.replicas).map(|t| t.key.clone()).collect()
    }
    /// Clean an error that was made outside the translator. The pipeline calls this for every
    /// error of the provider client, before it is logged, stored, shown or given to
    /// [`recover`](Self::recover). `sent` is the body the provider got.
    ///
    /// OpenAI Responses uses it: a provider can quote encrypted reasoning that it can't decrypt.
    fn withhold(&self, error: GatewayError, _sent: &[u8]) -> GatewayError {
        error
    }
    /// Chat options shown by discovery.
    fn chat_options(&self, _model: &str) -> &'static [&'static str] {
        &[]
    }
}

/// Status and headers of a provider reply.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ReplyHead {
    /// Status.
    pub status: u16,
    /// Lowercase names, in order.
    pub headers: Vec<(String, String)>,
}

impl ReplyHead {
    /// The first header with this name, whatever its case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| &**v)
    }
}

/// A complete reply for the client.
#[derive(Clone)]
pub struct BufferedReply {
    /// Status.
    pub status: u16,
    /// Content type.
    pub mime: &'static str,
    /// Client dialect, alias already restored.
    pub body: Bytes,
    /// For settlement.
    pub outcome: Outcome,
}

impl fmt::Debug for BufferedReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferedReply")
            .field("status", &self.status)
            .field("mime", &self.mime)
            .field("body_len", &self.body.len())
            .field("outcome", &self.outcome)
            .finish()
    }
}

/// Reads one provider reply, whole or as a stream.
pub trait ReplyReader: Send {
    /// A complete 2xx reply.
    fn buffered(
        self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError>;
    /// A 2xx event stream.
    fn stream(self: Box<Self>, head: &ReplyHead) -> Box<dyn StreamStage>;
}

/// One step of a stream. Python's `feed` and `finish`.
pub trait StreamStage: Send {
    /// Append what may go on now. Appending nothing is normal. After an error, `out` still holds
    /// the good events before the bad one, and the client gets them.
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError>;
    /// The body ended by itself. The proof is valid only after this returns `Ok`.
    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError>;
    /// The bytes that end a broken stream in this dialect. Never `[DONE]` or `message_stop`.
    /// If it appends something, the response then ends properly. If not, the connection is cut.
    /// A lost provider connection arrives as [`ErrorKind::Transport`](crate::ErrorKind::Transport),
    /// a refusal by this or another stage as the error that `feed` or `finish` returned.
    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>);
}

/// (family, operation) to translator. Built once at startup.
#[derive(Default)]
pub struct Registry {
    map: HashMap<(Family, Operation), Box<dyn Translator>>,
}

impl Registry {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a translator. False if the pair was already taken; the first one stays.
    #[must_use]
    pub fn insert(
        &mut self,
        family: Family,
        op: Operation,
        translator: Box<dyn Translator>,
    ) -> bool {
        match self.map.entry((family, op)) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(translator);
                true
            }
        }
    }

    /// The translator for this pair.
    pub fn get(&self, family: Family, op: Operation) -> Option<&dyn Translator> {
        self.map.get(&(family, op)).map(|t| &**t)
    }

    /// Every pair, sorted.
    pub fn pairs(&self) -> Vec<(Family, Operation)> {
        let mut pairs: Vec<_> = self.map.keys().copied().collect();
        pairs.sort_unstable();
        pairs
    }
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Registry").field(&self.pairs()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(&'static str);
    impl Translator for Fake {
        fn supports(&self, model: &str) -> bool {
            model == self.0
        }
        fn prepare(&self, _: &ApiRequest, _: &Target) -> Result<Prepared, GatewayError> {
            Err(GatewayError::unsupported("no"))
        }
    }

    #[test]
    fn registry_keeps_the_first_entry() {
        let mut table = Registry::new();
        let chat = Operation::Chat;
        assert!(table.insert(Family("openai"), chat, Box::new(Fake("a"))));
        assert!(!table.insert(Family("openai"), chat, Box::new(Fake("b"))));
        // Families compare by text, wherever it is stored.
        let family = Family(String::from("openai").leak());
        assert!(table.get(family, chat).is_some_and(|t| t.supports("a")));
        assert!(table.get(family, Operation::Ocr).is_none());
        assert_eq!(table.pairs(), [(Family("openai"), chat)]);
    }

    #[test]
    fn debug_output_hides_content() {
        let upload = Upload {
            fields: vec![("prompt".into(), "private".into())],
            files: vec![UploadFile {
                name: "file".into(),
                filename: Some("private.wav".into()),
                mime: None,
                data: Bytes::from_static(b"private"),
            }],
        };
        assert!(!format!("{upload:?}").contains("private"));
        let reply = ReplyHead { status: 200, headers: vec![("content-type".into(), "a".into())] };
        assert_eq!(reply.header("Content-Type"), Some("a"));
    }
}
