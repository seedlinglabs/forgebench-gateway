//! Lengths from container headers.
//!
//! A port of the duration paths of tinytag 2.3.2, without its tag parsing. Any error that would
//! make the Python library raise ends the search, because the gateway then ignores the header.
//!
//! tinytag is MIT licensed, Copyright (c) 2014-2026 Tom Wallroth, Mat (mathiascode), et al.
//! `NOTICE.md` holds the licence text.

use super::divide;
use std::collections::HashMap;

/// A read position, with the limits of Python's `BytesIO`.
#[derive(Clone)]
struct Reader<'a> {
    data: &'a [u8],
    at: i64,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn rest(&self) -> &'a [u8] {
        usize::try_from(self.at).ok().and_then(|at| self.data.get(at..)).unwrap_or_default()
    }

    /// Up to `count` bytes. All of them for a negative count.
    fn read(&mut self, count: i128) -> Option<&'a [u8]> {
        let count = i64::try_from(count).ok()?;
        let rest = self.rest();
        let out = usize::try_from(count).ok().and_then(|n| rest.get(..n)).unwrap_or(rest);
        self.at += i64::try_from(out.len()).ok()?;
        Some(out)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.read(N as i128)?.try_into().ok()
    }

    fn skip(&mut self, count: i128) -> Option<i64> {
        self.at = self.at.checked_add(i64::try_from(count).ok()?)?.max(0);
        Some(self.at)
    }

    fn seek(&mut self, at: i64) {
        self.at = at;
    }
}

fn at<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..)?.first_chunk().copied()
}
fn u32_be(data: &[u8], offset: usize) -> Option<u32> {
    at(data, offset).map(u32::from_be_bytes)
}
fn u32_le(data: &[u8], offset: usize) -> Option<u32> {
    at(data, offset).map(u32::from_le_bytes)
}
fn i32_le(data: &[u8], offset: usize) -> Option<i32> {
    at(data, offset).map(i32::from_le_bytes)
}
fn u16_le(data: &[u8], offset: usize) -> Option<u16> {
    at(data, offset).map(u16::from_le_bytes)
}
fn at_from<const N: usize>(data: &[u8], magic: &[u8; N]) -> Option<usize> {
    data.windows(N).position(|w| w == magic)
}

/// The fields that decide a length. The first value of each stays, unless a parser sets it itself.
#[derive(Default)]
struct Tag {
    seconds: Option<f64>,
    sample_rate: Option<u32>,
}

impl Tag {
    fn update(&mut self, other: &Self) {
        self.seconds = self.seconds.or(other.seconds);
        self.sample_rate = self.sample_rate.or(other.sample_rate);
    }
}

#[derive(Clone, Copy)]
enum Format {
    Id3,
    Mpeg,
    Flac,
    Mp4,
    Ogg,
    Wave,
    Aiff,
}

fn by_name(name: &str) -> Option<Format> {
    let name = name.as_bytes();
    let ends = |list: &[&str]| {
        list.iter().any(|ext| {
            name.len() >= ext.len()
                && name
                    .get(name.len() - ext.len()..)
                    .is_some_and(|end| end.eq_ignore_ascii_case(ext.as_bytes()))
        })
    };
    if ends(&[".mp1", ".mp2", ".mp3", ".flac"]) {
        Some(Format::Id3)
    } else if ends(&[".oga", ".ogv", ".ogg", ".opus", ".spx"]) {
        Some(Format::Ogg)
    } else if ends(&[".wav"]) {
        Some(Format::Wave)
    } else if ends(&[".m4b", ".m4a", ".m4r", ".m4v", ".mp4", ".aax", ".aaxc"]) {
        Some(Format::Mp4)
    } else if ends(&[".aiff", ".aifc", ".aif", ".afc"]) {
        Some(Format::Aiff)
    } else {
        None
    }
}

fn by_magic(data: &[u8]) -> Option<Format> {
    if data.starts_with(b"ID3") {
        Some(Format::Id3)
    } else if matches!(data, [0xFF, second, ..] if second & 0xE0 == 0xE0) {
        Some(if has_id3v1(data) { Format::Id3 } else { Format::Mpeg })
    } else if data.starts_with(b"fLaC") {
        Some(Format::Flac)
    } else if data.get(4..8) == Some(b"ftyp") {
        Some(Format::Mp4)
    } else if data.starts_with(b"OggS") {
        Some(Format::Ogg)
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WAVE") {
        Some(Format::Wave)
    } else {
        // No caller gets here with an AIFF or ASF signature.
        None
    }
}

