//! Searches in a text, 32 bytes at a time.

pub use crate::lanes_scan::Tables;
pub use crate::lanes_scan::{CodeTables, code_classes, two_classes};
use crate::lanes_scan::{classes, not_space, one_of_three};

/// The tables say which classes a byte with this low half can have, and one with this high half. A byte has a class if both
/// halves have it. So the bytes of one class must be all combinations of some low halves and some high halves.
pub const fn tables<const COUNT: usize>(marks: [(&[u8], u8); COUNT]) -> Tables {
    let mut low = [0; 32];
    let mut high = [0; 32];
    let mut i = 0;
    while i < COUNT {
        let (bytes, class) = marks[i];
        let mut k = 0;
        while k < bytes.len() {
            let (l, h) = ((bytes[k] & 15) as usize, (bytes[k] >> 4) as usize);
            // The byte shuffle works on two halves of 16 bytes.
            low[l] |= class;
            low[l + 16] |= class;
            high[h] |= class;
            high[h + 16] |= class;
            k += 1;
        }
        i += 1;
    }
    Tables::new(low, high)
}

#[inline(always)]
fn lane_at(text: &[u8], at: usize) -> Option<&[u8; 32]> {
    text.get(at..).and_then(|rest| rest.first_chunk::<32>())
}

// Each search looks at the first 32 bytes on its own, because most runs are short. The loop is a function of its own: in a
// loop, Rattle loads the tables in pieces of 8 bytes.

/// The next byte with one of the classes, or the end of the text.
#[inline(always)]
pub fn next_in(text: &[u8], at: usize, tables: &'static Tables, wanted: u8) -> usize {
    next(text, at, tables, wanted, 0)
}

/// The next byte without any of the classes, or the end of the text.
#[inline(always)]
pub fn next_not_in(text: &[u8], at: usize, tables: &'static Tables, unwanted: u8) -> usize {
    next(text, at, tables, unwanted, u32::MAX)
}

#[inline(always)]
fn next(text: &[u8], at: usize, tables: &'static Tables, wanted: u8, flip: u32) -> usize {
    if let Some(lane) = lane_at(text, at) {
        let found = classes(lane, tables, wanted) ^ flip;
        if found != 0 {
            return at.wrapping_add(found.trailing_zeros() as usize);
        }
    }
    next_far(text, at, tables, wanted, flip)
}

#[inline(never)]
fn next_far(text: &[u8], mut at: usize, tables: &'static Tables, wanted: u8, flip: u32) -> usize {
    while let Some(lane) = lane_at(text, at) {
        let found = classes(lane, tables, wanted) ^ flip;
        if found != 0 {
            return at + found.trailing_zeros() as usize;
        }
        at += 32;
    }
    let rest = &text[at.min(text.len())..];
    let mut lane = [0; 32];
    lane[..rest.len()].copy_from_slice(rest);
    let found = classes(&lane, tables, wanted) ^ flip;
    (at + found.trailing_zeros() as usize).min(text.len())
}

/// The next byte that is one of three, or the end of the text.
#[inline(always)]
pub fn next_of(text: &[u8], at: usize, wanted: &'static [[u8; 32]; 3]) -> usize {
    if let Some(lane) = lane_at(text, at) {
        let found = one_of_three(lane, wanted);
        if found != 0 {
            return at.wrapping_add(found.trailing_zeros() as usize);
        }
    }
    next_of_far(text, at, wanted)
}

#[inline(never)]
fn next_of_far(text: &[u8], mut at: usize, wanted: &'static [[u8; 32]; 3]) -> usize {
    while let Some(lane) = lane_at(text, at) {
        let found = one_of_three(lane, wanted);
        if found != 0 {
            return at + found.trailing_zeros() as usize;
        }
        at += 32;
    }
    let rest = text.get(at..).unwrap_or_default();
    at + rest.iter().position(|byte| wanted.iter().any(|lane| lane[0] == *byte)).unwrap_or(rest.len())
}

/// The next byte that is no space, or the end of the text.
#[inline(always)]
pub fn space_end(text: &[u8], at: usize) -> usize {
    if let Some(lane) = lane_at(text, at) {
        let found = not_space(lane, &SPACES);
        if found != 0 {
            return at.wrapping_add(found.trailing_zeros() as usize);
        }
    }
    space_end_far(text, at)
}

#[inline(never)]
fn space_end_far(text: &[u8], mut at: usize) -> usize {
    while let Some(lane) = lane_at(text, at) {
        let found = not_space(lane, &SPACES);
        if found != 0 {
            return at + found.trailing_zeros() as usize;
        }
        at += 32;
    }
    let rest = text.get(at..).unwrap_or_default();
    at + rest.iter().position(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r')).unwrap_or(rest.len())
}

/// The only space with each low half of a byte. The other places have a byte with another low half.
static SPACES: [u8; 32] = {
    let mut table = [0; 32];
    let mut half = 0;
    while half < 32 {
        table[half] = b' ';
        (table[half + 9], table[half + 10], table[half + 13]) = (b'\t', b'\n', b'\r');
        half += 16;
    }
    table
};

#[cfg(test)]
pub fn check_class(tables: &'static Tables, class: u8, is_member: impl Fn(u8) -> bool) {
    for c in 0..=255 {
        let mut text = [0xFF; 40];
        text[33] = c;
        assert_eq!(next_in(&text, 0, tables, class) == 33, is_member(c), "class {class}, byte {c}");
        assert_eq!(next_in(&text, 33, tables, class) == 33, is_member(c), "class {class}, byte {c} at the end");
        assert_eq!(next_not_in(&text, 33, tables, class) == 34, is_member(c), "class {class}, byte {c}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_stops_at_the_end() {
        static DOTS: Tables = tables([(b".", 1)]);
        for size in 0..70 {
            let text = vec![b'x'; size];
            assert_eq!(next_in(&text, 0, &DOTS, 1), size);
            assert_eq!(next_not_in(&vec![b'.'; size], 0, &DOTS, 1), size);
            assert_eq!(next_in(&text, size + 1, &DOTS, 1), size);
        }
    }
}
