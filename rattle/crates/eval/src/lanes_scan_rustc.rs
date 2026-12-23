//! The compares of `scan.rs`, 32 bytes at a time. `lanes_scan.rt` is the same for Rattle.

use std::arch::x86_64::*;

/// Each half is the same, because the byte shuffle works on 16 bytes.
#[derive(Clone, Copy)]
#[repr(align(32))]
pub struct Tables(pub [u8; 32], pub [u8; 32]);

impl Tables {
    pub const fn new(low: [u8; 32], high: [u8; 32]) -> Tables {
        Tables(low, high)
    }
}

/// A bit for each byte whose class has one of the bits in `wanted`.
#[inline(always)]
pub fn classes(bytes: &[u8; 32], tables: &Tables, wanted: u8) -> u32 {
    crate::lanes::classes(bytes, &tables.0, &tables.1, wanted)
}

/// A bit for each byte with a class in `a`, and one for each byte with a class in `b`.
#[inline(always)]
pub fn two_classes(bytes: &[u8; 32], tables: &'static Tables, a: u8, b: u8) -> (u32, u32) {
    (classes(bytes, tables, a), classes(bytes, tables, b))
}

/// The bytes that mean something outside of strings: `kinds[found]` has the bit 128 for a bracket that opens, and 64 for one
/// that closes, where `found` is what both halves of a byte have. `found` has the bit 128 for the other marks.
#[repr(align(32))]
pub struct CodeTables {
    pub low: [u8; 32],
    pub high: [u8; 32],
    pub kinds: [u8; 32],
}

/// The brackets that open, those that close, and the other marks.
#[inline(always)]
pub fn code_classes(bytes: &[u8; 32], tables: &'static CodeTables) -> (u32, u32, u32) {
    unsafe {
        let load = |bytes: &[u8; 32]| _mm256_loadu_si256(bytes.as_ptr() as *const __m256i);
        let (bytes, nibble) = (load(bytes), _mm256_set1_epi8(15));
        let low = _mm256_shuffle_epi8(load(&tables.low), _mm256_and_si256(bytes, nibble));
        let high = _mm256_shuffle_epi8(load(&tables.high), _mm256_and_si256(_mm256_srli_epi16(bytes, 4), nibble));
        let found = _mm256_and_si256(low, high);
        let kinds = _mm256_shuffle_epi8(load(&tables.kinds), found);
        let mask = |bytes| _mm256_movemask_epi8(bytes) as u32;
        (mask(kinds), mask(_mm256_add_epi8(kinds, kinds)), mask(found))
    }
}

/// A bit for each byte that is one of three.
#[inline(always)]
pub fn one_of_three(bytes: &[u8; 32], wanted: &'static [[u8; 32]; 3]) -> u32 {
    unsafe {
        let load = |bytes: &[u8; 32]| _mm256_loadu_si256(bytes.as_ptr() as *const __m256i);
        let bytes = load(bytes);
        let is = |i: usize| _mm256_cmpeq_epi8(bytes, load(&wanted[i]));
        _mm256_movemask_epi8(_mm256_or_si256(_mm256_or_si256(is(0), is(1)), is(2))) as u32
    }
}

/// A bit for each byte that is not in `spaces` at the place of its low half.
#[inline(always)]
pub fn not_space(bytes: &[u8; 32], spaces: &'static [u8; 32]) -> u32 {
    unsafe {
        let load = |bytes: &[u8; 32]| _mm256_loadu_si256(bytes.as_ptr() as *const __m256i);
        let bytes = load(bytes);
        let space = _mm256_shuffle_epi8(load(spaces), _mm256_and_si256(bytes, _mm256_set1_epi8(15)));
        !_mm256_movemask_epi8(_mm256_cmpeq_epi8(bytes, space)) as u32
    }
}