/// An ID3v1 tag fills the last 128 bytes.
fn has_id3v1(data: &[u8]) -> bool {
    data.len().checked_sub(128).and_then(|at| data.get(at..)).is_some_and(|t| t.starts_with(b"TAG"))
}

/// Seconds the header claims, or `None`. Never zero, negative or NaN.
///
/// The data must have passed [`looks_like_audio`](super::looks_like_audio). That rules out ASF
/// files, so a name that ends in `.wma` never leads anywhere.
pub(super) fn duration(data: &[u8], filename: Option<&str>) -> Option<f64> {
    let name = filename.unwrap_or_default();
    let asf = [".wma", ".wmv", ".asf"].iter().any(|ext| {
        name.len() >= ext.len()
            && name
                .as_bytes()
                .get(name.len() - ext.len()..)
                .is_some_and(|end| end.eq_ignore_ascii_case(ext.as_bytes()))
    });
    if asf {
        return None;
    }
    let mut reader = Reader::new(data);
    let tag = match by_name(name).or_else(|| by_magic(data))? {
        Format::Id3 => id3(&mut reader, name)?,
        Format::Mpeg => mpeg(&mut reader, 0)?,
        Format::Flac => flac(&mut reader)?,
        Format::Mp4 => mp4(&mut reader)?,
        Format::Ogg => ogg(&mut reader)?,
        Format::Wave => wave(&mut reader)?,
        Format::Aiff => aiff(&mut reader)?,
    };
    tag.seconds.filter(|s| *s > 0.0)
}

/// Skip an ID3v2 tag, then read FLAC or MPEG frames.
fn id3(r: &mut Reader<'_>, name: &str) -> Option<Tag> {
    let mut audio = 0;
    if let [b'I', b'D', b'3', _, _, _, a, b, c, d] = *r.read(10)? {
        // Python doesn't mask the top bits either.
        let size = i64::from(a) << 21 | i64::from(b) << 14 | i64::from(c) << 7 | i64::from(d);
        if size > 0 {
            audio = 10 + size;
        }
    }
    r.seek(audio);
    // The library compares this ending with its case.
    let is_flac = r.read(4)? == b"fLaC" || name.ends_with(".flac");
    r.seek(audio);
    if is_flac {
        return flac(r);
    }
    mpeg(r, if has_id3v1(r.data) { 128 } else { 0 })
}

const SAMPLE_RATES: [[u32; 3]; 4] =
    [[11025, 12000, 8000], [0, 0, 0], [22050, 24000, 16000], [44100, 48000, 32000]];
const V1L1: [u32; 16] = [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0];
const V1L2: [u32; 16] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0];
const V1L3: [u32; 16] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0];
const V2L1: [u32; 16] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256, 0];
const V2L2: [u32; 16] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0];

/// One valid frame header.
struct Frame {
    /// Version and layer. All frames of a file share them.
    id: u8,
    kbps: u32,
    sample_rate: u32,
    samples: u32,
    length: u32,
}

fn frame([sync, id, rates, _]: [u8; 4], first: Option<u8>) -> Option<Frame> {
    let (version, layer) = (id >> 3 & 3, id >> 1 & 3);
    let (bitrate, rate, padding) = (rates >> 4, rates >> 2 & 3, rates >> 1 & 1);
    let id_bits = id >> 1 & 15;
    if sync != 0xFF
        || id & 0xE0 != 0xE0
        || first.is_some_and(|f| f != id_bits)
        || matches!(bitrate, 0 | 15)
        || rate == 3
        || layer == 0
        || version == 1
    {
        return None;
    }
    // Layers count down: 3 is Layer I.
    let table = match (version, layer) {
        (3, 1) => &V1L3,
        (3, 2) => &V1L2,
        (3, _) => &V1L1,
        (_, 3) => &V2L1,
        _ => &V2L2,
    };
    let samples = match (version, layer) {
        (_, 3) => 384,
        (3, _) | (_, 2) => 1152,
        _ => 576,
    };
    let slot = if layer == 3 { 4 } else { 1 };
    let kbps = *table.get(usize::from(bitrate))?;
    let sample_rate = *SAMPLE_RATES.get(usize::from(version))?.get(usize::from(rate))?;
    let length =
        ((samples / 8 / slot * 1000 * kbps).checked_div(sample_rate)? + u32::from(padding)) * slot;
    Some(Frame { id: id_bits, kbps, sample_rate, samples, length })
}

