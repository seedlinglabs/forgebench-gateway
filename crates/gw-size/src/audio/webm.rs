//! The length of a WebM: its Duration element or its latest block, whichever is later.

pub(super) const MAGIC: &[u8] = b"\x1aE\xdf\xa3";

// Masters are stepped into, so that a live recording's unknown sizes read like known ones.
const SEGMENT: u64 = 0x1853_8067;
const INFO: u64 = 0x1549_A966;
const CLUSTER: u64 = 0x1F43_B675;
const BLOCK_GROUP: u64 = 0xA0;
const TIMECODE_SCALE: u64 = 0x2A_D7B1;
const DURATION: u64 = 0x4489;
const CLUSTER_TIME: u64 = 0xE7;
const SIMPLE_BLOCK: u64 = 0xA3;
const BLOCK: u64 = 0xA1;
/// Hours of speech. A file of tiny elements stops here and gets the bound from its size.
const MAX_ELEMENTS: usize = 200_000;

/// An EBML integer and its length.
fn vint(data: &[u8], keep_marker: bool) -> Option<(u64, usize)> {
    let length = data.first()?.leading_zeros() as usize + 1;
    if length > 8 {
        return None;
    }
    let value = data.get(..length)?.iter().fold(0, |v, b| v << 8 | u64::from(*b));
    let mask = if keep_marker { u64::MAX } else { (1 << (7 * length)) - 1 };
    Some((value & mask, length))
}

/// A big-endian integer of any length as the nearest double. `None` beyond the range of one.
fn big(bytes: &[u8]) -> Option<f64> {
    let start = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    let bytes = bytes.get(start..)?;
    let (top, rest) = bytes.split_at_checked(15).unwrap_or((bytes, &[]));
    let mut value = top.iter().fold(0u128, |v, b| v << 8 | u128::from(*b));
    if rest.iter().any(|b| *b != 0) {
        value |= 1; // far below the last bit of a double, but enough to break a tie
    }
    let scale = i32::try_from(rest.len()).ok().filter(|n| *n < 128)? * 8;
    Some(value as f64 * 2f64.powi(scale)).filter(|v| v.is_finite())
}

/// Seconds, before rounding. An infinity stands for a number Python can't convert.
pub(super) fn duration(data: &[u8]) -> Option<f64> {
    if !data.starts_with(MAGIC) {
        return None;
    }
    let mut scale: &[u8] = &1_000_000u32.to_be_bytes();
    let mut length = 0.0f64;
    let mut cluster: Option<&[u8]> = None;
    let mut last = 0.0f64;
    let mut rest = data;
    let mut elements = 0;
    while !rest.is_empty() {
        elements += 1;
        let Some((element, n)) = vint(rest, true) else { break };
        rest = rest.get(n..).unwrap_or_default();
        let Some((size, n)) = vint(rest, false) else { break };
        rest = rest.get(n..).unwrap_or_default();
        if matches!(element, SEGMENT | INFO | CLUSTER | BLOCK_GROUP) {
            if elements == MAX_ELEMENTS {
                return None;
            }
            continue;
        }
        // An unknown size is all ones, which is always beyond the end.
        let unknown = size == (1 << (7 * n)) - 1;
        let Some((body, after)) =
            usize::try_from(size).ok().filter(|_| !unknown).and_then(|n| rest.split_at_checked(n))
        else {
            break;
        };
        rest = after;
        match element {
            TIMECODE_SCALE if !body.is_empty() => scale = body,
            DURATION => {
                if let Ok(b) = body.try_into() {
                    length = f64::from(f32::from_be_bytes(b));
                } else if let Ok(b) = body.try_into() {
                    length = f64::from_be_bytes(b);
                }
            }
            CLUSTER_TIME if !body.is_empty() => cluster = Some(body),
            SIMPLE_BLOCK | BLOCK => {
                if let Some(cluster) = cluster
                    && let Some((_, at)) = vint(body, false)
                    && let Some([a, b, ..]) = body.get(at..)
                {
                    last = last.max(block_time(cluster, i16::from_be_bytes([*a, *b])));
                }
            }
            _ => {}
        }
        if elements == MAX_ELEMENTS {
            return None;
        }
    }
    let ticks = if length.is_finite() { length.max(last) } else { last };
    let scale = big(scale).unwrap_or(f64::INFINITY);
    if ticks <= 0.0 || scale <= 0.0 {
        return None;
    }
    Some(ticks * scale / 1e9)
}

fn block_time(cluster: &[u8], offset: i16) -> f64 {
    let start = cluster.iter().position(|b| *b != 0).unwrap_or(cluster.len());
    let digits = cluster.get(start..).unwrap_or_default();
    if digits.len() < 16 {
        let time = digits.iter().fold(0i128, |v, b| v << 8 | i128::from(*b));
        return (time + i128::from(offset)) as f64;
    }
    // Longer than the age of the universe, in any scale. The offset doesn't matter.
    big(digits).unwrap_or(f64::INFINITY)
}
