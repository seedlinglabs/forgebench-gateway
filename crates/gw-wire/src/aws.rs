//! AWS binary event streams, as Bedrock sends them.

use crc32fast::hash as crc32;
use gw_types::Secret;

const PRELUDE: usize = 12;
/// Prelude and message checksum.
const OVERHEAD: usize = PRELUDE + 4;
const MAX_HEADERS: usize = 128 * 1024;
const MAX_PAYLOAD: usize = 24 * 1024 * 1024;

/// A header that is there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Header<'a> {
    /// UTF-8 text.
    Text(&'a str),
    /// Any other type.
    Other,
}

/// One whole message whose checksums were right, of any kind.
#[derive(Debug)]
pub struct Message<'a> {
    headers: Vec<(&'a str, Header<'a>)>,
    /// Usually JSON.
    pub payload: &'a [u8],
}

impl<'a> Message<'a> {
    /// A header by its exact name, such as `:event-type`.
    pub fn header(&self, name: &str) -> Option<Header<'a>> {
        self.headers.iter().find(|(n, _)| *n == name).map(|(_, value)| *value)
    }

    /// Empty if absent or not a string.
    fn text(&self, name: &str) -> &'a str {
        if let Some(Header::Text(text)) = self.header(name) { text } else { "" }
    }
}

/// One event message.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Event<'a> {
    /// `:event-type`, such as `chunk` (Invoke) or `contentBlockDelta` (Converse).
    pub kind: &'a str,
    /// Usually JSON.
    pub payload: &'a [u8],
}

/// A stream that can't go on. The provider may already have billed it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AwsError {
    /// The provider's status, or 502 for bytes that don't decode.
    pub status: u16,
    /// Provider text. [`EventStreamDecoder`] takes its secrets out. [`Messages`] knows none, so
    /// there only what looks like a key is gone.
    pub detail: String,
}

fn broken(detail: impl std::fmt::Display) -> AwsError {
    AwsError { status: 502, detail: format!("provider event stream does not decode: {detail}") }
}

/// The status of each Bedrock stream exception, from botocore's `bedrock-runtime` model.
fn exception_status(name: &str) -> u16 {
    match name {
        "modelTimeoutException" => 408,
        "modelStreamErrorException" => 424,
        "throttlingException" => 429,
        "internalServerException" => 500,
        "serviceUnavailableException" => 503,
        _ => 400,
    }
}

/// Splits a stream into messages and checks every checksum. For callers with their own rules for
/// headers and exceptions, such as Bedrock Converse. Others use [`EventStreamDecoder`].
#[derive(Default, Debug)]
pub struct Messages {
    pending: Vec<u8>,
    /// Length of the first pending message, once its prelude was checked.
    length: Option<usize>,
    received: u64,
    decoded: u64,
    error: Option<AwsError>,
}

impl Messages {
    /// Nothing buffered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Hand every message that `chunk` completes to `each`, in order and at once. `each` returns
    /// false to stop, and the rest of the stream is then ignored.
    ///
    /// Fails for damaged bytes. The messages before them are handed over first, however the
    /// stream was cut. Later calls repeat the error.
    pub fn feed(
        &mut self,
        chunk: &[u8],
        mut each: impl FnMut(Message<'_>) -> bool,
    ) -> Result<(), AwsError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        self.received = self.received.saturating_add(chunk.len() as u64);
        // Decode from the chunk itself unless a message started earlier.
        let mut buffer = std::mem::take(&mut self.pending);
        let result = if buffer.is_empty() {
            self.split(chunk, &mut each).map(|used| {
                buffer.extend_from_slice(chunk.get(used..).unwrap_or_default());
            })
        } else {
            buffer.extend_from_slice(chunk);
            self.split(&buffer, &mut each).map(|used| {
                buffer.drain(..used);
            })
        };
        self.pending = buffer;
        result.inspect_err(|error| self.error = Some(error.clone()))
    }

    /// True if no unfinished message is left.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// The body ended by itself. Fails if that was inside a message or before the first one.
    pub fn finish(&mut self) -> Result<(), AwsError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        let left = self.received.saturating_sub(self.decoded);
        let detail = if self.decoded == 0 {
            format!("provider event stream held no message ({} bytes)", self.received)
        } else if left > 0 {
            format!("provider event stream ended inside a message ({left} bytes left)")
        } else {
            return Ok(());
        };
        Err(AwsError { status: 502, detail })
    }

    /// Returns how many bytes were used.
    fn split(
        &mut self,
        data: &[u8],
        each: &mut impl FnMut(Message<'_>) -> bool,
    ) -> Result<usize, AwsError> {
        let mut used = 0;
        while let Some(rest) = data.get(used..).filter(|rest| rest.len() >= PRELUDE) {
            let length = match self.length {
                Some(length) => length,
                None => *self.length.insert(prelude(rest)?),
            };
            let Some(message) = rest.get(..length) else { break };
            self.length = None;
            used += length;
            self.decoded = self.decoded.saturating_add(length as u64);
            if !each(decode(message)?) {
                return Ok(data.len());
            }
        }
        Ok(used)
    }
}