/// Read frames until the bit rate looks constant, for 30 seconds, or to the end.
fn mpeg(r: &mut Reader<'_>, end_padding: i64) -> Option<Tag> {
    let mut audio = r.at;
    let mut first = None;
    let (mut frames, mut bytes, mut samples) = (0u64, 0u64, 0u32);
    let mut most_frames = 0;
    let mut same_rate = true;
    let mut first_rate = 0;
    let mut sample_rate = None;
    while let Ok(header) = <[u8; 4]>::try_from(r.read(4)?) {
        let Some(f) = frame(header, first) else {
            let next = header.iter().skip(1).position(|b| *b == 0xFF).map_or(4, |i| i as i64 + 1);
            r.skip(i128::from(next) - 4)?;
            if frames == 0 {
                audio += next;
            }
            continue;
        };
        sample_rate = Some(f.sample_rate);
        samples = f.samples;
        if first.is_none() {
            first = Some(f.id);
            most_frames = u64::from(30 * f.sample_rate / f.samples);
        }
        if frames == 0 {
            // The first frame may say how many there are.
            let content = r.read(i128::from(f.length.min(50)))?;
            let (mut count, mut size) = (0, 0);
            if let Some(i) = at_from(content, b"Xing").or_else(|| at_from(content, b"Info")) {
                (count, size) = xing(content, i)?;
                size -= i64::from(f.length);
            } else if let Some(i) = at_from(content, b"VBRI") {
                size = i64::from(u32_be(content, i + 10)?);
                count = i64::from(u32_be(content, i + 14)?);
            }
            if count > 0 && size > 0 {
                let total = count.unsigned_abs() * u64::from(f.samples);
                let seconds = divide(u128::from(total), u64::from(f.sample_rate));
                return Some(Tag { seconds: Some(seconds), sample_rate });
            }
            r.seek(audio + 4);
        }
        frames += 1;
        bytes += u64::from(f.length);
        if frames == 1 {
            first_rate = f.kbps;
        }
        same_rate &= f.kbps == first_rate;
        if frames == most_frames || (frames == 5 && same_rate) {
            let stream = i64::try_from(r.data.len()).ok()? - audio - end_padding;
            let count = (stream as f64 / (bytes as f64 / frames as f64) + 0.5).trunc();
            let seconds = count * f64::from(samples) / f64::from(f.sample_rate);
            return Some(Tag { seconds: Some(seconds), sample_rate });
        }
        r.skip(i128::from(f.length) - 4)?;
    }
    let seconds =
        sample_rate.map(|rate| divide(u128::from(frames) * u128::from(samples), u64::from(rate)));
    Some(Tag { seconds, sample_rate })
}

fn xing(content: &[u8], start: usize) -> Option<(i64, i64)> {
    let flags = u32_be(content, start + 4)?;
    let mut next = start + 8;
    let mut field = |bit: u32| {
        if flags & bit == 0 {
            return Some(0);
        }
        let value = u32_be(content, next)?.cast_signed();
        next += 4;
        Some(i64::from(value))
    };
    Some((field(1)?, field(2)?))
}

