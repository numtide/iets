//! Where words and space end, as bits for a part of the text.
//!
//! One pass with 32-byte compares makes them, and then a question costs a few instructions.

use crate::ahead::must_end;
use crate::lanes_scan::two_classes;
use crate::lex::{WORDS, wide};

/// The bytes of a part. It is a multiple of 64.
const PART: usize = 4096;
/// The bits after the part belong to the next one, so a run can end there.
const ROOM: usize = PART / 8 + 8;
/// A word of 64 bits that starts at any bit of a byte has at least this many bits of the text.
const SURE: usize = 57;

pub struct Runs {
    /// The first byte of the part.
    start: usize,
    words: [u8; ROOM],
    spaces: [u8; ROOM],
    /// This is a helper that has to end.
    pub is_over: bool,
}

/// The bits from this one on. At least `SURE` of them belong to the text.
#[inline(always)]
fn from_bit(bits: &[u8; ROOM], at: usize) -> u64 {
    u64::from_le_bytes(*bits[at / 8..].first_chunk::<8>().expect("bits after the part")) >> (at % 8)
}

/// The number of ones from this bit on. If it is less than `SURE`, it is exact.
#[inline(always)]
fn ones(bits: &[u8; ROOM], at: usize) -> usize {
    (!from_bit(bits, at)).trailing_zeros() as usize
}

impl Runs {
    pub fn new() -> Runs {
        Runs { start: 0, words: [0; ROOM], spaces: [0; ROOM], is_over: false }
    }

    pub fn begin(&mut self, text: &[u8]) {
        self.is_over = false;
        self.fill(text, 0);
    }

    /// The end of the word that starts at a byte, and the first byte after it that is no space.
    #[inline(always)]
    pub fn word(&mut self, text: &[u8], at: usize) -> (usize, usize) {
        let place = self.place(text, at);
        let size = ones(&self.words, place);
        let spaces = from_bit(&self.spaces, place) >> (size % 64);
        let count = size + (!spaces).trailing_zeros() as usize;
        if count < SURE { (at.wrapping_add(size), at.wrapping_add(count)) } else { self.long_word(text, at) }
    }

    #[cold]
    #[inline(never)]
    fn long_word(&mut self, text: &[u8], at: usize) -> (usize, usize) {
        let end = self.word_end(text, at);
        (end, self.space_end(text, end))
    }

    /// The end of a word, from a byte inside of it.
    #[inline(always)]
    pub fn word_end(&mut self, text: &[u8], at: usize) -> usize {
        let place = self.place(text, at);
        let count = ones(&self.words, place);
        if count < SURE { at.wrapping_add(count) } else { self.long_word_end(text, at) }
    }

    /// The first byte that is no space.
    #[inline(always)]
    pub fn space_end(&mut self, text: &[u8], at: usize) -> usize {
        let place = self.place(text, at);
        let count = ones(&self.spaces, place);
        if count < SURE { at.wrapping_add(count) } else { self.long_space_end(text, at) }
    }

    #[cold]
    #[inline(never)]
    fn long_word_end(&mut self, text: &[u8], mut at: usize) -> usize {
        loop {
            let place = self.place(text, at);
            let count = ones(&self.words, place).min(SURE);
            at += count;
            if count < SURE {
                return at;
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn long_space_end(&mut self, text: &[u8], mut at: usize) -> usize {
        loop {
            let place = self.place(text, at);
            let count = ones(&self.spaces, place).min(SURE);
            at += count;
            if count < SURE {
                return at;
            }
        }
    }

    /// The bit of a byte.
    #[inline(always)]
    fn place(&mut self, text: &[u8], at: usize) -> usize {
        let place = at.wrapping_sub(self.start);
        if place < PART {
            return place;
        }
        self.fill(text, at);
        at % 64
    }

    /// Makes the bits of the part that starts near this byte.
    #[inline(never)]
    fn fill(&mut self, text: &[u8], at: usize) {
        self.is_over |= must_end();
        self.start = at - at % 64;
        let rest = &text[self.start.min(text.len())..];
        let (blocks, end) = rest.as_chunks::<32>();
        let count = blocks.len().min(ROOM / 4);
        for (i, block) in blocks[..count].iter().enumerate() {
            self.set(i, block);
        }
        if count == ROOM / 4 {
            return;
        }
        let mut last = [0; 32];
        last[..end.len()].copy_from_slice(end);
        self.set(count, &last);
        self.words[4 * count + 4..].fill(0);
        self.spaces[4 * count + 4..].fill(0);
    }

    #[inline(always)]
    fn set(&mut self, block: usize, bytes: &[u8; 32]) {
        let (words, spaces) = two_classes(bytes, &WORDS, wide::ID, wide::SPACE);
        self.words[4 * block..][..4].copy_from_slice(&words.to_le_bytes());
        self.spaces[4 * block..][..4].copy_from_slice(&spaces.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lex::{class, is_class};

    fn slow_end(text: &[u8], at: usize, class: u8) -> usize {
        text[at.min(text.len())..].iter().position(|&c| !is_class(c, class)).map_or(text.len().max(at), |n| at + n)
    }

    #[test]
    fn runs_end_where_the_class_ends() {
        let pieces = ["a", "foo-bar'", " ", "\n        ", ";", "=", "{", "\u{e9}", "\0", "x1_", "\t\r\n", "\"", "/"];
        let mut state = 7u64;
        for size in [0, 1, 31, 32, 33, 63, 64, 65, 4000, 4095, 4096, 4097, 4128, 9000] {
            let mut text = Vec::new();
            while text.len() < size {
                state = state.wrapping_mul(0xD134_2543_DE82_EF95).wrapping_add(1);
                let piece = pieces[(state >> 40) as usize % pieces.len()].as_bytes();
                text.extend(piece.repeat(if state >> 60 == 0 { 100 } else { 1 }));
            }
            text.truncate(size);
            let mut runs = Runs::new();
            runs.begin(&text);
            for at in (0..=size).chain((0..=size).rev().step_by(97)) {
                assert_eq!(runs.word_end(&text, at), slow_end(&text, at, class::ID), "{size} {at}");
                assert_eq!(runs.space_end(&text, at), slow_end(&text, at, class::SPACE), "{size} {at}");
            }
        }
    }
}
