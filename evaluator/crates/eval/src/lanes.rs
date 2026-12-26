//! 32-byte compares for the skip scan and for shapes.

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

/// A bit for each of 8 words that equals `y` or is not immediate.
#[inline(always)]
pub fn equal_or_not_immediate(p: &[u32; 8], y: u32) -> u32 {
    let is_found = |&word: &u32| word == y || word < crate::word::FIRST_IMMEDIATE;
    p.iter().enumerate().map(|(i, word)| (is_found(word) as u32) << i).sum()
}

/// The two digits to the base 16 of each byte.
pub fn digits16(bytes: &[u8; 16]) -> [u8; 32] {
    std::array::from_fn(|i| b"0123456789abcdef"[(bytes[i / 2] >> if i % 2 == 0 { 4 } else { 0 } & 15) as usize])
}

/// A bit for each byte below 32, each `"` and each `\\`, and a bit for each byte above 127.
#[inline(always)]
pub fn quoted(bytes: &[u8; 32]) -> (u32, u32) {
    unsafe { quoted_in(_mm256_loadu_si256(bytes.as_ptr() as *const __m256i)) }
}

pub type Half = __m128i;

#[inline(always)]
pub fn half(bytes: [u8; 16]) -> Half {
    unsafe { _mm_loadu_si128(bytes.as_ptr() as *const __m128i) }
}

#[inline(always)]
pub fn half_of_words(words: [u64; 2]) -> Half {
    unsafe { _mm_loadu_si128(words.as_ptr() as *const __m128i) }
}

/// `quoted` for two halves.
#[inline(always)]
pub fn quoted_halves(low: Half, high: Half) -> (u32, u32) {
    unsafe { quoted_in(_mm256_set_m128i(high, low)) }
}

#[inline(always)]
fn quoted_in(lane: __m256i) -> (u32, u32) {
    unsafe {
        let is_control = _mm256_cmpeq_epi8(_mm256_min_epu8(lane, _mm256_set1_epi8(31)), lane);
        let is_quote = _mm256_cmpeq_epi8(lane, _mm256_set1_epi8(b'"' as i8));
        let is_backslash = _mm256_cmpeq_epi8(lane, _mm256_set1_epi8(b'\\' as i8));
        let special = _mm256_or_si256(is_control, _mm256_or_si256(is_quote, is_backslash));
        (_mm256_movemask_epi8(special) as u32, _mm256_movemask_epi8(lane) as u32)
    }
}

/// Copies 32 bytes.
#[inline(always)]
pub unsafe fn copy_lane(from: *const u8, to: *mut u8) {
    unsafe { _mm256_storeu_si256(to as *mut __m256i, _mm256_loadu_si256(from as *const __m256i)) }
}
