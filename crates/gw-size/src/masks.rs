//! Where the interesting bytes of 64 are.
//!
//! This module holds the only `unsafe` of the crate, in two places: the call of a function that
//! needs NEON or SSE2, which belong to the baseline of their targets, and the view of 64 bytes as
//! four vectors. There are no pointers. Code in prompts has a line break or a quote every 40
//! bytes. Without the masks, that takes twice as long.
#![allow(unsafe_code)]

#[cfg(any(test, target_arch = "aarch64", target_arch = "x86_64"))]
use std::mem::transmute;

/// Bit N describes byte N.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct Masks {
    pub quote: u64,
    pub slash: u64,
    /// Controls, DEL and everything beyond ASCII.
    pub rare: u64,
    /// Bytes that make a short escape after a backslash: `" \ / b f n r t`.
    pub short: u64,
    pub solidus: u64,
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
pub(crate) fn plain_masks(block: &[u8; 64]) -> Masks {
    let mut masks = Masks::default();
    for (i, c) in block.iter().enumerate() {
        masks.quote |= u64::from(*c == b'"') << i;
        masks.slash |= u64::from(*c == b'\\') << i;
        masks.rare |= u64::from(*c < 0x20 || *c >= 0x7F) << i;
        let short = matches!(c, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't');
        masks.short |= u64::from(short) << i;
        masks.solidus |= u64::from(*c == b'/') << i;
    }
    masks
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
pub(crate) use plain_masks as masks;

#[inline]
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(crate) fn masks(block: &[u8; 64]) -> Masks {
    // SAFETY: NEON is part of the aarch64 baseline, SSE2 of the x86-64 one.
    unsafe { vector_masks(block) }
}

#[inline]
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
fn vector_masks(block: &[u8; 64]) -> Masks {
    use std::arch::aarch64::{
        uint8x16_t, vandq_u8, vceqq_u8, vcgeq_u8, vcltq_u8, vdupq_n_u8, vdupq_n_u64,
        vgetq_lane_u64, vorrq_u8, vpaddq_u8, vqtbl1q_u8, vreinterpretq_u8_u64,
        vreinterpretq_u64_u8, vshrq_n_u8, vtstq_u8,
    };
    /// A common bit in LOW[low half] and HIGH[high half] marks a short escape.
    const LOW: [u8; 16] = [0, 0, 13, 0, 8, 0, 4, 0, 0, 0, 0, 0, 2, 0, 4, 1];
    const HIGH: [u8; 16] = [0, 0, 1, 0, 0, 2, 4, 8, 0, 0, 0, 0, 0, 0, 0, 0];
    // SAFETY: the types are 64 or 16 plain bytes, and every bit pattern is valid in all of them.
    let (v, low, high) = unsafe {
        (
            transmute::<[u8; 64], [uint8x16_t; 4]>(*block),
            transmute::<[u8; 16], uint8x16_t>(LOW),
            transmute::<[u8; 16], uint8x16_t>(HIGH),
        )
    };
    let weights = vreinterpretq_u8_u64(vdupq_n_u64(0x8040_2010_0804_0201));
    let half = |m: [uint8x16_t; 4]| {
        let [a, b, c, d] = m.map(|x| vandq_u8(x, weights));
        vpaddq_u8(vpaddq_u8(a, b), vpaddq_u8(c, d))
    };
    let bits = |a, b| {
        let both = vreinterpretq_u64_u8(vpaddq_u8(a, b));
        (vgetq_lane_u64::<0>(both), vgetq_lane_u64::<1>(both))
    };
    let is = |c| half(v.map(|x| vceqq_u8(x, vdupq_n_u8(c))));
    let rare =
        half(v.map(|x| vorrq_u8(vcltq_u8(x, vdupq_n_u8(0x20)), vcgeq_u8(x, vdupq_n_u8(0x7F)))));
    let short = half(v.map(|x| {
        let low = vqtbl1q_u8(low, vandq_u8(x, vdupq_n_u8(15)));
        vtstq_u8(low, vqtbl1q_u8(high, vshrq_n_u8::<4>(x)))
    }));
    let solidus = is(b'/');
    let ((quote, slash), (rare, short)) = (bits(is(b'"'), is(b'\\')), bits(rare, short));
    Masks { quote, slash, rare, short, solidus: bits(solidus, solidus).0 }
}

/// The body of the SSE2 version. It is a macro so that the tests on any machine compile the same
/// source against plain Rust copies of its five intrinsics.
#[cfg(any(test, target_arch = "x86_64"))]
macro_rules! sse2 {
    ($block:expr) => {{
        // SAFETY: both types are 64 plain bytes, and every bit pattern is valid in either.
        let v = unsafe { transmute::<[u8; 64], [__m128i; 4]>(*$block) };
        let bits = |m: [__m128i; 4]| {
            let [a, b, c, d] = m.map(|x| u64::from(_mm_movemask_epi8(x).cast_unsigned()));
            a | b << 16 | c << 32 | d << 48
        };
        let is = |x: __m128i, c: u8| _mm_cmpeq_epi8(x, _mm_set1_epi8(c.cast_signed()));
        let each = |c: u8| bits(v.map(|x| is(x, c)));
        let (quote, slash, solidus) = (each(b'"'), each(b'\\'), each(b'/'));
        // Signed: bytes from 0x80 are below zero.
        let low = |x| _mm_cmplt_epi8(x, _mm_set1_epi8(0x20));
        Masks {
            quote,
            slash,
            rare: bits(v.map(|x| _mm_or_si128(low(x), is(x, 0x7F)))),
            short: quote | slash | solidus | b"bfnrt".iter().fold(0, |all, c| all | each(*c)),
            solidus,
        }
    }};
}

#[inline]
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn vector_masks(block: &[u8; 64]) -> Masks {
    use std::arch::x86_64::{
        __m128i, _mm_cmpeq_epi8, _mm_cmplt_epi8, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
    };
    sse2!(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SSE2 intrinsics by their definition, with their real signatures.
    #[allow(non_camel_case_types)]
    mod plain {
        use super::*;
        #[derive(Clone, Copy)]
        #[repr(transparent)]
        struct __m128i([u8; 16]);

        fn zip(a: __m128i, b: __m128i, f: impl Fn(u8, u8) -> u8) -> __m128i {
            __m128i(std::array::from_fn(|i| f(a.0[i], b.0[i])))
        }
        fn _mm_set1_epi8(c: i8) -> __m128i {
            __m128i([c.cast_unsigned(); 16])
        }
        fn _mm_cmpeq_epi8(a: __m128i, b: __m128i) -> __m128i {
            zip(a, b, |x, y| if x == y { 255 } else { 0 })
        }
        fn _mm_cmplt_epi8(a: __m128i, b: __m128i) -> __m128i {
            zip(a, b, |x, y| if x.cast_signed() < y.cast_signed() { 255 } else { 0 })
        }
        fn _mm_or_si128(a: __m128i, b: __m128i) -> __m128i {
            zip(a, b, |x, y| x | y)
        }
        fn _mm_movemask_epi8(a: __m128i) -> i32 {
            a.0.iter().enumerate().fold(0, |m, (i, x)| m | i32::from(x >> 7) << i)
        }
        pub fn masks(block: &[u8; 64]) -> Masks {
            sse2!(block)
        }
    }

    #[test]
    fn vectors_agree_with_the_definition() {
        let mut block = [b'a'; 64];
        for i in 0..64 {
            for c in 0..=255 {
                block[i] = c;
                block[(i * 7 + 3) % 64] = c.wrapping_mul(31);
                assert_eq!(masks(&block), plain_masks(&block), "{block:?}");
                assert_eq!(plain::masks(&block), plain_masks(&block), "{block:?}");
            }
        }
    }
}