fn flac(r: &mut Reader<'_>) -> Option<Tag> {
    if r.read(4)? != b"fLaC" {
        return None;
    }
    let mut tag = Tag::default();
    let mut found = false;
    while let Ok([kind, a, b, c]) = <[u8; 4]>::try_from(r.read(4)?) {
        let size = i128::from(u32::from_be_bytes([0, a, b, c]));
        match kind & 0x7F {
            0 if !found => {
                found = true;
                let info = u64::from_be_bytes(at(r.read(size)?, 10)?);
                let rate = (info >> 44) as u32;
                if rate > 0 {
                    tag.sample_rate = Some(rate);
                    tag.seconds = Some(divide(u128::from(info & 0xF_FFFF_FFFF), u64::from(rate)));
                }
            }
            // Comments and pictures can carry wrong block sizes. Follow their own lengths.
            4 => {
                let vendor = u32::from_le_bytes(r.array()?);
                r.skip(i128::from(vendor))?;
                for _ in 0..u32::from_le_bytes(r.array()?) {
                    let length = u32::from_le_bytes(r.array()?);
                    r.skip(i128::from(length))?;
                }
            }
            6 => {
                let [_, _, _, _, mime @ ..] = r.array::<8>()?;
                r.skip(i128::from(u32::from_be_bytes(mime)))?;
                let description = u32::from_be_bytes(r.array()?);
                r.skip(i128::from(description))?;
                r.skip(16)?;
                let picture = u32::from_be_bytes(r.array()?);
                r.skip(i128::from(picture))?;
            }
            _ => {
                r.skip(size)?;
            }
        }
        if kind & 0x80 != 0 {
            break;
        }
    }
    Some(tag)
}

fn wave(r: &mut Reader<'_>) -> Option<Tag> {
    let header = r.read(12)?;
    if !header.starts_with(b"RIFF") || header.get(8..) != Some(b"WAVE") {
        return None;
    }
    let (mut rate, mut align, mut audio, mut samples) = (0u32, 0u16, 0u32, 0u32);
    let mut lossless = false;
    while let Ok([a, b, c, d, size @ ..]) = <[u8; 8]>::try_from(r.read(8)?) {
        let size = u32::from_le_bytes(size);
        // Chunks are padded to an even size.
        let padded = i128::from(size) + i128::from(size % 2);
        match &[a, b, c, d] {
            b"fmt " => {
                let chunk = r.read(padded)?;
                let mut format = u16_le(chunk, 0)?;
                let samples_per_second = u32_le(chunk, 4)?;
                align = u16_le(chunk, 12)?;
                u16_le(chunk, 14)?;
                if format == 0xFFFE {
                    format = u16_le(chunk, 24)?;
                }
                if samples_per_second > 0 {
                    rate = samples_per_second;
                }
                if format != 0 {
                    lossless = matches!(format, 1 | 3 | 0x163 | 0x8AE | 0x1971 | 0xF1AC);
                }
            }
            b"data" => {
                audio = size;
                r.skip(padded)?;
            }
            b"fact" => samples = u32_le(r.read(padded)?, 0)?,
            _ => {
                r.skip(padded)?;
            }
        }
    }
    let seconds = if rate == 0 {
        None
    } else if !lossless {
        let samples = if audio == 0 { 0 } else { samples };
        Some(f64::from(samples) / f64::from(rate))
    } else if align > 0 {
        Some(divide(u128::from(audio), u64::from(align) * u64::from(rate)))
    } else {
        None
    };
    Some(Tag { seconds, sample_rate: Some(rate).filter(|r| *r > 0) })
}

/// Only reachable with a name that ends in `.aiff` and data that also looks like an MP4.
fn aiff(r: &mut Reader<'_>) -> Option<Tag> {
    let header = r.read(12)?;
    if !header.starts_with(b"FORM") || !matches!(header.get(8..), Some(b"AIFC" | b"AIFF")) {
        return None;
    }
    while let Ok([a, b, c, d, size @ ..]) = <[u8; 8]>::try_from(r.read(8)?) {
        let size = u32::from_be_bytes(size);
        let padded = i128::from(size) + i128::from(size % 2);
        if &[a, b, c, d] != b"COMM" {
            r.skip(padded)?;
            continue;
        }
        let chunk = r.read(padded)?;
        let frames = u32_be(chunk, 2)?;
        at::<2>(chunk, 6)?;
        let exponent = i32::from(u16::from_be_bytes(at(chunk, 8)?)) - 0x3FFF - 63;
        let mantissa = u64::from_be_bytes(at(chunk, 10)?);
        let rate = match u32::try_from(exponent) {
            Err(_) => (mantissa as f64 * 2f64.powi(exponent)) as u64,
            // At 2^64 Hz or more, the length rounds to zero or Python fails to compute it. Both
            // mean that the header says nothing.
            Ok(shift @ 0..64) => u64::try_from(u128::from(mantissa) << shift).unwrap_or(0),
            Ok(_) => 0,
        };
        let seconds = (rate > 0).then(|| divide(u128::from(frames), rate));
        return Some(Tag { seconds, sample_rate: None });
    }
    Some(Tag::default())
}

