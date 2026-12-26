//! What MD5, SHA-1 and SHA-512 have in common: whole blocks, then a padding with the length of the message.

/// A hash function with blocks of `N` bytes.
pub trait Rounds<const N: usize> {
    /// The bytes of the length at the end of the padding.
    const LENGTH_BYTES: usize;
    const BIG_ENDIAN: bool;

    fn block(&mut self, block: &[u8; N]);
    /// Writes the digest.
    fn write(&self, out: &mut [u8]);
}

pub fn words(block: &[u8; 64], of: fn([u8; 4]) -> u32) -> [u32; 16] {
    let mut words = [0; 16];
    for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = of(*bytes);
    }
    words
}

pub struct Blocks<R, const N: usize> {
    rounds: R,
    /// The bytes since the last whole block.
    rest: Vec<u8>,
    total: u64,
}

impl<R: Rounds<N>, const N: usize> Blocks<R, N> {
    pub fn new(rounds: R) -> Self {
        Blocks { rounds, rest: Vec::with_capacity(2 * N), total: 0 }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        self.total += bytes.len() as u64;
        if !self.rest.is_empty() {
            let (first, others) = bytes.split_at(bytes.len().min(N - self.rest.len()));
            self.rest.extend_from_slice(first);
            bytes = others;
            let Some(block) = self.rest.first_chunk::<N>() else { return };
            self.rounds.block(block);
            self.rest.clear();
        }
        let (whole, rest) = bytes.as_chunks::<N>();
        for block in whole {
            self.rounds.block(block);
        }
        self.rest.extend_from_slice(rest);
    }

    pub fn finish(mut self, out: &mut [u8]) {
        let bits = self.total as u128 * 8;
        let used = self.rest.len() + 1 + R::LENGTH_BYTES;
        self.rest.push(0x80);
        self.rest.resize(used.next_multiple_of(N) - R::LENGTH_BYTES, 0);
        if R::BIG_ENDIAN {
            self.rest.extend_from_slice(&bits.to_be_bytes()[16 - R::LENGTH_BYTES..]);
        } else {
            self.rest.extend_from_slice(&bits.to_le_bytes()[..R::LENGTH_BYTES]);
        }
        for block in self.rest.as_chunks::<N>().0 {
            self.rounds.block(block);
        }
        self.rounds.write(out);
    }
}
