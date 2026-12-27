//! AWS binary event streams, as Bedrock sends them.

use crc32fast::hash as crc32;

const PRELUDE: usize = 12;
/// Prelude and message checksum.
const OVERHEAD: usize = PRELUDE + 4;
const MAX_HEADERS: usize = 128 * 1024;
const MAX_PAYLOAD: usize = 24 * 1024 * 1024;

/// One event message whose checksums were right.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Event<'a> {
    /// `:event-type`, such as `chunk` (Invoke) or `contentBlockDelta` (Converse).
    pub kind: &'a str,
    /// Usually JSON.
    pub payload: &'a [u8],
}

/// A stream that can't go on. The provider may already have billed it.
///
/// `detail` can hold provider text. Mask it before it goes into an error or a log.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AwsError {
    /// The provider's status, or 502 for bytes that don't decode.
    pub status: u16,
    /// Not masked.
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

/// Splits a stream into events and checks every checksum.
#[derive(Default, Debug)]
pub struct EventStreamDecoder {
    pending: Vec<u8>,
    /// Length of the first pending message, once its prelude was checked.
    length: Option<usize>,
    received: u64,
    decoded: u64,
    error: Option<AwsError>,
}

impl EventStreamDecoder {
    /// Nothing buffered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Hand every event that `chunk` completes to `each`, in order and at once.
    ///
    /// Fails for an exception or error message and for damaged bytes. The events before it are
    /// handed over first, however the stream was cut. Later calls repeat the error.
    pub fn feed(&mut self, chunk: &[u8], mut each: impl FnMut(Event<'_>)) -> Result<(), AwsError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        self.received = self.received.saturating_add(chunk.len() as u64);
        // Decode from the chunk itself unless a message started earlier.
        let mut buffer = std::mem::take(&mut self.pending);
        let result = if buffer.is_empty() {
            self.messages(chunk, &mut each).map(|used| {
                buffer.extend_from_slice(chunk.get(used..).unwrap_or_default());
            })
        } else {
            buffer.extend_from_slice(chunk);
            self.messages(&buffer, &mut each).map(|used| {
                buffer.drain(..used);
            })
        };
        self.pending = buffer;
        result.inspect_err(|error| self.error = Some(error.clone()))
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
    fn messages(
        &mut self,
        data: &[u8],
        each: &mut impl FnMut(Event<'_>),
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
            if let Some(event) = decode(message)? {
                each(event);
            }
        }
        Ok(used)
    }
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
fn decode(message: &[u8]) -> Result<Option<Event<'_>>, AwsError> {
    let malformed = || broken("malformed message");
    let end = message.len().checked_sub(4).ok_or_else(malformed)?;
    let (body, _) = message.split_at(end);
    // Covers the prelude too.
    check(body, be32(message, end).ok_or_else(malformed)?)?;
    let split = PRELUDE + be32(message, 4).ok_or_else(malformed)? as usize;
    let headers = Headers::read(body.get(PRELUDE..split).ok_or_else(malformed)?)?;
    let payload = body.get(split..).ok_or_else(malformed)?;
    match headers.message {
        "event" => Ok(Some(Event { kind: headers.event, payload })),
        "exception" => {
            let (name, text) = (headers.exception, String::from_utf8_lossy(payload));
            let detail = if name.is_empty() { text.into() } else { format!("{name}: {text}") };
            Err(AwsError { status: exception_status(name), detail })
        }
        "error" => {
            let detail = format!("{}: {}", headers.code, headers.text);
            Err(AwsError { status: 400, detail })
        }
        // Other kinds carry nothing for us.
        _ => Ok(None),
    }
}

/// The headers that matter. Empty if absent or not a string.
#[derive(Default)]
struct Headers<'a> {
    message: &'a str,
    event: &'a str,
    exception: &'a str,
    code: &'a str,
    text: &'a str,
}

impl<'a> Headers<'a> {
    fn read(mut data: &'a [u8]) -> Result<Self, AwsError> {
        let mut out = Self::default();
        let mut seen: Vec<&str> = Vec::with_capacity(4);
        while !data.is_empty() {
            let (name, value) = header(&mut data).ok_or_else(|| broken("malformed header"))?;
            if seen.contains(&name) {
                return Err(broken(format_args!("Duplicate header present: \"{name}\"")));
            }
            seen.push(name);
            match name {
                ":message-type" => out.message = value,
                ":event-type" => out.event = value,
                ":exception-type" => out.exception = value,
                ":error-code" => out.code = value,
                ":error-message" => out.text = value,
                _ => {}
            }
        }
        Ok(out)
    }
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, tail) = data.split_at_checked(len)?;
    *data = tail;
    Some(head)
}

/// Name and value. The value is empty unless it is a string.
fn header<'a>(data: &mut &'a [u8]) -> Option<(&'a str, &'a str)> {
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
    Some((name, if kind == 7 { std::str::from_utf8(value).ok()? } else { "" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(kind: &str, payload: &[u8]) -> Vec<u8> {
        let mut headers = Vec::new();
        for (name, value) in [(":message-type", "event"), (":event-type", kind)] {
            headers.push(name.len() as u8);
            headers.extend(name.bytes());
            headers.push(7);
            headers.extend((value.len() as u16).to_be_bytes());
            headers.extend(value.bytes());
        }
        let total = OVERHEAD + headers.len() + payload.len();
        let mut out = [(total as u32).to_be_bytes(), (headers.len() as u32).to_be_bytes()].concat();
        out.extend(crc32(&out).to_be_bytes());
        out.extend(headers);
        out.extend(payload);
        out.extend(crc32(&out).to_be_bytes());
        out
    }

    #[test]
    fn any_damaged_byte_is_refused() {
        let good = message("contentBlockDelta", b"{\"a\":1}");
        for at in 0..good.len() {
            for flip in [1u8, 0x80, 0xff] {
                let mut bad = good.clone();
                bad[at] ^= flip;
                let mut decoder = EventStreamDecoder::new();
                let fed = decoder.feed(&bad, |_| panic!("damaged event at {at}"));
                assert!(fed.and_then(|()| decoder.finish()).is_err(), "{at}");
            }
        }
    }

    #[test]
    fn a_cut_stream_is_an_error() {
        let good = message("a", b"{}");
        for at in 0..good.len() {
            let mut decoder = EventStreamDecoder::new();
            decoder.feed(&good[..at], |_| panic!()).unwrap();
            assert_eq!(decoder.finish().unwrap_err().status, 502);
        }
    }

    #[test]
    fn errors_repeat() {
        let mut decoder = EventStreamDecoder::new();
        let error = decoder.feed(&[0; 12], |_| ()).unwrap_err();
        assert_eq!(decoder.feed(&message("a", b""), |_| panic!()), Err(error));
    }
}
