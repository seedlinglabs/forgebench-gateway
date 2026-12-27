//! How long an uploaded clip is (`gateway_core/audio_duration.py`).
//!
//! The header is the client's claim, and it drives what is held. So a claim that the bytes can't
//! fit into is refused, and a plausible one is raised to what the densest format would need.

mod header;
mod webm;

use gw_types::Number;
use std::fmt;

/// The limit if `VOICE_MAX_AUDIO_SECONDS` is not set.
pub const DEFAULT_MAX_AUDIO_SECONDS: u64 = 600;

const FLOOR_BITRATE: u128 = 6_000;
const CEILING_BITRATE: u128 = 1_600_000;
const LOSSY_MAX_BITRATE: u128 = 320_000;

/// A length in thousandths of a second. It prints as Python's `Decimal` does.
#[derive(Clone, Copy, Debug)]
pub struct Seconds {
    millis: u128,
    form: Form,
}

#[derive(Clone, Copy, Debug)]
enum Form {
    /// From a header: the shortest form of a double.
    Float(f64),
    /// Computed from the size: three decimals.
    Fixed,
    /// The limit.
    Whole,
}

impl PartialEq for Seconds {
    fn eq(&self, other: &Self) -> bool {
        self.millis == other.millis
    }
}
impl Eq for Seconds {}

impl Seconds {
    /// Thousandths of a second.
    #[must_use]
    pub fn millis(self) -> u128 {
        self.millis
    }

    /// Whole seconds, rounded up.
    #[must_use]
    pub fn ceil(self) -> u64 {
        u64::try_from(self.millis.div_ceil(1000)).unwrap_or(u64::MAX)
    }

    /// `Decimal(str(round(value, 3)))` of a value that isn't negative or NaN.
    fn from_f64(value: f64) -> Self {
        // Both languages round the exact value, half to even.
        let rounded: f64 = format!("{value:.3}").parse().unwrap_or(f64::INFINITY);
        let millis = if rounded < 1e12 {
            // Below that, the double is far closer to the thousandth than half of one.
            (rounded * 1000.0).round() as u128
        } else {
            // The digits of the shortest form, as `Decimal` reads them.
            shortest_millis(rounded).unwrap_or(u128::MAX)
        };
        Self { millis, form: Form::Float(rounded) }
    }

    fn whole(seconds: u64) -> Self {
        Self { millis: u128::from(seconds) * 1000, form: Form::Whole }
    }

    /// The time `size` bytes take at a bit rate, to the nearest thousandth, half to even.
    fn at_rate(size: usize, bits_per_second: u128) -> Self {
        let bits = size as u128 * 8000;
        let (whole, rest) = (bits / bits_per_second, bits % bits_per_second);
        let up = match (rest * 2).cmp(&bits_per_second) {
            std::cmp::Ordering::Less => 0,
            std::cmp::Ordering::Equal => whole % 2,
            std::cmp::Ordering::Greater => 1,
        };
        Self { millis: whole + up, form: Form::Fixed }
    }
}

fn shortest_millis(value: f64) -> Option<u128> {
    let text = format!("{value:e}");
    let (digits, exponent) = text.split_once('e')?;
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let places = exponent.parse::<i32>().ok()? + 3 - i32::try_from(fraction.len()).ok()?;
    let digits: u128 = format!("{whole}{fraction}").parse().ok()?;
    digits.checked_mul(10u128.checked_pow(u32::try_from(places).ok()?)?)
}

/// `str(Decimal(repr))`: an exponent stays only if the digits don't reach the units.
fn decimal(repr: &str) -> String {
    let plain = repr.split_once("e+").and_then(|(digits, exponent)| {
        let (whole, fraction) = digits.split_once('.')?;
        (exponent.parse() == Ok(fraction.len())).then(|| format!("{whole}{fraction}"))
    });
    plain.unwrap_or_else(|| repr.replace('e', "E"))
}

impl fmt::Display for Seconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.form {
            Form::Float(value) => match Number::from_f64(value) {
                None => f.write_str("Infinity"),
                Some(text) => f.write_str(&decimal(text.as_str())),
            },
            Form::Fixed => write!(f, "{}.{:03}", self.millis / 1000, self.millis % 1000),
            Form::Whole => write!(f, "{}", self.millis / 1000),
        }
    }
}

