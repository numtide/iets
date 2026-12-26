//! MD5, RFC 1321.

use super::blocks::{Rounds, words};
use crate::sys::opaque;

const SHIFTS: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];

/// `floor(2^32 * |sin(i + 1)|)`
const SINES: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501, 0x698098d8,
    0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340,
    0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87,
    0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c,
    0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039,
    0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92,
    0xffeff47d, 0x85845dd1, 0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
    0xeb86d391,
];

pub struct Md5([u32; 4]);

impl Md5 {
    pub fn new() -> Md5 {
        Md5([0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476])
    }
}

/// Four steps at a time, so that no value moves from one variable to another.
#[inline(always)]
fn rounds<const N: usize>(state: &mut [u32; 4], word: impl Fn(usize) -> u32, mix: impl Fn(u32, u32, u32, u32) -> u32) {
    let [mut a, mut b, mut c, mut d] = *state;
    let step = |i: usize, a: u32, b: u32, c: u32, d: u32| {
        let sum = a.wrapping_add(SINES[16 * N + i]).wrapping_add(word(i));
        mix(b, c, d, sum).rotate_left(SHIFTS[N][i % 4]).wrapping_add(b)
    };
    for i in [0, 4, 8, 12] {
        a = step(i, a, b, c, d);
        d = step(i + 1, d, a, b, c);
        c = step(i + 2, c, d, a, b);
        b = step(i + 3, b, c, d, a);
    }
    *state = [a, b, c, d];
}

impl Rounds<64> for Md5 {
    const LENGTH_BYTES: usize = 8;
    const BIG_ENDIAN: bool = false;

    fn block(&mut self, block: &[u8; 64]) {
        let m = words(block, u32::from_le_bytes);
        let mut state = self.0;
        // `opaque` keeps the order of the sums: only the last term of each waits for the step before.
        rounds::<0>(&mut state, |i| m[i], |b, c, d, sum| opaque(sum.wrapping_add(!b & d)).wrapping_add(b & c));
        rounds::<1>(
            &mut state,
            |i| m[(5 * i + 1) % 16],
            |b, c, d, sum| opaque(sum.wrapping_add(!d & c)).wrapping_add(d & b),
        );
        rounds::<2>(&mut state, |i| m[(3 * i + 5) % 16], |b, c, d, sum| sum.wrapping_add(b ^ opaque(c ^ d)));
        rounds::<3>(&mut state, |i| m[7 * i % 16], |b, c, d, sum| sum.wrapping_add(c ^ (b | opaque(!d))));
        for (state, add) in self.0.iter_mut().zip(state) {
            *state = state.wrapping_add(add);
        }
    }

    fn write(&self, out: &mut [u8]) {
        for (to, state) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.0) {
            *to = state.to_le_bytes();
        }
    }
}
