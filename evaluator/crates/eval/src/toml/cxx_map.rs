//! The order of the keys in a `std::unordered_map<std::string, T>`, as the C++ library of GCC has it on 64 bits. Nix takes
//! the names of a table from such a map, so it makes its symbols in this order. The sources are hashtable.h,
//! hashtable_c++0x.cc and hash_bytes.cc of libstdc++.

/// `std::hash<std::string>`, which is MurmurHash64A.
fn hash(text: &[u8]) -> u64 {
    const FACTOR: u64 = 0xc6a4_a793_5bd1_e995;
    let mixed = |state: u64| state ^ state >> 47;
    let mut state = 0xc70f_6907 ^ (text.len() as u64).wrapping_mul(FACTOR);
    let (words, rest) = text.as_chunks::<8>();
    for word in words {
        let word = u64::from_le_bytes(*word).wrapping_mul(FACTOR);
        state = (state ^ mixed(word).wrapping_mul(FACTOR)).wrapping_mul(FACTOR);
    }
    if !rest.is_empty() {
        let word = rest.iter().rev().fold(0, |word, &byte| word << 8 | byte as u64);
        state = (state ^ word).wrapping_mul(FACTOR);
    }
    mixed(mixed(state).wrapping_mul(FACTOR))
}

/// How many buckets a map gets with its first key, and then each time when it has as many keys as buckets.
const SIZES: [u32; 28] = [
    13, 29, 59, 127, 257, 541, 1109, 2357, 5087, 10273, 20753, 42043, 85229, 172933, 351061, 712697, 1447153, 2938679,
    5967347, 12117689, 24607243, 49969847, 101473717, 206062531, 418451333, 849749479, 1725587117, 3504151727,
];

/// A bucket without a key.
const EMPTY: u32 = u32::MAX;

/// All keys are in one list, and the keys of a bucket are neighbors in it. The key `i` has the number `i + 1`, and the
/// number 0 is the place before the first key.
struct Map<'a> {
    hashes: &'a [u64],
    /// By number: the number of the next key, or 0.
    next: Vec<u32>,
    /// The number before the first key of the bucket.
    buckets: Vec<u32>,
}

impl Map<'_> {
    fn bucket(&self, key: u32) -> usize {
        (self.hashes[key as usize - 1] % self.buckets.len() as u64) as usize
    }

    fn add(&mut self, key: u32) {
        let bucket = self.bucket(key);
        let before = self.buckets[bucket];
        if before != EMPTY {
            self.next[key as usize] = self.next[before as usize];
            self.next[before as usize] = key;
            return;
        }
        let first = self.next[0];
        self.next[key as usize] = first;
        self.next[0] = key;
        if first != 0 {
            let bucket = self.bucket(first);
            self.buckets[bucket] = key;
        }
        self.buckets[bucket] = 0;
    }

    fn grow(&mut self, size: u32) {
        self.buckets.clear();
        self.buckets.resize(size as usize, EMPTY);
        let mut key = self.next[0];
        self.next[0] = 0;
        while key != 0 {
            let next = self.next[key as usize];
            self.add(key);
            key = next;
        }
    }
}

/// The numbers of the names in the order of the map, which gets them one after the other.
pub fn order_of_names(names: &[&[u8]]) -> Vec<u32> {
    order(&names.iter().map(|name| hash(name)).collect::<Vec<_>>())
}

/// The keys in the order of the map. `hashes` has the keys in the order in which the map got them.
fn order(hashes: &[u64]) -> Vec<u32> {
    let mut map = Map { hashes, next: vec![0; hashes.len() + 1], buckets: Vec::new() };
    let mut sizes = SIZES.iter();
    for key in 0..hashes.len() {
        if key == map.buckets.len() {
            map.grow(*sizes.next().expect("a text has fewer keys"));
        }
        map.add(key as u32 + 1);
    }
    let mut keys = Vec::with_capacity(hashes.len());
    let mut key = map.next[0];
    while key != 0 {
        keys.push(key - 1);
        key = map.next[key as usize];
    }
    keys
}

#[cfg(test)]
mod tests {
    /// The numbers come from `std::hash<std::string>` of GCC 16.2.
    #[test]
    fn hashes_of_the_library() {
        for (text, expected) in [
            (&b""[..], 6142509188972423790),
            (b"a", 4993892634952068459),
            (b"zz", 1149758697165260077),
            (b"abcdefg", 16063891478991045295),
            (b"abcdefgh", 8664279048047335611),
            (b"abcdefghi", 13036955925923793583),
            (b"\xff\xfe\x80zzzzzzzzzzzzz\xf0", 16510050790361842863),
        ] {
            assert_eq!(super::hash(text), expected, "{text:?}");
        }
    }

    #[test]
    fn all_keys_once() {
        for count in [0, 1, 2, 13, 14, 29, 30, 300] {
            let hashes: Vec<u64> = (0..count).map(|i| i % 7 * 1000 + i).collect();
            let mut keys = super::order(&hashes);
            keys.sort_unstable();
            assert_eq!(keys, (0..count as u32).collect::<Vec<_>>());
        }
    }
}
