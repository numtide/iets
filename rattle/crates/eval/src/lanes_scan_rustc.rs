//! The compares of `scan.rs`: 16 bytes for short runs, 32 bytes for long ones. `lanes_scan.rt` is the same for Rattle.

use std::arch::x86_64::*;

/// Each half is the same, because the byte shuffle works on 16 bytes.
#[repr(align(32))]
pub struct Tables([u8; 32], [u8; 32]);

impl Tables {
    pub const fn new(low: [u8; 32], high: [u8; 32]) -> Tables {
        Tables(low, high)
    }
}

/// A bit for each byte whose class has one of the bits in `wanted`.
#[inline(always)]
pub fn classes(bytes: &[u8; 32], tables: &'static Tables, wanted: u8) -> u32 {
    crate::lanes::classes(bytes, &tables.0, &tables.1, wanted)
}

#[inline(always)]
pub fn classes_16(bytes: &[u8; 16], tables: &'static Tables, wanted: u8) -> u32 {
    unsafe {
        let bytes = _mm_loadu_si128(bytes.as_ptr() as *const __m128i);
        let nibble = _mm_set1_epi8(15);
        let low = _mm_and_si128(bytes, nibble);
        let high = _mm_and_si128(_mm_srli_epi16(bytes, 4), nibble);
        let a = _mm_shuffle_epi8(_mm_load_si128(tables.0.as_ptr() as *const __m128i), low);
        let b = _mm_shuffle_epi8(_mm_load_si128(tables.1.as_ptr() as *const __m128i), high);
        let found = _mm_and_si128(_mm_and_si128(a, b), _mm_set1_epi8(wanted as i8));
        _mm_movemask_epi8(_mm_cmpeq_epi8(found, _mm_setzero_si128())) as u32 ^ 0xFFFF
    }
}

/// A bit for each byte with a class in `a`, and one for each byte with a class in `b`.
#[inline(always)]
pub fn two_classes(bytes: &[u8; 32], tables: &'static Tables, a: u8, b: u8) -> (u32, u32) {
    (classes(bytes, tables, a), classes(bytes, tables, b))
}
