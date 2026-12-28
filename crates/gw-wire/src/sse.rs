//! Server-Sent Events across network chunks.

use crate::strip;
use gw_types::GatewayError;
use memchr::memchr_iter;
use std::borrow::Cow;

/// The most bytes kept for one unfinished event.
pub const MAX_PENDING: usize = 16 * 1024 * 1024;

/// One event with its delimiter, exactly as received.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SseFrame<'a> {
    /// The original bytes. Forward these.
    pub raw: &'a [u8],
}

impl<'a> SseFrame<'a> {
    /// The value of the `data:` field. Each line is stripped, several are joined by `\n`.
    /// `None` without such a field. Computed on each call and only copied for several lines.
    pub fn data(&self) -> Option<Cow<'a, [u8]>> {
        let mut found: Option<Cow<'a, [u8]>> = None;
        let mut from = 0;
        for end in memchr_iter(b'\n', self.raw).chain([self.raw.len()]) {
            let line = self.raw.get(from..end).unwrap_or_default();
            from = end + 1;
            let Some(value) = strip(line).strip_prefix(b"data:").map(strip) else { continue };
            match &mut found {
                None => found = Some(Cow::Borrowed(value)),
                Some(all) => {
                    let all = all.to_mut();
                    all.push(b'\n');
                    all.extend_from_slice(value);
                }
            }
        }
        found
    }

    /// The `data: [DONE]` terminator.
    pub fn done(&self) -> bool {
        self.data().as_deref() == Some(b"[DONE]")
    }
}

/// Splits a byte stream into events without losing a byte.
///
/// An event ends at the first blank line, whether lines end in LF, CRLF or a mix. How the
/// stream was cut into chunks never changes the events.
#[derive(Default, Debug)]
pub struct SseEvents {
    pending: Vec<u8>,
}

/// Position just after the first blank line that ends inside `chunk`. `before` holds the
/// earlier bytes of the same event and contains no complete blank line.
fn event_end(before: &[u8], chunk: &[u8]) -> Option<usize> {
    let back = |i: usize, n: usize| match i.checked_sub(n) {
        Some(at) => chunk.get(at),
        None => before.len().checked_sub(n - i).and_then(|at| before.get(at)),
    };
    memchr_iter(b'\n', chunk)
        .find(|&i| match back(i, 1) {
            Some(b'\n') => true,
            Some(b'\r') => back(i, 2) == Some(&b'\n'),
            _ => false,
        })
        .map(|i| i + 1)
}

impl SseEvents {
    /// Nothing buffered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Hand every event that `chunk` completes to `each`, in order and at once.
    ///
    /// Fails with 502 if more than [`MAX_PENDING`] bytes would stay buffered. As in Python,
    /// no event of that chunk is handed over then.
    pub fn feed(
        &mut self,
        chunk: &[u8],
        mut each: impl FnMut(SseFrame<'_>),
    ) -> Result<(), GatewayError> {
        if self.pending.len() + chunk.len() > MAX_PENDING && self.rest(chunk) > MAX_PENDING {
            return Err(GatewayError::reply_rejected(
                "provider SSE event exceeds the buffer limit",
            ));
        }
        let mut chunk = chunk;
        if !self.pending.is_empty() {
            let Some(end) = event_end(&self.pending, chunk) else {
                self.pending.extend_from_slice(chunk);
                return Ok(());
            };
            let (head, tail) = chunk.split_at(end);
            self.pending.extend_from_slice(head);
            each(SseFrame { raw: &self.pending });
            self.pending.clear();
            chunk = tail;
        }
        while let Some(end) = event_end(&[], chunk) {
            let (raw, tail) = chunk.split_at(end);
            each(SseFrame { raw });
            chunk = tail;
        }
        self.pending.extend_from_slice(chunk);
        Ok(())
    }

    /// Bytes that would stay buffered after `chunk`.
    fn rest(&self, chunk: &[u8]) -> usize {
        let Some(mut at) = event_end(&self.pending, chunk) else {
            return self.pending.len() + chunk.len();
        };
        while let Some(end) = event_end(&[], &chunk[at..]) {
            at += end;
        }
        chunk.len() - at
    }

    /// True if no unfinished event is buffered.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// True if `chunk` holds only complete events, judged without looking for each of them.
    /// False can also mean "unknown".
    pub(crate) fn only_whole(&self, chunk: &[u8]) -> bool {
        // A run of three line ends can leave one of them to the next event.
        self.pending.is_empty()
            && chunk.ends_with(b"\n\n")
            && !chunk.ends_with(b"\n\n\n")
            && !chunk.ends_with(b"\n\r\n\n")
    }

    /// The bytes after the last blank line: a final event the provider did not terminate.
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        let tail = std::mem::take(&mut self.pending);
        (!tail.is_empty()).then_some(tail)
    }
}

