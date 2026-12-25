//! SHA-256 over whole blocks (FIPS 180-4, 6.2). The caller pads.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub const BLOCK: usize = 64;

#[repr(align(16))]
struct Constants([u32; 64]);

static K: Constants = Constants([
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, //
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, //
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, //
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, //
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, //
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, //
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, //
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

type Block = [u8; BLOCK];
type State = [u32; 8];

static IS_PORTABLE: AtomicBool = AtomicBool::new(false);

/// For tests: from now on, this process does without the SHA instructions.
pub fn make_portable() {
    IS_PORTABLE.store(true, Relaxed);
}

/// Tells whether the SHA instructions are in use.
#[cfg(target_arch = "x86_64")]
#[inline]
pub fn is_fast() -> bool {
    // Each processor with the SHA instructions has SSE4.1.
    !IS_PORTABLE.load(Relaxed) && is_x86_feature_detected!("sha")
}

/// Tells whether the SHA instructions are in use.
#[cfg(target_arch = "aarch64")]
#[inline]
pub fn is_fast() -> bool {
    !IS_PORTABLE.load(Relaxed) && std::arch::is_aarch64_feature_detected!("sha2")
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn is_fast() -> bool {
    false
}

/// Hashes the whole blocks, and gives what is left.
pub fn add<'a>(state: &mut State, bytes: &'a [u8]) -> &'a [u8] {
    let (blocks, rest) = bytes.as_chunks();
    if is_fast() {
        // SAFETY: the processor has the instructions.
        unsafe { with_sha(std::array::from_mut(state), [blocks]) };
    } else {
        portable(state, blocks);
    }
    rest
}

/// Hashes as many blocks as both messages have, in step. Gives what is left of each.
pub fn add_to_both<'a, 'b>(states: &mut [State; 2], a: &'a [u8], b: &'b [u8]) -> (&'a [u8], &'b [u8]) {
    let both = (a.len().min(b.len()) / BLOCK) * BLOCK;
    let ((a, rest_of_a), (b, rest_of_b)) = (a.split_at(both), b.split_at(both));
    let blocks = [a.as_chunks().0, b.as_chunks().0];
    if is_fast() {
        // SAFETY: the processor has the instructions.
        unsafe { with_sha(states, blocks) };
    } else {
        states.iter_mut().zip(blocks).for_each(|(state, blocks)| portable(state, blocks));
    }
    (rest_of_a, rest_of_b)
}

/// Writes the body 16 times, each with a constant `i`. The compiler does not unroll such a long loop.
macro_rules! sixteen_times {
    ($i:ident => $body:block) => {
        sixteen_times!($i => $body; 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15)
    };
    ($i:ident => $body:block; $($number:literal)*) => {
        $({ const $i: usize = $number; $body })*
    };
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn with_sha<const LANES: usize>(_: &mut [State; LANES], _: [&[Block]; LANES]) {
    unreachable!("`is_fast` says no")
}

/// All messages have the same number of blocks. One message can't fill the SHA unit, since each round waits for the last.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1")]
fn with_sha<const LANES: usize>(states: &mut [State; LANES], messages: [&[Block]; LANES]) {
    use std::arch::x86_64::*;

    let swap = _mm_set_epi64x(0x0c0d0e0f08090a0b, 0x0405060700010203);
    let zero = _mm_setzero_si128();
    let (mut abef, mut cdgh, mut w) = ([zero; LANES], [zero; LANES], [[zero; 4]; LANES]);
    for l in 0..LANES {
        let [abcd, efgh] = halves(&mut states[l]);
        // SAFETY: each half has 16 bytes.
        let (abcd, efgh) = unsafe { (_mm_loadu_si128(abcd), _mm_loadu_si128(efgh)) };
        let (cdab, efgh) = (_mm_shuffle_epi32::<0xb1>(abcd), _mm_shuffle_epi32::<0x1b>(efgh));
        abef[l] = _mm_alignr_epi8::<8>(cdab, efgh);
        cdgh[l] = _mm_blend_epi16::<0xf0>(efgh, cdab);
    }
    for at in 0..messages[0].len() {
        let before = (abef, cdgh);
        let blocks: [&Block; LANES] = messages.map(|blocks| &blocks[at]);
        sixteen_times!(I => {
            // SAFETY: `K` has 64 words and is aligned.
            let k = unsafe { _mm_load_si128(K.0.as_ptr().cast::<__m128i>().add(I)) };
            for l in 0..LANES {
                let w = &mut w[l];
                let (last, before_last) = (w[(I + 3) % 4], w[(I + 2) % 4]);
                if matches!(I, 2..) {
                    // A part of the word after the next one. If it comes late, the SHA unit waits.
                    w[(I + 2) % 4] = _mm_sha256msg1_epu32(before_last, last);
                }
                w[I % 4] = if I < 4 {
                    // SAFETY: a block has 4 times 16 bytes.
                    _mm_shuffle_epi8(unsafe { _mm_loadu_si128(blocks[l].as_ptr().cast::<__m128i>().add(I)) }, swap)
                } else {
                    let sum = _mm_add_epi32(w[I % 4], _mm_alignr_epi8::<4>(last, before_last));
                    _mm_sha256msg2_epu32(sum, last)
                };
                let sum = _mm_add_epi32(w[I % 4], k);
                cdgh[l] = _mm_sha256rnds2_epu32(cdgh[l], abef[l], sum);
                abef[l] = _mm_sha256rnds2_epu32(abef[l], cdgh[l], _mm_shuffle_epi32::<0x0e>(sum));
            }
        });
        for l in 0..LANES {
            abef[l] = _mm_add_epi32(abef[l], before.0[l]);
            cdgh[l] = _mm_add_epi32(cdgh[l], before.1[l]);
        }
    }
    for l in 0..LANES {
        let (feba, dchg) = (_mm_shuffle_epi32::<0x1b>(abef[l]), _mm_shuffle_epi32::<0xb1>(cdgh[l]));
        let [abcd, efgh] = halves(&mut states[l]);
        // SAFETY: as above.
        unsafe {
            _mm_storeu_si128(abcd, _mm_blend_epi16::<0xf0>(feba, dchg));
            _mm_storeu_si128(efgh, _mm_alignr_epi8::<8>(dchg, feba));
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "sha2")]
fn with_sha<const LANES: usize>(states: &mut [State; LANES], messages: [&[Block]; LANES]) {
    use std::arch::aarch64::*;

    let zero = vdupq_n_u32(0);
    let (mut abcd, mut efgh, mut w) = ([zero; LANES], [zero; LANES], [[zero; 4]; LANES]);
    for l in 0..LANES {
        let [first, second] = halves::<u32>(&mut states[l]);
        // SAFETY: each half has 16 bytes.
        (abcd[l], efgh[l]) = unsafe { (vld1q_u32(first), vld1q_u32(second)) };
    }
    for at in 0..messages[0].len() {
        let before = (abcd, efgh);
        let blocks: [&Block; LANES] = messages.map(|blocks| &blocks[at]);
        sixteen_times!(I => {
            // SAFETY: `K` has 64 words.
            let k = unsafe { vld1q_u32(K.0.as_ptr().add(4 * I)) };
            for l in 0..LANES {
                let w = &mut w[l];
                w[I % 4] = if I < 4 {
                    // SAFETY: a block has 4 times 16 bytes.
                    vreinterpretq_u32_u8(vrev32q_u8(unsafe { vld1q_u8(blocks[l].as_ptr().add(16 * I)) }))
                } else {
                    vsha256su1q_u32(vsha256su0q_u32(w[I % 4], w[(I + 1) % 4]), w[(I + 2) % 4], w[(I + 3) % 4])
                };
                let (sum, old) = (vaddq_u32(w[I % 4], k), abcd[l]);
                abcd[l] = vsha256hq_u32(old, efgh[l], sum);
                efgh[l] = vsha256h2q_u32(efgh[l], old, sum);
            }
        });
        for l in 0..LANES {
            abcd[l] = vaddq_u32(abcd[l], before.0[l]);
            efgh[l] = vaddq_u32(efgh[l], before.1[l]);
        }
    }
    for l in 0..LANES {
        let [first, second] = halves::<u32>(&mut states[l]);
        // SAFETY: as above.
        unsafe {
            vst1q_u32(first, abcd[l]);
            vst1q_u32(second, efgh[l]);
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn halves<T>(state: &mut State) -> [*mut T; 2] {
    let (first, second) = state.split_at_mut(4);
    [first.as_mut_ptr().cast(), second.as_mut_ptr().cast()]
}

fn portable(state: &mut State, blocks: &[Block]) {
    for block in blocks {
        let mut v = *state;
        let mut w = [0u32; 16];
        for (word, bytes) in w.iter_mut().zip(block.as_chunks().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for from in [0, 16, 32, 48] {
            sixteen_times!(I => {
                if from > 0 {
                    let (p, q) = (w[(I + 1) % 16], w[(I + 14) % 16]);
                    let p = p.rotate_right(7) ^ p.rotate_right(18) ^ p >> 3;
                    let q = q.rotate_right(17) ^ q.rotate_right(19) ^ q >> 10;
                    w[I] = w[I].wrapping_add(p).wrapping_add(w[(I + 9) % 16]).wrapping_add(q);
                }
                // The working variables a to h move by one place in each round.
                const fn at(n: usize) -> usize {
                    (n + 16 - I) % 8
                }
                let (a, b, c) = (v[at(0)], v[at(1)], v[at(2)]);
                let (e, f, g) = (v[at(4)], v[at(5)], v[at(6)]);
                let t = v[at(7)]
                    .wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                    .wrapping_add((e & f) ^ (!e & g))
                    .wrapping_add(K.0[from + I])
                    .wrapping_add(w[I]);
                v[at(3)] = v[at(3)].wrapping_add(t);
                v[at(7)] = t
                    .wrapping_add(a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22))
                    .wrapping_add((a & b) | (c & (a | b)));
            });
        }
        for (word, new) in state.iter_mut().zip(v) {
            *word = word.wrapping_add(new);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_ways_agree() {
        if !is_fast() {
            return;
        }
        let bytes: Vec<u8> = (0..20 * BLOCK).map(|i| (i * i / 7 + i) as u8).collect();
        let (blocks, _) = bytes.as_chunks();
        for count in 0..10 {
            let messages = [&blocks[..count], &blocks[10..10 + count]];
            let mut states = [[7; 8], [u32::MAX; 8]];
            let mut fast = states;
            states.iter_mut().zip(messages).for_each(|(state, message)| portable(state, message));
            // SAFETY: the processor has the instructions.
            unsafe { with_sha(&mut fast, messages) };
            assert_eq!(fast, states);
            let mut alone = [7; 8];
            unsafe { with_sha(std::array::from_mut(&mut alone), [messages[0]]) };
            assert_eq!(alone, states[0]);
        }
    }
}
