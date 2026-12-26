//! SHA-1, FIPS 180-4.

use super::blocks::{Rounds, words};
use crate::sys::opaque;

pub struct Sha1([u32; 5]);

impl Sha1 {
    pub fn new() -> Sha1 {
        Sha1([0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0])
    }
}

#[inline(always)]
fn first(w: &mut [u32; 16], i: usize) -> u32 {
    w[i]
}

/// The next word of the message schedule, in the place of the word that is 16 before it.
#[inline(always)]
fn next(w: &mut [u32; 16], i: usize) -> u32 {
    let word = (w[(i + 13) % 16] ^ w[(i + 8) % 16] ^ w[(i + 2) % 16] ^ w[i % 16]).rotate_left(1);
    w[i % 16] = word;
    word
}

impl Rounds<64> for Sha1 {
    const LENGTH_BYTES: usize = 8;
    const BIG_ENDIAN: bool = true;

    fn block(&mut self, block: &[u8; 64]) {
        let mut w = words(block, u32::from_be_bytes);
        let [mut a, mut b, mut c, mut d, mut e] = self.0;
        // Each step has other names for the values, so that none moves from one variable to another.
        macro_rules! rounds {
            ($word:ident, $mix:expr, $add:literal; $($i:literal)*) => {$({
                let (a, b, c, d, e) = (&mut a, &mut b, &mut c, &mut d, &mut e);
                let [a, b, c, d, e] = match $i % 5 {
                    0 => [a, b, c, d, e],
                    1 => [e, a, b, c, d],
                    2 => [d, e, a, b, c],
                    3 => [c, d, e, a, b],
                    _ => [b, c, d, e, a],
                };
                let sum = e.wrapping_add($word(&mut w, $i)).wrapping_add($add);
                *e = $mix(*b, *c, *d, sum).wrapping_add(a.rotate_left(5));
                *b = b.rotate_left(30);
            })*};
        }
        let choice = |b: u32, c, d, sum: u32| opaque(sum.wrapping_add(!b & d)).wrapping_add(b & c);
        let parity = |b, c, d, sum: u32| sum.wrapping_add(b ^ opaque(c ^ d));
        let majority = |b, c, d, sum: u32| opaque(sum.wrapping_add(c & d)).wrapping_add(b & (c ^ d));
        rounds!(first, choice, 0x5a827999; 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
        rounds!(next, choice, 0x5a827999; 16 17 18 19);
        rounds!(next, parity, 0x6ed9eba1; 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39);
        rounds!(next, majority, 0x8f1bbcdc; 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59);
        rounds!(next, parity, 0xca62c1d6; 60 61 62 63 64 65 66 67 68 69 70 71 72 73 74 75 76 77 78 79);
        for (state, add) in self.0.iter_mut().zip([a, b, c, d, e]) {
            *state = state.wrapping_add(add);
        }
    }

    fn write(&self, out: &mut [u8]) {
        for (to, state) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.0) {
            *to = state.to_be_bytes();
        }
    }
}
