//! As `lanes.rs` and `lanes_scan.rs`, with two halves of 16 bytes: for processors without AVX2.

/// 16 bytes, and what the functions below need of them.
#[cfg(target_arch = "aarch64")]
mod sixteen {
    use std::arch::aarch64::*;

    pub type Half = uint8x16_t;

    #[inline(always)]
    pub fn half(bytes: [u8; 16]) -> Half {
        unsafe { vld1q_u8(bytes.as_ptr()) }
    }

    #[inline(always)]
    pub fn all(byte: u8) -> Half {
        unsafe { vdupq_n_u8(byte) }
    }

    #[inline(always)]
    pub fn and(a: Half, b: Half) -> Half {
        unsafe { vandq_u8(a, b) }
    }

    #[inline(always)]
    pub fn or(a: Half, b: Half) -> Half {
        unsafe { vorrq_u8(a, b) }
    }

    #[inline(always)]
    pub fn high_digits(a: Half) -> Half {
        unsafe { vshrq_n_u8(a, 4) }
    }

    /// The bytes of `table` at the low digit of each byte of `at`, or 0 where that byte has its high bit.
    #[inline(always)]
    pub fn look_up(table: Half, at: Half) -> Half {
        unsafe { vqtbl1q_u8(table, vandq_u8(at, vdupq_n_u8(0x8F))) }
    }

    #[inline(always)]
    pub fn equal(a: Half, b: Half) -> Half {
        unsafe { vceqq_u8(a, b) }
    }

    #[inline(always)]
    pub fn up_to(a: Half, b: Half) -> Half {
        unsafe { vcleq_u8(a, b) }
    }

    #[inline(always)]
    pub fn not_zero(a: Half) -> Half {
        unsafe { vtstq_u8(a, a) }
    }

    /// A bit for the high bit of each byte.
    #[inline(always)]
    pub fn high_bits(low: Half, high: Half) -> u32 {
        unsafe {
            let bits = vld1q_u8([1u8, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128].as_ptr());
            let one = |half| vandq_u8(vreinterpretq_u8_s8(vshrq_n_s8(vreinterpretq_s8_u8(half), 7)), bits);
            let pairs = vpaddq_u8(one(low), one(high));
            let fours = vpaddq_u8(pairs, pairs);
            vgetq_lane_u32(vreinterpretq_u32_u8(vpaddq_u8(fours, fours)), 0)
        }
    }

