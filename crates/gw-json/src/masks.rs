//! Bit masks of the bytes that matter inside a JSON string, 64 bytes at a time.
//!
//! This is the only module with `unsafe`. Every load reads from a `&[u8; 64]` at offsets 0, 16, 32
//! and 48, and the instructions belong to the baseline of their architecture (NEON on aarch64,
//! SSE2 on x86-64), so neither bounds nor CPU features can be wrong. `scalar` is the definition
//! the vector versions are tested against.
#![allow(unsafe_code)]

/// Bit N describes byte N of the block.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Masks {
    /// Quotes, backslashes and bytes below 0x20.
    pub stop: u64,
    pub slash: u64,
    /// Bytes that may follow a backslash, `u` aside. Only computed when `slash` is not zero.
    pub simple: u64,
    /// The block holds a byte above 0x7f.
    pub wide: bool,
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
pub fn scalar(block: &[u8; 64]) -> Masks {
    let mut m = Masks::default();
    for (i, &c) in block.iter().enumerate() {
        let bit = 1u64 << i;
        if c == b'"' || c == b'\\' || c < 0x20 {
            m.stop |= bit;
        }
        if c == b'\\' {
            m.slash |= bit;
        }
        if matches!(c, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') {
            m.simple |= bit;
        }
        m.wide |= c >= 0x80;
    }
    if m.slash == 0 {
        m.simple = 0;
    }
    m
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
pub use scalar as masks;

#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub fn masks(block: &[u8; 64]) -> Masks {
    use std::arch::aarch64::*;
    /// A set bit in LOW[low nibble] & HIGH[high nibble] marks one of `" / \ b f n r t`.
    const LOW: [u8; 16] = [0, 0, 13, 0, 8, 0, 4, 0, 0, 0, 0, 0, 2, 0, 4, 1];
    const HIGH: [u8; 16] = [0, 0, 1, 0, 0, 2, 4, 8, 0, 0, 0, 0, 0, 0, 0, 0];
    const WEIGHTS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
    // SAFETY: NEON is part of the aarch64 baseline. All loads stay inside `block` or the tables.
    unsafe {
        let p = block.as_ptr();
        let v = [vld1q_u8(p), vld1q_u8(p.add(16)), vld1q_u8(p.add(32)), vld1q_u8(p.add(48))];
        let weights = vld1q_u8(WEIGHTS.as_ptr());
        // Four byte masks to eight bytes of bits, twice. The caller adds the last pair.
        let half = |m: [uint8x16_t; 4]| {
            let m = m.map(|x| vandq_u8(x, weights));
            vpaddq_u8(vpaddq_u8(m[0], m[1]), vpaddq_u8(m[2], m[3]))
        };
        let slash = v.map(|x| vceqq_u8(x, vdupq_n_u8(b'\\')));
        let mut stop = slash;
        for (s, x) in stop.iter_mut().zip(v) {
            let other = vorrq_u8(vceqq_u8(x, vdupq_n_u8(b'"')), vcltq_u8(x, vdupq_n_u8(0x20)));
            *s = vorrq_u8(*s, other);
        }
        let both = vreinterpretq_u64_u8(vpaddq_u8(half(stop), half(slash)));
        let slash = vgetq_lane_u64::<1>(both);
        let simple = if slash == 0 {
            0
        } else {
            let (low, high) = (vld1q_u8(LOW.as_ptr()), vld1q_u8(HIGH.as_ptr()));
            let m = half(v.map(|x| {
                let a = vqtbl1q_u8(low, vandq_u8(x, vdupq_n_u8(15)));
                vtstq_u8(a, vqtbl1q_u8(high, vshrq_n_u8::<4>(x)))
            }));
            vgetq_lane_u64::<0>(vreinterpretq_u64_u8(vpaddq_u8(m, m)))
        };
        let any = vorrq_u8(vorrq_u8(v[0], v[1]), vorrq_u8(v[2], v[3]));
        Masks { stop: vgetq_lane_u64::<0>(both), slash, simple, wide: vmaxvq_u8(any) >= 0x80 }
    }
}