/// Why a clip has no length to hold. The texts are Python's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AudioError {
    /// The first bytes match no accepted container.
    NotAudio,
    /// The header claims less time than the bytes need.
    Inconsistent {
        /// What the header says.
        claimed: Seconds,
        /// Bytes of the file.
        size: usize,
    },
    /// Longer than the limit.
    TooLong {
        /// The length or its lower bound.
        seconds: Seconds,
        /// The limit in seconds.
        limit: u64,
    },
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAudio => f.write_str(
                "the upload is not audio in a supported format \
                 (wav, mp3, flac, ogg, m4a/mp4, webm, amr)",
            ),
            Self::Inconsistent { claimed, size } => write!(
                f,
                "the audio header claims {claimed} s but the file is {size} bytes, \
                 more than any speech format holds in that time"
            ),
            Self::TooLong { seconds, limit } => {
                write!(f, "audio is about {seconds} s; the maximum is {limit} s")
            }
        }
    }
}
impl std::error::Error for AudioError {}

/// Whether the first bytes are those of an accepted container. Not a validation.
#[must_use]
pub fn looks_like_audio(data: &[u8]) -> bool {
    let is = |at: usize, magic: &[u8]| data.get(at..at + magic.len()) == Some(magic);
    (is(0, b"RIFF") && is(8, b"WAVE"))
        || is(0, b"ID3")
        || matches!(data, [0xFF, second, ..] if second & 0xE0 == 0xE0)
        || is(0, b"fLaC")
        || is(0, b"OggS")
        || is(0, webm::MAGIC)
        || is(4, b"ftyp")
        || is(0, b"#!AMR")
}

/// The length to hold for an upload. `filename` only helps to tell formats apart.
///
/// Python's `probe_seconds`.
///
/// # Errors
/// When the upload isn't audio, contradicts itself or is longer than `limit` seconds.
pub fn probe_seconds(
    data: &[u8],
    filename: Option<&str>,
    limit: u64,
) -> Result<Seconds, AudioError> {
    if !looks_like_audio(data) {
        return Err(AudioError::NotAudio);
    }
    let lossless = data.starts_with(b"fLaC")
        || (data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WAVE"));
    let densest = if lossless { CEILING_BITRATE } else { LOSSY_MAX_BITRATE };
    let floor = Seconds::at_rate(data.len(), densest);
    let most = Seconds::whole(limit);
    let too_long = |seconds| AudioError::TooLong { seconds, limit };
    let larger = |a: Seconds, b: Seconds| if b.millis > a.millis { b } else { a };

    let claimed = header::duration(data, filename)
        .map(Seconds::from_f64)
        // Zero after rounding counts as unknown here, but not in a WebM.
        .filter(|s| s.millis > 0)
        .or_else(|| webm::duration(data).map(Seconds::from_f64));
    let Some(claimed) = claimed else {
        if floor.millis > most.millis {
            return Err(too_long(floor));
        }
        let guess = Seconds::at_rate(data.len(), FLOOR_BITRATE);
        return Ok(larger(floor, if most.millis < guess.millis { most } else { guess }));
    };
    if data.len() as u128 * 8000 > claimed.millis.saturating_mul(CEILING_BITRATE) {
        return Err(AudioError::Inconsistent { claimed, size: data.len() });
    }
    let seconds = larger(claimed, floor);
    if seconds.millis > most.millis { Err(too_long(seconds)) } else { Ok(seconds) }
}

/// `a / b` as Python divides integers: the nearest double to the exact quotient.
/// `b` must not be 0 and has to be below 2^64.
fn divide(a: u128, b: u64) -> f64 {
    if a == 0 || b == 0 {
        return 0.0;
    }
    // At least 63 significant bits, plus one that says whether anything was cut off.
    let shift = a.leading_zeros();
    let (a, b) = (a << shift, u128::from(b));
    let quotient = (a / b) | u128::from(a % b != 0);
    quotient as f64 * 0.5f64.powi(shift.cast_signed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_and_printing() {
        for (value, text, millis) in [
            (0.0625, "0.062", 62),
            (1.0, "1.0", 1000),
            (12.3456, "12.346", 12_346),
            (1e16, "1E+16", 10_000_000_000_000_000_000),
            (17_592_186_044_416.12, "17592186044416.12", 17_592_186_044_416_120),
        ] {
            let s = Seconds::from_f64(value);
            assert_eq!((s.to_string().as_str(), s.millis), (text, millis));
        }
        assert_eq!(Seconds::from_f64(f64::INFINITY).to_string(), "Infinity");
        assert_eq!(Seconds::from_f64(f64::MAX).millis, u128::MAX);
        assert_eq!(Seconds::at_rate(20, LOSSY_MAX_BITRATE).millis, 0);
        assert_eq!(Seconds::at_rate(60, LOSSY_MAX_BITRATE).millis, 2);
    }

    #[test]
    fn division() {
        assert_eq!(divide(u128::from(u64::MAX), 3), 6_148_914_691_236_517_205.0);
        assert_eq!(divide(1, 3), 1.0 / 3.0);
        assert_eq!(divide((1 << 53) + 1, 1), 9_007_199_254_740_992.0);
        assert_eq!(divide((1 << 54) + 3, 2), 9_007_199_254_740_994.0);
    }
}
