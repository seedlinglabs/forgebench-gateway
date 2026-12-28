//! Finds the provider's events in what the network delivered, so that money and content are
//! decided by the order of the events and never by how many of them came in one read.

use gw_types::{Call, Operation};

/// The longest AWS message that is followed. The translator refuses a longer one.
const MAX_MESSAGE: usize = 16 * 1024 * 1024;

/// Where the events of one body end. It keeps no bytes: the stages buffer what they need.
#[derive(Debug)]
pub(crate) enum Cuts {
    /// Events end at a blank line, as in `gw_wire::sse`. The last bytes of the unfinished one.
    Lines { last: [u8; 2], seen: usize },
    /// AWS messages begin with their length.
    Messages { length: [u8; 4], seen: usize, left: usize },
    /// A length that can't be. The rest is for the translator to refuse.
    Lost,
}

impl Cuts {
    pub fn new(call: &Call) -> Self {
        if call.op == Operation::Chat && call.family.0 == "bedrock" {
            Self::Messages { length: [0; 4], seen: 0, left: 0 }
        } else {
            Self::lines()
        }
    }

    /// For events that a translator wrote.
    pub fn lines() -> Self {
        Self::Lines { last: [0; 2], seen: 0 }
    }

    /// How many bytes of `chunk` belong to the current event, and whether they complete it.
    /// At least one, unless `chunk` is empty.
    pub fn next(&mut self, chunk: &[u8]) -> (usize, bool) {
        match self {
            Self::Lines { last, seen } => {
                let mut from = 0;
                while let Some(i) = line_end(chunk, from) {
                    let back = |n: usize| match i.checked_sub(n) {
                        Some(at) => chunk.get(at),
                        // `last` ends with the newest byte.
                        None if n - i <= *seen => last.get(2 + i - n),
                        None => None,
                    };
                    let blank = match back(1) {
                        Some(b'\n') => true,
                        Some(b'\r') => back(2) == Some(&b'\n'),
                        _ => false,
                    };
                    if blank {
                        *seen = 0;
                        return (i + 1, true);
                    }
                    from = i + 1;
                }
                for byte in chunk.get(chunk.len().saturating_sub(2)..).unwrap_or_default() {
                    *last = [last[1], *byte];
                }
                *seen = (*seen + chunk.len()).min(2);
                (chunk.len(), false)
            }
            Self::Messages { length, seen, left } => {
                let mut used = 0;
                for (to, from) in length.iter_mut().skip(*seen).zip(chunk) {
                    *to = *from;
                    used += 1;
                }
                *seen += used;
                if *seen < 4 {
                    return (used, false);
                }
                if used > 0 {
                    let total = usize::try_from(u32::from_be_bytes(*length)).unwrap_or(usize::MAX);
                    if !(16..=MAX_MESSAGE).contains(&total) {
                        *self = Self::Lost;
                        return (chunk.len(), false);
                    }
                    *left = total - 4;
                }
                let more = (*left).min(chunk.len() - used);
                *left -= more;
                let ended = *left == 0;
                if ended {
                    *seen = 0;
                }
                (used + more, ended)
            }
            Self::Lost => (chunk.len(), false),
        }
    }
}

/// The next `\n` at or after `from`. Whole blocks are compared at once, which the compiler turns
/// into vector instructions. Events are searched once more here, so this has to be quick.
fn line_end(chunk: &[u8], mut from: usize) -> Option<usize> {
    while let Some(block) = chunk.get(from..).and_then(<[u8]>::first_chunk::<32>) {
        if block.iter().fold(false, |found, byte| found | (*byte == b'\n')) {
            break;
        }
        from += block.len();
    }
    let at = chunk.get(from..)?.iter().position(|byte| *byte == b'\n')?;
    Some(from + at)
}

/// How much of a stream that our own check refused may still be read for its usage: 64 KiB and
/// 128 events. Both are judged only where an event ends, so that the network has no say in it.
/// The time limit around it ends an event that never does.
pub(crate) struct Tail {
    bytes: usize,
    events: u8,
}

impl Tail {
    pub fn new() -> Self {
        Self { bytes: 64 * 1024, events: 128 }
    }

    /// Count what was read. False if no further event may be read.
    pub fn take(&mut self, bytes: usize, ended: bool) -> bool {
        self.bytes = self.bytes.saturating_sub(bytes);
        self.events = self.events.saturating_sub(u8::from(ended));
        !ended || (self.bytes > 0 && self.events > 0)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use gw_wire::sse::SseEvents;

    fn ends(mut cuts: Cuts, chunks: &[&[u8]]) -> Vec<usize> {
        let (mut at, mut found) = (0, Vec::new());
        for mut chunk in chunks.iter().copied() {
            while !chunk.is_empty() {
                let (used, ended) = cuts.next(chunk);
                assert!(used > 0);
                at += used;
                chunk = &chunk[used..];
                if ended {
                    found.push(at);
                }
            }
        }
        found
    }

    #[test]
    fn events_end_where_the_other_stages_see_it() {
        let text =
            b"\n\ndata: a\r\n\r\ndata: b\n\r\n\n\n\nevent: x\r\ndata: c\r\n\n: hi\r\r\n\ntail\r\n";
        let (mut at, mut wanted) = (0, Vec::new());
        SseEvents::new()
            .feed(text, |frame| {
                at += frame.raw.len();
                wanted.push(at);
            })
            .unwrap();
        for i in 0..=text.len() {
            for j in i..=text.len() {
                let cuts = Cuts::Lines { last: [0; 2], seen: 0 };
                assert_eq!(ends(cuts, &[&text[..i], &text[i..j], &text[j..]]), wanted);
            }
        }
    }

    #[test]
    fn messages_end_where_their_length_says() {
        let mut all = Vec::new();
        for length in [16_u32, 40, 17] {
            all.extend(length.to_be_bytes());
            all.resize(all.len() + length as usize - 4, b'\n');
        }
        for i in 0..=all.len() {
            for j in i..=all.len() {
                let cuts = Cuts::Messages { length: [0; 4], seen: 0, left: 0 };
                assert_eq!(ends(cuts, &[&all[..i], &all[i..j], &all[j..]]), [16, 56, 73]);
            }
        }
        let cuts = Cuts::Messages { length: [0; 4], seen: 0, left: 0 };
        assert!(ends(cuts, &[&[0, 0], &[0, 3, 1], &[2]]).is_empty());
    }
}