/// The body of the SSE2 version. It is a macro so that a test on any machine can compile and run
/// the same source against plain Rust copies of the seven intrinsics.
#[cfg(any(test, target_arch = "x86_64"))]
macro_rules! sse2 {
    ($block:ident) => {{
        let p = $block.as_ptr();
        let v = [
            _mm_loadu_si128(p.cast()),
            _mm_loadu_si128(p.add(16).cast()),
            _mm_loadu_si128(p.add(32).cast()),
            _mm_loadu_si128(p.add(48).cast()),
        ];
        let is = |x: __m128i, c: u8| _mm_cmpeq_epi8(x, _mm_set1_epi8(c as i8));
        let bits = |m: [__m128i; 4]| {
            let m = m.map(|x| u64::from(_mm_movemask_epi8(x) as u32));
            m[0] | m[1] << 16 | m[2] << 32 | m[3] << 48
        };
        let slashes = v.map(|x| is(x, b'\\'));
        let mut stop = slashes;
        for (s, x) in stop.iter_mut().zip(v) {
            let control = _mm_cmpeq_epi8(_mm_min_epu8(x, _mm_set1_epi8(0x1f)), x);
            *s = _mm_or_si128(*s, _mm_or_si128(is(x, b'"'), control));
        }
        let slash = bits(slashes);
        let simple = if slash == 0 {
            0
        } else {
            bits(v.map(|x| {
                let a = _mm_or_si128(_mm_or_si128(is(x, b'"'), is(x, b'\\')), is(x, b'/'));
                let b = _mm_or_si128(_mm_or_si128(is(x, b'b'), is(x, b'f')), is(x, b'n'));
                _mm_or_si128(_mm_or_si128(a, b), _mm_or_si128(is(x, b'r'), is(x, b't')))
            }))
        };
        // The top bit of each byte is what movemask reads.
        Masks { stop: bits(stop), slash, simple, wide: bits(v) != 0 }
    }};
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub fn masks(block: &[u8; 64]) -> Masks {
    use std::arch::x86_64::*;
    // SAFETY: SSE2 is part of the x86-64 baseline. All loads stay inside `block`.
    unsafe { sse2!(block) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plain copies of the SSE2 intrinsics, with their real signatures.
    #[allow(non_camel_case_types)]
    mod plain {
        use super::*;
        #[derive(Clone, Copy)]
        pub struct __m128i(pub [u8; 16]);
        fn zip(a: __m128i, b: __m128i, f: impl Fn(u8, u8) -> u8) -> __m128i {
            __m128i(std::array::from_fn(|i| f(a.0[i], b.0[i])))
        }
        unsafe fn _mm_loadu_si128(p: *const __m128i) -> __m128i {
            unsafe { p.read_unaligned() }
        }
        fn _mm_set1_epi8(c: i8) -> __m128i {
            __m128i([c as u8; 16])
        }
        fn _mm_cmpeq_epi8(a: __m128i, b: __m128i) -> __m128i {
            zip(a, b, |x, y| if x == y { 255 } else { 0 })
        }
        fn _mm_min_epu8(a: __m128i, b: __m128i) -> __m128i {
            zip(a, b, u8::min)
        }
        fn _mm_or_si128(a: __m128i, b: __m128i) -> __m128i {
            zip(a, b, |x, y| x | y)
        }
        fn _mm_movemask_epi8(a: __m128i) -> i32 {
            a.0.iter().enumerate().fold(0, |m, (i, x)| m | i32::from(x >> 7) << i)
        }
        pub fn masks(block: &[u8; 64]) -> Masks {
            // SAFETY: all loads stay inside `block`.
            unsafe { sse2!(block) }
        }
    }

    #[test]
    fn vectors_match_the_definition() {
        let mut block = [b'a'; 64];
        let mut check = |i: usize, c: u8| {
            block[i] = c;
            assert_eq!(masks(&block), scalar(&block), "{i} {c}");
            assert_eq!(plain::masks(&block), scalar(&block), "{i} {c}");
        };
        // Every byte in every lane, with and without a backslash elsewhere.
        for i in 0..64 {
            for c in 0..=255 {
                check(i, c);
                check((i + 7) % 64, b'\\');
                check((i + 7) % 64, b'x');
            }
            check(i, b'a');
        }
        let mut x = 88172645463325252u64;
        for _ in 0..50_000 {
            for byte in &mut block {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let c = if x & 256 == 0 { b"\\\"/bfnrtu\n"[(x % 10) as usize] } else { x as u8 };
                *byte = c;
            }
            assert_eq!(masks(&block), scalar(&block));
            assert_eq!(plain::masks(&block), scalar(&block));
        }
    }
}
