//! gzip and deflate with a limit on every output, so a small reply can't expand freely.

use bytes::{Buf, Bytes};
use flate2::{Crc, Decompress, FlushDecompress, Status};

const MAX_HEADER: usize = 64 * 1024;
/// Largest output of one step.
pub(crate) const STEP: usize = 64 * 1024;

#[derive(PartialEq)]
enum State {
    Header,
    Data,
    Trailer,
    Done,
}

pub(crate) struct Inflater {
    gzip: bool,
    state: State,
    held: Vec<u8>,
    z: Decompress,
    crc: Crc,
    /// The last output was full, so there can be more without new input.
    more: bool,
}

impl Inflater {
    /// `Ok(None)` for a plain body, `Err` for an unknown encoding.
    pub fn for_encoding(encoding: &str) -> Result<Option<Self>, &'static str> {
        let gzip = match &*encoding.trim().to_ascii_lowercase() {
            "" | "identity" => return Ok(None),
            "gzip" | "x-gzip" => true,
            "deflate" => false,
            _ => return Err("Unsupported content encoding"),
        };
        let (state, z) = (State::Header, Decompress::new(false));
        Ok(Some(Self { gzip, state, held: Vec::new(), z, crc: Crc::new(), more: false }))
    }

    /// The compressed data ended properly. An empty body also counts.
    pub fn finished(&self) -> bool {
        self.state == State::Done || self.state == State::Header && self.held.is_empty()
    }

    /// Decode up to [`STEP`] bytes. An empty result means that more input is needed.
    pub fn step(&mut self, input: &mut Bytes) -> Result<Vec<u8>, &'static str> {
        if self.state == State::Header && !input.is_empty() {
            self.held.extend_from_slice(input);
            input.clear();
            let start = if self.gzip {
                gzip_header(&self.held)?
            } else {
                // Some providers send raw deflate data without the zlib wrapper.
                (self.held.len() >= 2).then(|| {
                    let word = u16::from_be_bytes([self.held[0], self.held[1]]);
                    self.z = Decompress::new(self.held[0] & 15 == 8 && word.is_multiple_of(31));
                    0
                })
            };
            match start {
                Some(start) => {
                    *input = Bytes::from(std::mem::take(&mut self.held)).slice(start..);
                    self.state = State::Data;
                }
                None if self.held.len() > MAX_HEADER => return Err("Compressed header too large"),
                None => {}
            }
        }
        let mut out = Vec::new();
        while self.state == State::Data && (self.more || !input.is_empty()) && out.is_empty() {
            out.reserve_exact(input.len().saturating_mul(4).clamp(1024, STEP));
            let before = self.z.total_in();
            let status = self.z.decompress_vec(input, &mut out, FlushDecompress::None);
            let status = status.map_err(|_| "Invalid compressed data")?;
            let used = (self.z.total_in() - before) as usize;
            input.advance(used);
            self.more = out.len() == out.capacity();
            if self.gzip {
                self.crc.update(&out);
            }
            if status == Status::StreamEnd {
                self.more = false;
                self.state = if self.gzip { State::Trailer } else { State::Done };
            } else if used == 0 && out.is_empty() {
                break;
            }
        }
        if self.state == State::Trailer {
            let n = input.len().min(8 - self.held.len());
            self.held.extend_from_slice(&input.split_to(n));
            if self.held.len() == 8 {
                let expected =
                    [self.crc.sum().to_le_bytes(), self.crc.amount().to_le_bytes()].concat();
                if self.held != expected {
                    return Err("Compressed data failed its checksum");
                }
                self.state = State::Done;
            }
        }
        if self.state == State::Done && !input.is_empty() {
            return Err("Data after the end of the compressed body");
        }
        Ok(out)
    }
}

