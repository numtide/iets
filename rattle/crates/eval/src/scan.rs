//! Searches in a text, 32 bytes at a time.

pub use crate::lanes_scan::Tables;
use crate::lanes_scan::{classes, classes_16};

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

/// The next byte with one of the classes, or the end of the text.
#[inline(always)]
pub fn next_in(text: &[u8], at: usize, tables: &'static Tables, wanted: u8) -> usize {
    let mut at = at;
    while let Some(lane) = text.get(at..).and_then(|rest| rest.first_chunk::<32>()) {
        let found = classes(lane, tables, wanted);
        if found != 0 {
            return at + found.trailing_zeros() as usize;
        }
        at += 32;
    }
    next_at_end(text, at, tables, wanted, 0)
}

/// The next byte without any of the classes, or the end of the text. It is for runs that are often shorter than 16 bytes.
#[inline(always)]
pub fn next_not_in(text: &[u8], at: usize, tables: &'static Tables, unwanted: u8) -> usize {
    let mut at = at;
    while let Some(lane) = text.get(at..).and_then(|rest| rest.first_chunk::<16>()) {
        let found = classes_16(lane, tables, unwanted) ^ 0xFFFF;
        if found != 0 {
            return at + found.trailing_zeros() as usize;
        }
        at += 16;
    }
    next_at_end(text, at, tables, unwanted, u32::MAX)
}

#[inline(never)]
fn next_at_end(text: &[u8], at: usize, tables: &'static Tables, wanted: u8, flip: u32) -> usize {
    let rest = &text[at.min(text.len())..];
    let mut lane = [0; 32];
    lane[..rest.len()].copy_from_slice(rest);
    let found = classes(&lane, tables, wanted) ^ flip;
    (at + found.trailing_zeros() as usize).min(text.len())
}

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
