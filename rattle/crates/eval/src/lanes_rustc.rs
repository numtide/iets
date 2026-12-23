//! 32-byte compares for the skip scan and for shapes. `lanes.rt` is the same for Rattle.

use std::arch::x86_64::*;

/// A bit for each byte whose class has one of the bits in `m`.
#[inline(always)]
pub fn classes(p: &[u8; 32], lo: &[u8; 32], hi: &[u8; 32], m: u8) -> u32 {
    unsafe {
        let bytes = _mm256_loadu_si256(p.as_ptr() as *const __m256i);
        let nibble = _mm256_set1_epi8(15);
        let low = _mm256_and_si256(bytes, nibble);
        let high = _mm256_and_si256(_mm256_srli_epi16(bytes, 4), nibble);
        let a = _mm256_shuffle_epi8(_mm256_loadu_si256(lo.as_ptr() as *const __m256i), low);
        let b = _mm256_shuffle_epi8(_mm256_loadu_si256(hi.as_ptr() as *const __m256i), high);
        let found = _mm256_and_si256(_mm256_and_si256(a, b), _mm256_set1_epi8(m as i8));
        !_mm256_movemask_epi8(_mm256_cmpeq_epi8(found, _mm256_setzero_si256())) as u32
    }
}

/// A bit for each of 8 words that equals `y`.
#[inline(always)]
pub fn eq8(p: &[u32; 8], y: u32) -> u32 {
    unsafe {
        let words = _mm256_loadu_si256(p.as_ptr() as *const __m256i);
        let equal = _mm256_cmpeq_epi32(_mm256_set1_epi32(y as i32), words);
        _mm256_movemask_ps(_mm256_castsi256_ps(equal)) as u32
    }
}