/// Splits a stream into events. Exceptions and errors of the provider end it.
#[derive(Debug)]
pub struct EventStreamDecoder {
    messages: Messages,
    secrets: Vec<Secret>,
    /// What the provider reported.
    error: Option<AwsError>,
}

impl EventStreamDecoder {
    /// `secrets` is what no error may show: the key and any private name.
    pub fn new(secrets: Vec<Secret>) -> Self {
        Self { messages: Messages::new(), secrets, error: None }
    }

    /// Hand every event that `chunk` completes to `each`, in order and at once.
    ///
    /// Fails for an exception or error message and for damaged bytes. The events before it are
    /// handed over first, however the stream was cut. Later calls repeat the error.
    pub fn feed(&mut self, chunk: &[u8], mut each: impl FnMut(Event<'_>)) -> Result<(), AwsError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        let mut reported = None;
        let fed = self.messages.feed(chunk, |message| {
            reported = event(&message, &mut each).err();
            reported.is_none()
        });
        reported.map_or(fed, Err).map_err(|error| self.fail(error))
    }

    /// The body ended by itself. Fails if that was inside a message or before the first one.
    pub fn finish(&mut self) -> Result<(), AwsError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        self.messages.finish()
    }

    fn fail(&mut self, error: AwsError) -> AwsError {
        let detail = gw_types::mask(&error.detail, self.secrets.iter().map(Secret::expose));
        self.error.insert(AwsError { detail, ..error }).clone()
    }
}

/// Hand over an event, or give the error that a message reports. Other kinds carry nothing.
fn event(message: &Message<'_>, each: &mut impl FnMut(Event<'_>)) -> Result<(), AwsError> {
    match message.text(":message-type") {
        "event" => each(Event { kind: message.text(":event-type"), payload: message.payload }),
        "exception" => {
            let name = message.text(":exception-type");
            let text = String::from_utf8_lossy(message.payload);
            let detail = if name.is_empty() { text.into() } else { format!("{name}: {text}") };
            return Err(AwsError { status: exception_status(name), detail });
        }
        "error" => {
            let (code, text) = (message.text(":error-code"), message.text(":error-message"));
            return Err(AwsError { status: 400, detail: format!("{code}: {text}") });
        }
        _ => {}
    }
    Ok(())
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..)?.first_chunk().map(|bytes| u32::from_be_bytes(*bytes))
}

fn check(data: &[u8], expected: u32) -> Result<(), AwsError> {
    let calculated = crc32(data);
    if calculated == expected {
        return Ok(());
    }
    Err(broken(format_args!(
        "Checksum mismatch: expected 0x{expected:08x}, calculated 0x{calculated:08x}"
    )))
}

/// The checked length of the message that starts here.
fn prelude(data: &[u8]) -> Result<usize, AwsError> {
    let (Some(total), Some(headers), Some(crc)) = (be32(data, 0), be32(data, 4), be32(data, 8))
    else {
        return Err(broken("short prelude"));
    };
    check(data.get(..8).unwrap_or_default(), crc)?;
    let (total, headers) = (total as usize, headers as usize);
    if headers > MAX_HEADERS {
        let limit = "exceeded the maximum of";
        return Err(broken(format_args!("Header length of {headers} {limit} {MAX_HEADERS}")));
    }
    // botocore computes a negative payload length here. No valid message has one.
    let Some(payload) = total.checked_sub(OVERHEAD + headers) else {
        return Err(broken("message shorter than its headers"));
    };
    if payload > MAX_PAYLOAD {
        let limit = "exceeded the maximum of";
        return Err(broken(format_args!("Payload length of {payload} {limit} {MAX_PAYLOAD}")));
    }
    Ok(total)
}

/// `message` is one whole message whose prelude was checked.
fn decode(message: &[u8]) -> Result<Message<'_>, AwsError> {
    let malformed = || broken("malformed message");
    let end = message.len().checked_sub(4).ok_or_else(malformed)?;
    let (body, _) = message.split_at(end);
    // Covers the prelude too.
    check(body, be32(message, end).ok_or_else(malformed)?)?;
    let split = PRELUDE + be32(message, 4).ok_or_else(malformed)? as usize;
    let mut data = body.get(PRELUDE..split).ok_or_else(malformed)?;
    let payload = body.get(split..).ok_or_else(malformed)?;
    let mut headers: Vec<(&str, Header<'_>)> = Vec::with_capacity(4);
    while !data.is_empty() {
        let (name, value) = header(&mut data).ok_or_else(|| broken("malformed header"))?;
        if headers.iter().any(|(n, _)| *n == name) {
            let name = gw_types::mask(name, []);
            return Err(broken(format_args!("Duplicate header present: \"{name}\"")));
        }
        headers.push((name, value));
    }
    Ok(Message { headers, payload })
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, tail) = data.split_at_checked(len)?;
    *data = tail;
    Some(head)
}

