//! The texts that the searches of `scan.rs` read: any bytes, or a text with zeros after its end.
//!
//! No byte of a token is zero, so a search in the second kind ends without a question for the end of the text.

use std::marker::PhantomData;
use std::ops::Deref;

use native::files::AFTER;

/// The size of a lane.
const LANE: usize = 32;
/// So many bytes after the end of a text, a lane can start.
const MORE: usize = AFTER - LANE;

pub trait Text: Copy + Deref<Target = [u8]> {
    /// The byte at a place, or 0 after the end.
    fn byte(self, at: usize) -> u8;
    /// The bytes from a place on. `None` if somebody has to copy them, because the text ends before.
    fn lane(&self, at: usize) -> Option<&[u8; LANE]>;
}

impl Text for &[u8] {
    #[inline(always)]
    fn byte(self, at: usize) -> u8 {
        if at < self.len() { self[at] } else { 0 }
    }

    #[inline(always)]
    fn lane(&self, at: usize) -> Option<&[u8; LANE]> {
        self.get(at..).and_then(|rest| rest.first_chunk())
    }
}

/// A text with `AFTER` zeros after its end.
#[derive(Clone, Copy)]
pub struct Padded<'t> {
    start: *const u8,
    /// The last place where a lane can start.
    last: usize,
    text: PhantomData<&'t [u8]>,
}

// SAFETY: it is a shared reference.
unsafe impl Send for Padded<'_> {}
unsafe impl Sync for Padded<'_> {}

impl<'t> Padded<'t> {
    /// All bytes but the last `AFTER` are the text. Those must be zeros.
    pub fn new(all: &'t [u8]) -> Padded<'t> {
        let size = all.len().checked_sub(AFTER).expect("zeros after the text");
        debug_assert!(all[size..].iter().all(|&c| c == 0));
        Padded { start: all.as_ptr(), last: size + MORE, text: PhantomData }
    }

    #[inline(always)]
    pub fn bytes(self) -> &'t [u8] {
        // SAFETY: `new` got these bytes.
        unsafe { std::slice::from_raw_parts(self.start, self.last.wrapping_sub(MORE)) }
    }
}

impl Deref for Padded<'_> {
    type Target = [u8];

    #[inline(always)]
    fn deref(&self) -> &[u8] {
        self.bytes()
    }
}

impl Text for Padded<'_> {
    #[inline(always)]
    fn byte(self, at: usize) -> u8 {
        assert!(at <= self.last);
        // SAFETY: `new` got a lane from `last` on.
        unsafe { *self.start.add(at) }
    }

    #[inline(always)]
    fn lane(&self, at: usize) -> Option<&[u8; LANE]> {
        assert!(at <= self.last);
        // SAFETY: as in `byte`.
        Some(unsafe { &*self.start.add(at).cast() })
    }
}

/// A copy of a text that has other bytes after its end.
pub struct PaddedCopy(Vec<u8>);

impl PaddedCopy {
    pub fn new(text: &[u8]) -> PaddedCopy {
        let mut all = Vec::with_capacity(text.len() + AFTER);
        all.extend_from_slice(text);
        all.resize(text.len() + AFTER, 0);
        PaddedCopy(all)
    }

    pub fn text(&self) -> Padded<'_> {
        Padded::new(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use std::panic::catch_unwind;

    use super::*;

    #[test]
    fn a_text_ends_with_zeros() {
        for size in [0, 1, 31, 32, 33, 63, 64, 65] {
            let bytes: Vec<u8> = (1..=size).collect();
            let copy = PaddedCopy::new(&bytes);
            let text = copy.text();
            assert_eq!(*text, bytes);
            let last = bytes.len() + MORE;
            for at in 0..=last {
                let lane: [u8; LANE] = std::array::from_fn(|i| bytes.get(at + i).copied().unwrap_or(0));
                assert_eq!((text.byte(at), text.lane(at)), (lane[0], Some(&lane)));
            }
            for at in [last + 1, usize::MAX] {
                assert!(catch_unwind(|| text.byte(at)).is_err() && catch_unwind(|| text.lane(at).is_some()).is_err());
            }
        }
    }
}
