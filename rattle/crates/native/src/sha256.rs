//! SHA-256, with the processor's SHA instructions where it has them.

unsafe extern "C" {
    fn native_sha256(state: *mut [u32; 8], data: *const *const u8, blocks: usize, lanes: i32);
    fn native_sha256_fast(never: i32) -> i32;
}

const BLOCK: usize = 64;
const START: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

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
            add_blocks(&mut self.state, &self.rest);
        }
        let rest = add_blocks(&mut self.state, bytes);
        self.rest[..rest.len()].copy_from_slice(rest);
    }

    pub fn finish(self) -> Digest {
        finish(self.state, &self.rest[..self.length as usize % BLOCK], self.length)
    }
}

pub fn sha256(message: &[u8]) -> Digest {
    let mut state = START;
    let rest = add_blocks(&mut state, message);
    finish(state, rest, message.len() as u64)
}

/// Hashes two messages in little more than the time of the longer one.
pub fn sha256_pair(a: &[u8], b: &[u8]) -> (Digest, Digest) {
    let both = a.len().min(b.len()) / BLOCK;
    let mut states = [START; 2];
    unsafe { native_sha256(states.as_mut_ptr(), [a.as_ptr(), b.as_ptr()].as_ptr(), both, 2) };
    let end = |mut state: [u32; 8], message: &[u8]| {
        let rest = add_blocks(&mut state, &message[both * BLOCK..]);
        finish(state, rest, message.len() as u64)
    };
    (end(states[0], a), end(states[1], b))
}

/// Tells whether the SHA instructions are in use.
pub fn is_fast() -> bool {
    unsafe { native_sha256_fast(0) != 0 }
}

/// For tests: from now on, this process does without the SHA instructions.
pub fn make_portable() {
    unsafe { native_sha256_fast(1) };
}

/// Hashes the whole blocks, and gives what is left.
fn add_blocks<'a>(state: &mut [u32; 8], bytes: &'a [u8]) -> &'a [u8] {
    let (whole, rest) = bytes.split_at(bytes.len() - bytes.len() % BLOCK);
    if !whole.is_empty() {
        unsafe { native_sha256(state, &whole.as_ptr(), whole.len() / BLOCK, 1) };
    }
    rest
}

/// Hashes the last one or two blocks: the rest, a one bit, zeros, and the message's length in bits.
fn finish(mut state: [u32; 8], rest: &[u8], length: u64) -> Digest {
    let mut last = [0; 2 * BLOCK];
    last[..rest.len()].copy_from_slice(rest);
    last[rest.len()] = 0x80;
    let size = if rest.len() < BLOCK - 8 { BLOCK } else { 2 * BLOCK };
    last[size - 8..size].copy_from_slice(&(length * 8).to_be_bytes());
    add_blocks(&mut state, &last[..size]);
    let mut digest = [0; 32];
    for (to, word) in digest.chunks_exact_mut(4).zip(&state) {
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
    fn check_vectors() {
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

    fn bytes(count: usize) -> Vec<u8> {
        (0..count).map(|i| (i * i / 7 + i) as u8).collect()
    }

    /// Each length around the block's borders, whole, in pieces, and as one of a pair.
    fn check_forms() -> Vec<Digest> {
        let all = bytes(400);
        let mut digests = Vec::new();
        for size in 0..all.len() {
            let whole = sha256(&all[..size]);
            for piece in [1, 63, 64, 65, 130] {
                let mut hash = Sha256::new();
                all[..size].chunks(piece).for_each(|part| hash.update(part));
                assert_eq!(hash.finish(), whole);
            }
            let other = &all[..(size * 7) % 400];
            assert_eq!(sha256_pair(&all[..size], other), (whole, sha256(other)));
            digests.push(whole);
        }
        digests
    }

    #[test]
    fn vectors() {
        check_vectors();
        make_portable();
        check_vectors();
    }

    #[test]
    fn both_ways_agree() {
        let fast = check_forms();
        make_portable();
        assert!(!is_fast());
        assert!(check_forms() == fast);
    }
}