/// Length of a gzip header, or `None` if it isn't complete.
fn gzip_header(data: &[u8]) -> Result<Option<usize>, &'static str> {
    let magic = [0x1f, 0x8b, 8];
    if data.iter().zip(magic).any(|(a, b)| *a != b)
        || data.get(3).is_some_and(|flags| flags & 0xe0 != 0)
    {
        return Err("Invalid gzip header");
    }
    let parse = || {
        let flags = *data.get(3)?;
        let mut at = 10;
        if flags & 4 != 0 {
            at += 2 + usize::from(u16::from_le_bytes([*data.get(at)?, *data.get(at + 1)?]));
        }
        for text in [8, 16] {
            if flags & text != 0 {
                at += 1 + data.get(at..)?.iter().position(|b| *b == 0)?;
            }
        }
        if flags & 2 != 0 {
            at += 2;
        }
        (at <= data.len()).then_some(at)
    };
    Ok(parse())
}

/// Decode a complete body. `None` if it is damaged, incomplete or longer than `limit`.
pub(crate) fn decode_all(body: Vec<u8>, encoding: &str, limit: usize) -> Option<Vec<u8>> {
    let Some(mut inflater) = Inflater::for_encoding(encoding).ok()? else {
        return (body.len() <= limit).then_some(body);
    };
    let (mut input, mut all) = (Bytes::from(body), Vec::new());
    loop {
        let out = inflater.step(&mut input).ok()?;
        if out.is_empty() {
            // Python treats an empty compressed diagnostic as damaged.
            return (inflater.state == State::Done).then_some(all);
        }
        all.extend_from_slice(&out);
        if all.len() > limit {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, GzBuilder, write};
    use std::io::Write as _;

    fn samples(text: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
        let level = Compression::default();
        let mut gz =
            GzBuilder::new().filename("a").comment("b").extra(vec![1, 2, 3]).write(vec![], level);
        let mut zlib = write::ZlibEncoder::new(vec![], level);
        let mut raw = write::DeflateEncoder::new(vec![], level);
        gz.write_all(text).unwrap();
        zlib.write_all(text).unwrap();
        raw.write_all(text).unwrap();
        vec![
            ("gzip", gz.finish().unwrap()),
            ("deflate", zlib.finish().unwrap()),
            ("deflate", raw.finish().unwrap()),
        ]
    }

    fn pump(encoding: &str, pieces: &[&[u8]]) -> Result<(Vec<u8>, bool), &'static str> {
        let mut inflater = Inflater::for_encoding(encoding).unwrap().unwrap();
        let mut all = vec![];
        for piece in pieces {
            let mut input = Bytes::copy_from_slice(piece);
            loop {
                let out = inflater.step(&mut input)?;
                assert!(out.len() <= STEP);
                if out.is_empty() {
                    break;
                }
                all.extend(out);
            }
        }
        Ok((all, inflater.finished()))
    }

    #[test]
    fn every_split_and_every_cut() {
        let text = b"data: {\"a\":1}\n\ndata: {\"a\":2}\n\n".repeat(4);
        for (encoding, packed) in samples(&text) {
            for cut in 0..=packed.len() {
                let whole = pump(encoding, &[&packed[..cut], &packed[cut..]]);
                assert_eq!(whole, Ok((text.clone(), true)), "{encoding} {cut}");
                if cut > 0 && cut < packed.len() {
                    assert!(!pump(encoding, &[&packed[..cut]]).unwrap().1, "{encoding} {cut}");
                    assert_eq!(decode_all(packed[..cut].to_vec(), encoding, 1 << 20), None);
                }
            }
            assert_eq!(decode_all(packed.clone(), encoding, text.len()), Some(text.clone()));
            assert_eq!(decode_all(packed.clone(), encoding, text.len() - 1), None);
            assert!(pump(encoding, &[&packed, b"x"]).is_err());
        }
    }

    #[test]
    fn damage_is_found_and_bombs_are_bounded() {
        let (_, mut packed) = samples(b"hello").remove(0);
        let at = packed.len() - 8;
        packed[at] ^= 1;
        assert!(pump("gzip", &[&packed]).is_err());
        assert!(pump("gzip", &[b"{}"]).is_err());
        let bomb = samples(&vec![0; 8 << 20]);
        for (encoding, packed) in bomb {
            assert_eq!(decode_all(packed.clone(), encoding, 64 << 10), None);
            assert_eq!(pump(encoding, &[&packed]).unwrap().0.len(), 8 << 20);
        }
        assert!(
            Inflater::for_encoding("br").is_err() && Inflater::for_encoding("gzip, gzip").is_err()
        );
    }
}
