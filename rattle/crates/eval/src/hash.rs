//! Hash functions.
//!
//! STAND-IN (team F): `finish` gives a number made from the fast hash of the symbol table, and not the real hash. The same
//! input gives the same digest, so an evaluation with it is still a check that nothing changed. `native::sha256` has the
//! real SHA-256.

use crate::sym;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Algo {
    Md5,
    Sha1,
    Sha256,
    Sha512,
    Blake3,
}

impl Algo {
    pub fn parse(name: &[u8]) -> Option<Algo> {
        Some(match name {
            b"md5" => Algo::Md5,
            b"sha1" => Algo::Sha1,
            b"sha256" => Algo::Sha256,
            b"sha512" => Algo::Sha512,
            b"blake3" => Algo::Blake3,
            _ => return None,
        })
    }

    /// Bytes of a digest.
    pub fn size(self) -> usize {
        match self {
            Algo::Md5 => 16,
            Algo::Sha1 => 20,
            Algo::Sha256 | Algo::Blake3 => 32,
            Algo::Sha512 => 64,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Digest {
    pub algo: Algo,
    /// The first `algo.size()` bytes.
    pub bytes: [u8; 64],
}

impl Digest {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.algo.size()]
    }

    pub fn base16(&self) -> String {
        self.as_bytes().iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

pub struct Hasher {
    algo: Algo,
    input: Vec<u8>,
}

impl Hasher {
    pub fn new(algo: Algo) -> Hasher {
        Hasher { algo, input: Vec::new() }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.input.extend_from_slice(bytes);
    }

    pub fn finish(self) -> Digest {
        let mut bytes = [0; 64];
        for (byte, pair) in bytes.iter_mut().zip(stand_in(&self.input, self.algo.size() * 2).as_chunks::<2>().0) {
            *byte = pair[0] << 4 | pair[1];
        }
        Digest { algo: self.algo, bytes }
    }
}

pub fn hash(algo: Algo, bytes: &[u8]) -> Digest {
    let mut hasher = Hasher::new(algo);
    hasher.update(bytes);
    hasher.finish()
}

/// `n` numbers below 16.
pub(crate) fn stand_in(seed: &[u8], n: usize) -> Vec<u8> {
    let mut state = sym::hash(seed) as u64;
    let next = |i| {
        state = state.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (state >> 29) ^ i as u64;
        (state >> 40) as u8 & 15
    };
    (0..n).map(next).collect()
}