/// The atoms that lead to a length or that can fail on the way.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Atom {
    Root,
    Movie,
    Track,
    Media,
    MediaInfo,
    SampleTable,
    SampleDescriptions,
    MovieHeader,
    Mp4a,
    Alac,
    Skipped,
}

impl Atom {
    fn child(self, name: [u8; 4]) -> Self {
        match (self, &name) {
            (Self::Root, b"moov") => Self::Movie,
            (Self::Movie, b"mvhd") => Self::MovieHeader,
            (Self::Movie, b"trak") => Self::Track,
            (Self::Track, b"mdia") => Self::Media,
            (Self::Media, b"minf") => Self::MediaInfo,
            (Self::MediaInfo, b"stbl") => Self::SampleTable,
            (Self::SampleTable, b"stsd") => Self::SampleDescriptions,
            (Self::SampleDescriptions, b"mp4a") => Self::Mp4a,
            (Self::SampleDescriptions, b"alac") => Self::Alac,
            _ => Self::Skipped,
        }
    }
}

/// Name, header size and content size. The name is missing at the end of the file, the size if it
/// is smaller than the header.
type AtomHeader = (Option<[u8; 4]>, i128, Option<i128>);

fn atom_header(r: &mut Reader<'_>) -> Option<AtomHeader> {
    let header = r.read(8)?;
    let Ok([a, b, c, d, name @ ..]) = <[u8; 8]>::try_from(header) else {
        return Some((None, header.len() as i128, None));
    };
    let mut size = i128::from(u32::from_be_bytes([a, b, c, d]));
    let mut header = 8;
    if size == 1 {
        let long = r.read(8)?;
        header += long.len() as i128;
        if let Ok(long) = long.try_into() {
            size = i128::from(u64::from_be_bytes(long));
        }
    }
    Some((Some(name), header, (size >= header).then_some(size - header)))
}

fn mp4(r: &mut Reader<'_>) -> Option<Tag> {
    let mut tag = Tag::default();
    let first = atom_header(r)?;
    if !first.0?.is_ascii() {
        return None;
    }
    atoms(r, Atom::Root, first, 0, None, &mut tag)?;
    Some(tag)
}

/// Walk siblings. The recursion is as deep as [`Atom::child`], which is six.
fn atoms(
    r: &mut Reader<'_>,
    parent: Atom,
    first: AtomHeader,
    start: i128,
    stop: Option<i128>,
    tag: &mut Tag,
) -> Option<i128> {
    let mut at = start;
    let mut next = first;
    while let (Some(name), header, Some(mut size)) = next {
        at += header;
        if size >= 4 {
            // These start with a version, and one also with flags.
            for _ in 0..(if &name == b"stsd" { 2 } else { usize::from(&name == b"meta") }) {
                at = i128::from(r.skip(4)?);
                size -= 4;
            }
        }
        match parent.child(name) {
            Atom::Skipped | Atom::Root => at = i128::from(r.skip(size)?),
            atom @ (Atom::MovieHeader | Atom::Mp4a | Atom::Alac) => {
                let data = r.read(size)?;
                at += data.len() as i128;
                match atom {
                    Atom::MovieHeader => {
                        tag.seconds = tag.seconds.or(movie_header(data)?);
                    }
                    Atom::Mp4a => check_mp4a(data)?,
                    _ => {
                        data.get(49)?;
                        data.get(56..64)?;
                    }
                }
            }
            atom => {
                let first = atom_header(r)?;
                at = atoms(r, atom, first, at, Some(at + size), tag)?;
            }
        }
        if stop.is_some_and(|stop| stop != 0 && at >= stop) {
            return Some(at);
        }
        next = atom_header(r)?;
    }
    Some(at)
}

fn movie_header(data: &[u8]) -> Option<Option<f64>> {
    let (scale, length) = match data.first()? {
        0 => (u32_be(data, 12)?, u64::from(u32_be(data, 16)?)),
        1 => (u32_be(data, 20)?, u64::from_be_bytes(at(data, 24)?)),
        _ => return Some(None),
    };
    Some((scale > 0).then(|| divide(u128::from(length), u64::from(scale))))
}