    #[inline(always)]
    pub fn equal_words(p: &[u32; 8], y: u32) -> u32 {
        unsafe {
            let (low, high) = (vld1q_u32(p.as_ptr()), vld1q_u32(p.as_ptr().add(4)));
            let y = vdupq_n_u32(y);
            let found = vcombine_u16(vmovn_u32(vceqq_u32(low, y)), vmovn_u32(vceqq_u32(high, y)));
            vaddvq_u16(vandq_u16(found, vld1q_u16([1u16, 2, 4, 8, 16, 32, 64, 128].as_ptr()))) as u32
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod sixteen {
    use std::arch::x86_64::*;

    pub type Half = __m128i;

    #[inline(always)]
    pub fn half(bytes: [u8; 16]) -> Half {
        unsafe { _mm_loadu_si128(bytes.as_ptr() as *const __m128i) }
    }

    #[inline(always)]
    pub fn all(byte: u8) -> Half {
        unsafe { _mm_set1_epi8(byte as i8) }
    }

    #[inline(always)]
    pub fn and(a: Half, b: Half) -> Half {
        unsafe { _mm_and_si128(a, b) }
    }

    #[inline(always)]
    pub fn or(a: Half, b: Half) -> Half {
        unsafe { _mm_or_si128(a, b) }
    }

    #[inline(always)]
    pub fn high_digits(a: Half) -> Half {
        unsafe { _mm_and_si128(_mm_srli_epi16(a, 4), _mm_set1_epi8(15)) }
    }

    /// The bytes of `table` at the low digit of each byte of `at`, or 0 where that byte has its high bit.
    #[inline(always)]
    pub fn look_up(table: Half, at: Half) -> Half {
        unsafe { _mm_shuffle_epi8(table, at) }
    }

    #[inline(always)]
    pub fn equal(a: Half, b: Half) -> Half {
        unsafe { _mm_cmpeq_epi8(a, b) }
    }

    #[inline(always)]
    pub fn up_to(a: Half, b: Half) -> Half {
        unsafe { _mm_cmpeq_epi8(_mm_min_epu8(a, b), a) }
    }

    #[inline(always)]
    pub fn not_zero(a: Half) -> Half {
        unsafe { _mm_xor_si128(_mm_cmpeq_epi8(a, _mm_setzero_si128()), _mm_set1_epi8(-1)) }
    }

    /// A bit for the high bit of each byte.
    #[inline(always)]
    pub fn high_bits(low: Half, high: Half) -> u32 {
        unsafe { _mm_movemask_epi8(low) as u32 | (_mm_movemask_epi8(high) as u32) << 16 }
    }

    #[inline(always)]
    pub fn equal_words(p: &[u32; 8], y: u32) -> u32 {
        unsafe {
            let y = _mm_set1_epi32(y as i32);
            let half = |p: *const u32| {
                _mm_movemask_ps(_mm_castsi128_ps(_mm_cmpeq_epi32(_mm_loadu_si128(p as *const __m128i), y))) as u32
            };
            half(p.as_ptr()) | half(p.as_ptr().add(4)) << 4
        }
    }
}

use sixteen::*;

/// The functions of `lanes.rs`.
pub mod plain {
    pub use super::sixteen::{Half, half};
    use super::*;

    #[inline(always)]
    pub fn classes(p: &[u8; 32], lo: &[u8; 32], hi: &[u8; 32], m: u8) -> u32 {
        let found = |i: usize| not_zero(and(kinds(at(p, 16 * i), lo, hi), all(m)));
        high_bits(found(0), found(1))
    }

    #[inline(always)]
    pub fn eq8(p: &[u32; 8], y: u32) -> u32 {
        equal_words(p, y)
    }

    #[inline(always)]
    pub fn equal_or_not_immediate(p: &[u32; 8], y: u32) -> u32 {
        let is_found = |&word: &u32| word == y || word < crate::word::FIRST_IMMEDIATE;
        p.iter().enumerate().map(|(i, word)| (is_found(word) as u32) << i).sum()
    }

    pub fn digits16(bytes: &[u8; 16]) -> [u8; 32] {
        std::array::from_fn(|i| b"0123456789abcdef"[(bytes[i / 2] >> if i % 2 == 0 { 4 } else { 0 } & 15) as usize])
    }

    #[inline(always)]
    pub fn quoted(bytes: &[u8; 32]) -> (u32, u32) {
        quoted_halves(at(bytes, 0), at(bytes, 16))
    }

    #[inline(always)]
    pub fn half_of_words([low, high]: [u64; 2]) -> Half {
        half((low as u128 | (high as u128) << 64).to_le_bytes())
    }

    #[inline(always)]
    pub fn quoted_halves(low: Half, high: Half) -> (u32, u32) {
        let special = |half| or(up_to(half, all(31)), or(equal(half, all(b'"')), equal(half, all(b'\\'))));
        (high_bits(special(low), special(high)), high_bits(low, high))
    }

    #[inline(always)]
    pub unsafe fn copy_lane(from: *const u8, to: *mut u8) {
        unsafe { (to as *mut [u8; 32]).write_unaligned((from as *const [u8; 32]).read_unaligned()) }
    }
}

/// The functions of `lanes_scan.rs`.
pub mod scan {
    use super::*;

    #[derive(Clone, Copy)]
    #[repr(align(32))]
    pub struct Tables(pub [u8; 32], pub [u8; 32]);

    impl Tables {
        pub const fn new(low: [u8; 32], high: [u8; 32]) -> Tables {
            Tables(low, high)
        }
    }

    #[inline(always)]
    pub fn classes(bytes: &[u8; 32], tables: &Tables, wanted: u8) -> u32 {
        plain::classes(bytes, &tables.0, &tables.1, wanted)
    }

    #[inline(always)]
    pub fn three_in_a_row(bytes: &[u8; 66], tables: &[Tables; 3]) -> u64 {
        let classes = |from: usize, k: usize| kinds(at(bytes, from + k), &tables[k].0, &tables[k].1);
        let found = |i: usize| not_zero(and(and(classes(16 * i, 0), classes(16 * i, 1)), classes(16 * i, 2)));
        high_bits(found(0), found(1)) as u64 | (high_bits(found(2), found(3)) as u64) << 32
    }

    #[inline(always)]
    pub fn two_classes(bytes: &[u8; 32], tables: &'static Tables, a: u8, b: u8) -> (u32, u32) {
        (classes(bytes, tables, a), classes(bytes, tables, b))
    }

    #[repr(align(32))]
    pub struct CodeTables {
        pub low: [u8; 32],
        pub high: [u8; 32],
        pub kinds: [u8; 32],
    }

    #[inline(always)]
    pub fn code_classes(bytes: &[u8; 32], tables: &'static CodeTables) -> (u32, u32, u32) {
        let found = |i: usize| super::kinds(at(bytes, 16 * i), &tables.low, &tables.high);
        let (low, high) = (found(0), found(1));
        let table = at(&tables.kinds, 0);
        let (a, b) = (look_up(table, low), look_up(table, high));
        let second = |half| equal(and(half, all(64)), all(64));
        (high_bits(a, b), high_bits(second(a), second(b)), high_bits(low, high))
    }

    #[inline(always)]
    pub fn one_of_three(bytes: &[u8; 32], wanted: &'static [[u8; 32]; 3]) -> u32 {
        let found = |i: usize| {
            let half = at(bytes, 16 * i);
            let is = |k: usize| equal(half, at(&wanted[k], 0));
            or(or(is(0), is(1)), is(2))
        };
        high_bits(found(0), found(1))
    }

    #[inline(always)]
    pub fn not_space(bytes: &[u8; 32], spaces: &'static [u8; 32]) -> u32 {
        let found = |i: usize| {
            let half = at(bytes, 16 * i);
            equal(half, look_up(at(spaces, 0), and(half, all(15))))
        };
        !high_bits(found(0), found(1))
    }
}

#[inline(always)]
fn at<const N: usize>(bytes: &[u8; N], from: usize) -> Half {
    half(bytes[from..from + 16].try_into().expect("16 bytes"))
}

/// The classes of each byte. Both halves of a table are the same.
#[inline(always)]
fn kinds(bytes: Half, low: &[u8; 32], high: &[u8; 32]) -> Half {
    and(look_up(at(low, 0), and(bytes, all(15))), look_up(at(high, 0), high_digits(bytes)))
}
