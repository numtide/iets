//! SHA-256, with the processor's SHA instructions where it has them.

mod blocks;

use blocks::{BLOCK, add, add_to_both};
pub use blocks::{is_fast, make_portable};

const START: [u32; 8] =
    [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];

pub type Digest = [u8; 32];

/// Hashes a message that comes in pieces.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    /// The bytes since the last whole block.
    rest: [u8; BLOCK],
    length: u64,
}

impl Sha256 {
    pub fn new() -> Sha256 {
        Sha256 { state: START, rest: [0; BLOCK], length: 0 }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        let used = self.length as usize % BLOCK;
        self.length += bytes.len() as u64;
        if used > 0 {
            let more = bytes.len().min(BLOCK - used);
            self.rest[used..used + more].copy_from_slice(&bytes[..more]);
            if used + more < BLOCK {
                return;
            }
            bytes = &bytes[more..];
            add(&mut self.state, &self.rest);
        }
        let rest = add(&mut self.state, bytes);
        self.rest[..rest.len()].copy_from_slice(rest);
    }

    pub fn finish(self) -> Digest {
        finish(self.state, &self.rest[..self.length as usize % BLOCK], self.length)
    }
}

pub fn sha256(message: &[u8]) -> Digest {
    let mut state = START;
    let rest = add(&mut state, message);
    finish(state, rest, message.len() as u64)
}

/// Hashes two messages in little more than the time of the longer one.
pub fn sha256_pair(a: &[u8], b: &[u8]) -> (Digest, Digest) {
    let mut states = [START; 2];
    let (rest_of_a, rest_of_b) = add_to_both(&mut states, a, b);
    let end = |mut state: [u32; 8], rest: &[u8], length: usize| {
        let rest = add(&mut state, rest);
        finish(state, rest, length as u64)
    };
    (end(states[0], rest_of_a, a.len()), end(states[1], rest_of_b, b.len()))
}

/// Hashes the last one or two blocks: the rest, a one bit, zeros, and the message's length in bits.
fn finish(mut state: [u32; 8], rest: &[u8], length: u64) -> Digest {
    let mut last = [0; 2 * BLOCK];
    last[..rest.len()].copy_from_slice(rest);
    last[rest.len()] = 0x80;
    let size = if rest.len() < BLOCK - 8 { BLOCK } else { 2 * BLOCK };
    last[size - 8..size].copy_from_slice(&(length * 8).to_be_bytes());
    add(&mut state, &last[..size]);
    let mut digest = [0; 32];
    for (to, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(&state) {
        to.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(digest: Digest) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The examples of FIPS 180-4, and one million letters.
    #[test]
    fn vectors() {
        let long = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
        let cases: [(&[u8], &str); 4] = [
            (b"", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            (b"abc", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            (
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            (long, "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"),
        ];
        for (message, expected) in cases {
            assert_eq!(hex(sha256(message)), expected);
        }
        let million = vec![b'a'; 1_000_000];
        assert_eq!(hex(sha256(&million)), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    /// Each length around the block's borders, whole, in pieces, and as one of a pair.
    #[test]
    fn all_forms_agree() {
        let all: Vec<u8> = (0..400).map(|i| (i * i / 7 + i) as u8).collect();
        for size in 0..all.len() {
            let whole = sha256(&all[..size]);
            for piece in [1, 63, 64, 65, 130] {
                let mut hash = Sha256::new();
                all[..size].chunks(piece).for_each(|part| hash.update(part));
                assert_eq!(hash.finish(), whole);
            }
            let other = &all[..(size * 7) % 400];
            assert_eq!(sha256_pair(&all[..size], other), (whole, sha256(other)));
        }
    }
}
