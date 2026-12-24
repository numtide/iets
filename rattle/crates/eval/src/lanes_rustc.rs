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

/// A bit for each of 8 words that equals `y` or is not immediate.
pub fn equal_or_not_immediate(p: &[u32; 8], y: u32) -> u32 {
    let is_found = |&word: &u32| word == y || word < crate::word::FIRST_IMMEDIATE;
    p.iter().enumerate().map(|(i, word)| (is_found(word) as u32) << i).sum()
}

/// The two digits to the base 16 of each byte.
pub fn digits16(bytes: &[u8; 16]) -> [u8; 32] {
    std::array::from_fn(|i| b"0123456789abcdef"[(bytes[i / 2] >> if i % 2 == 0 { 4 } else { 0 } & 15) as usize])
}

/// Adds a text.
pub fn append(text: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(text);
}

pub const LANE: usize = 32;

/// See `lanes.rt`.
pub fn append_plain(text: &[u8], out: &mut Vec<u8>) -> Option<bool> {
    if text.iter().any(|&c| c < b' ' || matches!(c, b'"' | b'\\')) {
        return None;
    }
    out.push(b'"');
    out.extend_from_slice(text);
    out.push(b'"');
    Some(text.is_ascii())
}

/// See `lanes.rt`.
pub fn escape(text: &mut Vec<u8>, start: usize, letters: &[u8; 256], as_numbers: bool) -> bool {
    let plain = text.split_off(start);
    for &c in &plain {
        match letters[c as usize] {
            0 if as_numbers && c < b' ' => text.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
            0 => text.push(c),
            letter => text.extend_from_slice(&[b'\\', letter]),
        }
    }
    plain.is_ascii()
}
