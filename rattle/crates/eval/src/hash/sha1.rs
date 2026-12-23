//! SHA-1, FIPS 180-4.

use super::blocks::{Rounds, words};

pub struct Sha1([u32; 5]);

impl Sha1 {
    pub fn new() -> Sha1 {
        Sha1([0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0])
    }
}

impl Rounds<64> for Sha1 {
    const LENGTH_BYTES: usize = 8;
    const BIG_ENDIAN: bool = true;

    fn block(&mut self, block: &[u8; 64]) {
        let mut w = [0; 80];
        w[..16].copy_from_slice(&words(block, u32::from_be_bytes));
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.0;
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => (b & c | !b & d, 0x5a827999),
                1 => (b ^ c ^ d, 0x6ed9eba1),
                2 => (b & c | b & d | c & d, 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6u32),
            };
            let next = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, next);
        }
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
