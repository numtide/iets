//! BLAKE3 without a key, from the paper: https://github.com/BLAKE3-team/BLAKE3-specs

const CHUNK: usize = 1024;
const BLOCK: usize = 64;

const CHUNK_START: u32 = 1;
const CHUNK_END: u32 = 2;
const PARENT: u32 = 4;
const ROOT: u32 = 8;

const START: [u32; 8] =
    [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
const ORDER: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

/// The input of the last compression of a node. It waits, because the root node needs another flag.
struct Node {
    chain: [u32; 8],
    block: [u32; 16],
    counter: u64,
    length: u32,
    flags: u32,
}

fn mix(v: &mut [u32; 16], [a, b, c, d]: [usize; 4], x: u32, y: u32) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(12);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(7);
}

impl Node {
    fn compress(&self, more_flags: u32) -> [u32; 8] {
        let mut v = [0; 16];
        v[..8].copy_from_slice(&self.chain);
        v[8..12].copy_from_slice(&START[..4]);
        v[12] = self.counter as u32;
        v[13] = (self.counter >> 32) as u32;
        v[14] = self.length;
        v[15] = self.flags | more_flags;
        let mut m = self.block;
        for _ in 0..7 {
            for i in 0..4 {
                mix(&mut v, [i, 4 + i, 8 + i, 12 + i], m[2 * i], m[2 * i + 1]);
            }
            for i in 0..4 {
                mix(&mut v, [i, 4 + (i + 1) % 4, 8 + (i + 2) % 4, 12 + (i + 3) % 4], m[8 + 2 * i], m[9 + 2 * i]);
            }
            m = ORDER.map(|from| m[from]);
        }
        std::array::from_fn(|i| v[i] ^ v[i + 8])
    }
}

fn chunk(bytes: &[u8], counter: u64) -> Node {
    let last = bytes.len().saturating_sub(1) / BLOCK;
    let mut chain = START;
    for i in 0.. {
        let part = &bytes[i * BLOCK..bytes.len().min((i + 1) * BLOCK)];
        let mut padded = [0; BLOCK];
        padded[..part.len()].copy_from_slice(part);
        let flags = if i == 0 { CHUNK_START } else { 0 } | if i == last { CHUNK_END } else { 0 };
        let block = super::blocks::words(&padded, u32::from_le_bytes);
        let node = Node { chain, block, counter, length: part.len() as u32, flags };
        if i == last {
            return node;
        }
        chain = node.compress(0);
    }
    unreachable!()
}

fn parent(left: [u32; 8], right: [u32; 8]) -> Node {
    let mut block = [0; 16];
    block[..8].copy_from_slice(&left);
    block[8..].copy_from_slice(&right);
    Node { chain: START, block, counter: 0, length: BLOCK as u32, flags: PARENT }
}

pub struct Blake3 {
    /// The bytes since the last chunk that has another chunk after it.
    rest: Vec<u8>,
    chunks: u64,
    /// The roots of the whole trees so far, the largest one first.
    trees: Vec<[u32; 8]>,
}

impl Blake3 {
    pub fn new() -> Blake3 {
        Blake3 { rest: Vec::with_capacity(CHUNK), chunks: 0, trees: Vec::new() }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.rest.len() == CHUNK {
                self.end_chunk();
            }
            let (part, others) = bytes.split_at(bytes.len().min(CHUNK - self.rest.len()));
            self.rest.extend_from_slice(part);
            bytes = others;
        }
    }

    fn end_chunk(&mut self) {
        let mut tree = chunk(&self.rest, self.chunks).compress(0);
        self.rest.clear();
        self.chunks += 1;
        for _ in 0..self.chunks.trailing_zeros() {
            tree = parent(self.trees.pop().expect("a tree of this size"), tree).compress(0);
        }
        self.trees.push(tree);
    }

    pub fn finish(self, out: &mut [u8]) {
        let mut node = chunk(&self.rest, self.chunks);
        for &tree in self.trees.iter().rev() {
            node = parent(tree, node.compress(0));
        }
        for (to, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(node.compress(ROOT)) {
            *to = word.to_le_bytes();
        }
    }
}
