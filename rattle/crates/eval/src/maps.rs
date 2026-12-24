//! Hash maps for the parts that ask them often. The maps of Rattle have a cheap hash already. Rust has SipHash, which took 1.3 %
//! of the instructions of a NixOS system. It protects against names that somebody chose to collide, but a Nix expression that
//! wants to waste time can do that anyway.

#[cfg(feature = "rattle")]
pub use std::collections::{HashMap, HashSet};

#[cfg(not(feature = "rattle"))]
pub use folded::{HashMap, HashSet};

#[cfg(not(feature = "rattle"))]
mod folded {
    use std::hash::{BuildHasherDefault, Hasher};

    pub type HashMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<Folded>>;
    pub type HashSet<K> = std::collections::HashSet<K, BuildHasherDefault<Folded>>;

    #[derive(Default)]
    pub struct Folded(u64);

    impl Folded {
        #[inline(always)]
        fn add(&mut self, word: u64) {
            let product = (self.0 ^ word) as u128 * 0x9E37_79B9_7F4A_7C15;
            self.0 = product as u64 ^ (product >> 64) as u64;
        }
    }

    impl Hasher for Folded {
        #[inline]
        fn write(&mut self, bytes: &[u8]) {
            let (words, rest) = bytes.as_chunks::<8>();
            words.iter().for_each(|word| self.add(u64::from_le_bytes(*word)));
            let mut last = [0; 8];
            last[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(last));
        }

        #[inline]
        fn write_u32(&mut self, number: u32) {
            self.add(number as u64);
        }

        #[inline]
        fn write_u64(&mut self, number: u64) {
            self.add(number);
        }

        #[inline]
        fn write_usize(&mut self, number: usize) {
            self.add(number as u64);
        }

        #[inline]
        fn finish(&self) -> u64 {
            self.0
        }
    }
}