/// How much more of a rejected stream may be read to learn what it cost.
///
/// Read at most [`TailBudget::SECONDS`] in total, never forward what was read, and stop as
/// soon as [`take`](Self::take) returns false.
#[derive(Clone, Copy, Debug)]
pub struct TailBudget {
    bytes: usize,
    chunks: u8,
    /// The last two bytes of the unfinished event, and how many of them there are.
    last: ([u8; 2], usize),
}

impl TailBudget {
    /// Time limit for the whole tail.
    pub const SECONDS: u64 = 1;

    /// 64 KiB and 128 chunks that end an event.
    pub fn new() -> Self {
        Self { bytes: 64 * 1024, chunks: 128, last: ([0; 2], 0) }
    }

    /// Count one chunk that was read. False if no further one may be read.
    ///
    /// Python counts every chunk, and there one is nearly always a whole event. Here a chunk
    /// without the end of an event costs only its bytes, so that a network which delivers
    /// single bytes can't decide whether the usage at the end is found.
    pub fn take(&mut self, chunk: &[u8]) -> bool {
        // Even an empty chunk costs something, so that this ends.
        self.bytes = self.bytes.saturating_sub(chunk.len().max(1));
        let (last, length) = self.last;
        let mut before = last.get(2 - length..).unwrap_or_default();
        let mut rest = chunk;
        let mut ended = false;
        while let Some(end) = event_end(before, rest) {
            (before, rest, ended) = (&[], rest.get(end..).unwrap_or_default(), true);
        }
        let mut last = [0; 2];
        let length = (before.len() + rest.len()).min(2);
        let bytes = before.iter().rev();
        for (to, from) in last.iter_mut().rev().zip(rest.iter().rev().chain(bytes)) {
            *to = *from;
        }
        self.last = (last, length);
        self.chunks = self.chunks.saturating_sub(u8::from(ended));
        self.bytes > 0 && self.chunks > 0
    }
}

impl Default for TailBudget {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&[u8]]) -> (Vec<Vec<u8>>, Option<Vec<u8>>) {
        let (mut events, mut out) = (SseEvents::new(), Vec::new());
        for chunk in chunks {
            events.feed(chunk, |f| out.push(f.raw.to_vec())).unwrap();
        }
        (out, events.finish())
    }

    #[test]
    fn every_mix_of_line_ends_frames_alike_at_every_split() {
        let text =
            b"\n\ndata: a\r\n\r\ndata: b\n\r\n\n\n\nevent: x\r\ndata: c\r\n\n: hi\r\r\n\ntail\r\n";
        let whole = run(&[text]);
        assert_eq!(whole.0.concat().len() + whole.1.as_ref().unwrap().len(), text.len());
        for i in 0..=text.len() {
            for j in i..=text.len() {
                assert_eq!(run(&[&text[..i], &text[i..j], &text[j..]]), whole);
            }
        }
    }

    #[test]
    fn data_joins_lines_and_strips_like_python() {
        let data = |raw: &'static [u8]| SseFrame { raw }.data().map(Cow::into_owned);
        assert_eq!(data(b"data: a\x0b\r\n  data:b \n\n").unwrap(), b"a\nb");
        assert_eq!(data(b"data:\n\n").unwrap(), b"");
        assert_eq!(data(b": ping\n\n"), None);
        assert_eq!(data(b"data: x").unwrap(), b"x");
        assert!(SseFrame { raw: b"data:[DONE]\r\n\r\n" }.done());
    }

    #[test]
    fn the_buffer_is_bounded_but_a_complete_event_is_not() {
        let big = vec![b'a'; MAX_PENDING];
        let mut events = SseEvents::new();
        events.feed(&big, |_| unreachable!()).unwrap();
        assert!(events.feed(b"a", |_| unreachable!()).is_err());
        let mut seen = 0;
        events.feed(b"a\n\nb", |f| seen = f.raw.len()).unwrap();
        assert_eq!((seen, events.finish()), (MAX_PENDING + 3, Some(b"b".to_vec())));
    }

    #[test]
    fn the_tail_is_bounded() {
        let reads = |chunk: &[u8]| {
            let mut tail = TailBudget::new();
            (0..100_000).take_while(|_| tail.take(chunk)).count()
        };
        // Whole events, one or more in a chunk, are counted as in Python.
        assert_eq!((reads(b"data: a\n\n"), reads(b"a\r\n\r\nb\n\nc")), (127, 127));
        // Pieces of an event, and even nothing, cost bytes.
        assert_eq!((reads(b"a"), reads(b"a\n"), reads(b"")), (65_535, 32_767, 65_535));
        let mut tail = TailBudget::new();
        assert!(tail.take(&[b'a'; 65_535]) && !tail.take(b"a"));
        // 127 events still leave room for one more, however they are cut.
        for event in [&b"data: a\n\n"[..], b"data: a\r\n\r\n", b"data: a\n\r\n"] {
            for size in 1..=event.len() {
                let mut tail = TailBudget::new();
                let stream = event.repeat(128);
                let went = stream.chunks(size).take_while(|chunk| tail.take(chunk)).count();
                assert!((went + 1) * size > event.len() * 127, "{size}: {went}");
            }
        }
    }
}