/// Nothing in here changes the length, but where Python fails to read it, the whole header is
/// ignored.
fn check_mp4a(data: &[u8]) -> Option<()> {
    /// Up to four bytes with seven bits each.
    fn descriptor(data: &[u8], mut at: usize) -> Option<usize> {
        for _ in 0..4 {
            at += 1;
            if data.get(at - 1)? & 0x80 == 0 {
                break;
            }
        }
        Some(at)
    }
    data.get(22..26)?;
    let at = descriptor(data, 41)? + 4;
    let at = descriptor(data, at)?;
    data.get(at)?;
    data.get(at + 9..at + 13)?;
    if data.get(at + 13) == Some(&5) {
        let at = descriptor(data, at + 14)?;
        if data.get(at)? >> 3 == 31 {
            data.get(at + 1)?;
        }
    }
    Some(())
}

/// What the packets of an Ogg file have said so far.
#[derive(Default)]
struct Ogg {
    tag: Tag,
    preskip: u16,
    /// The stream whose positions count.
    serial: Option<u32>,
    skip_flac: bool,
    skip_speex: bool,
}

impl Ogg {
    fn packet(&mut self, packet: &[u8], serial: u32) -> Option<()> {
        if packet.starts_with(b"\x01vorbis") {
            let rate = i32_le(packet, 12)?;
            packet.get(20..24)?;
            self.rate(rate);
            self.serial = Some(serial);
        } else if packet.starts_with(b"\x03vorbis") || packet.starts_with(b"OpusTags") {
            // Comments only.
        } else if packet.starts_with(b"OpusHead") {
            self.preskip = u16_le(packet, 10)?;
            if packet.get(8)? & 0xF0 == 0 {
                self.tag.sample_rate = Some(48000);
            }
            self.serial = Some(serial);
        } else if packet.starts_with(b"\x7FFLAC") {
            let mut inner = Reader::new(packet);
            inner.seek(9);
            self.tag.update(&flac(&mut inner)?);
            self.skip_flac = true;
        } else if self.skip_flac {
            self.skip_flac = false;
        } else if packet.starts_with(b"Speex   ") {
            packet.get(48..56)?;
            self.rate(i32_le(packet, 36)?);
            self.serial = Some(serial);
            self.skip_speex = true;
        } else if self.skip_speex {
            self.skip_speex = false;
        }
        Some(())
    }

    fn rate(&mut self, rate: i32) {
        if let Ok(rate @ 1..) = u32::try_from(rate) {
            self.tag.sample_rate = Some(rate);
        }
    }
}

fn ogg(r: &mut Reader<'_>) -> Option<Tag> {
    let mut state = Ogg::default();
    let mut packets: HashMap<u32, Vec<u8>> = HashMap::new();
    let (mut position, mut last_position) = (0i64, 0i64);
    let mut first = true;
    while let Ok(page) = <[u8; 27]>::try_from(r.read(27)?) {
        if !page.starts_with(b"OggS\0") {
            if first {
                return None;
            }
            break; // garbage after a valid page
        }
        first = false;
        let ends = page[5] & 4 != 0;
        let granule = i64::from_le_bytes(at(&page, 6)?);
        let serial = u32_le(&page, 14)?;
        let packet = packets.entry(serial).or_default();
        if state.serial == Some(serial) {
            if ends {
                position = granule;
            } else {
                position = last_position;
                last_position = granule;
            }
        }
        let mut size = 0;
        for &segment in r.read(i128::from(page[26]))? {
            size += i128::from(segment);
            if segment < 255 {
                packet.extend_from_slice(r.read(size)?);
                state.packet(packet, serial)?;
                packet.clear();
                size = 0;
            }
        }
        if size > 0 {
            packet.extend_from_slice(r.read(size)?);
        }
    }
    if first {
        return None;
    }
    let mut tag = state.tag;
    if let (None, Some(rate @ 1..)) = (tag.seconds, tag.sample_rate) {
        let samples = i128::from(position) - i128::from(state.preskip);
        tag.seconds = Some(divide(u128::try_from(samples).unwrap_or(0), u64::from(rate)));
    }
    Some(tag)
}