fn header<'a>(data: &mut &'a [u8]) -> Option<(&'a str, Header<'a>)> {
    let name_len = *take(data, 1)?.first()?;
    let name = std::str::from_utf8(take(data, name_len.into())?).ok()?;
    let kind = *take(data, 1)?.first()?;
    let len = match kind {
        0 | 1 => 0, // true, false
        2 => 1,
        3 => 2,
        4 => 4,
        5 | 8 => 8, // long, timestamp
        6 | 7 => u16::from_be_bytes(*take(data, 2)?.first_chunk()?).into(),
        9 => 16, // UUID
        _ => return None,
    };
    let value = take(data, len)?;
    let value =
        if kind == 7 { Header::Text(std::str::from_utf8(value).ok()?) } else { Header::Other };
    Some((name, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        let mut head = Vec::new();
        for (name, value) in headers {
            head.push(name.len() as u8);
            head.extend(name.bytes());
            head.push(7);
            head.extend((value.len() as u16).to_be_bytes());
            head.extend(value.bytes());
        }
        let total = OVERHEAD + head.len() + payload.len();
        let mut out = [(total as u32).to_be_bytes(), (head.len() as u32).to_be_bytes()].concat();
        out.extend(crc32(&out).to_be_bytes());
        out.extend(head);
        out.extend(payload);
        out.extend(crc32(&out).to_be_bytes());
        out
    }

    fn message(kind: &str, payload: &[u8]) -> Vec<u8> {
        raw(&[(":message-type", "event"), (":event-type", kind)], payload)
    }

    /// What a provider can put into an error, in every place that has provider text.
    #[test]
    fn errors_show_no_secret() {
        let kind = |kind| (":message-type", kind);
        let text = "PRIVATE/key and sk-abcdefgh and host.internal";
        for (status, bytes) in [
            (
                429,
                raw(
                    &[kind("exception"), (":exception-type", "throttlingException")],
                    text.as_bytes(),
                ),
            ),
            (400, raw(&[kind("exception"), (":exception-type", text)], b"{}")),
            (400, raw(&[kind("exception")], text.as_bytes())),
            (400, raw(&[kind("error"), (":error-code", text), (":error-message", "x")], b"")),
            (400, raw(&[kind("error"), (":error-code", "x"), (":error-message", text)], b"")),
            (502, raw(&[(text, "a"), (text, "b")], b"")),
        ] {
            let secrets = vec![Secret::new("PRIVATE/key"), Secret::new("host.internal")];
            let mut decoder = EventStreamDecoder::new(secrets);
            let error = decoder.feed(&bytes, |_| panic!()).unwrap_err();
            assert_eq!(error.status, status);
            assert!(error.detail.contains("*** and *** and ***"), "{}", error.detail);
            assert_eq!(decoder.feed(b"", |_| ()), Err(error.clone()));
            assert_eq!(decoder.finish(), Err(error));
            let shown = Messages::new().feed(&bytes, |_| true).err().map(|e| e.detail);
            assert!(!shown.unwrap_or_default().contains("abcdefgh"));
        }
    }

    #[test]
    fn whole_messages_at_every_split() {
        let stream =
            [raw(&[("a", "b"), (":content-type", "é")], b"one"), raw(&[], b""), raw(&[], b"3")];
        let stream = stream.concat();
        for i in 0..=stream.len() {
            for j in i..=stream.len() {
                let (mut messages, mut seen) = (Messages::new(), Vec::new());
                for part in [&stream[..i], &stream[i..j], &stream[j..]] {
                    let each = |m: Message<'_>| {
                        assert_eq!(m.header(":content-type").is_some(), seen.is_empty());
                        seen.push(m.payload.to_vec());
                        true
                    };
                    messages.feed(part, each).unwrap();
                }
                assert!(messages.is_empty() && messages.finish().is_ok());
                assert_eq!(seen, [b"one".to_vec(), b"".to_vec(), b"3".to_vec()]);
            }
        }
    }

    #[test]
    fn a_caller_can_stop() {
        let mut messages = Messages::new();
        let mut seen = 0;
        messages.feed(&raw(&[], b"").repeat(3), |_| (seen += 1, false).1).unwrap();
        assert!(seen == 1 && messages.is_empty());
    }

    #[test]
    fn any_damaged_byte_is_refused() {
        let good = message("contentBlockDelta", b"{\"a\":1}");
        for at in 0..good.len() {
            for flip in 1..=255u8 {
                let mut bad = good.clone();
                bad[at] ^= flip;
                let mut decoder = EventStreamDecoder::new(Vec::new());
                let fed = decoder.feed(&bad, |_| panic!("damaged event at {at}"));
                assert!(fed.and_then(|()| decoder.finish()).is_err(), "{at}");
            }
        }
    }

    #[test]
    fn a_cut_stream_is_an_error() {
        let good = message("a", b"{}");
        for at in 0..good.len() {
            let mut decoder = EventStreamDecoder::new(Vec::new());
            decoder.feed(&good[..at], |_| panic!()).unwrap();
            assert_eq!(decoder.finish().unwrap_err().status, 502);
        }
    }

    #[test]
    fn errors_repeat() {
        let mut decoder = EventStreamDecoder::new(Vec::new());
        let error = decoder.feed(&[0; 12], |_| ()).unwrap_err();
        assert_eq!(decoder.feed(&message("a", b""), |_| panic!()), Err(error));
    }
}
