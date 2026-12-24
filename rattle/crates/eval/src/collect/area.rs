//! What is live in the new part of the objects or of the thunks, and where it goes.
//!
//! A unit has 8 bytes, as a step of a word. All live units move down over the dead ones and keep their order, so the new place
//! of a unit is the number of live units before it.

use crate::word::Word;

/// 64 units.
#[derive(Clone, Copy)]
struct Block {
    /// A bit for each unit where something live starts.
    starts: u64,
    /// A bit for each live unit.
    live: u64,
}

const STARTS: usize = 0;
const LIVE: usize = 1;

pub(super) struct Area {
    /// Everything before this word stays as it is.
    pub first: Word,
    pub end: Word,
    /// `STARTS` and `LIVE` of each block. A vector of arrays costs nothing for blocks that nobody touches.
    blocks: Vec<[u64; 2]>,
    /// How many live units are before each block.
    before: Vec<u32>,
}

/// The lowest `n` bits.
#[inline(always)]
fn low_bits(n: usize) -> u64 {
    if n >= 64 { !0 } else { (1 << n) - 1 }
}

impl Area {
    pub fn new(first: Word, end: Word) -> Area {
        // One block more, so that `units` finds an end.
        let count = (end - first) as usize / 64 + 2;
        Area { first, end, blocks: vec![[0; 2]; count], before: Vec::new() }
    }

    #[inline(always)]
    fn place(&self, w: Word) -> (usize, usize) {
        let unit = (w - self.first) as usize;
        (unit / 64, unit % 64)
    }

    #[inline(always)]
    fn block(&self, i: usize) -> Block {
        let block = self.blocks[i];
        Block { starts: block[STARTS], live: block[LIVE] }
    }

    #[inline(always)]
    pub fn has(&self, w: Word) -> bool {
        let (block, bit) = self.place(w);
        self.blocks[block][STARTS] >> bit & 1 != 0
    }

    /// True if it had no mark.
    #[inline(always)]
    pub fn mark(&mut self, w: Word) -> bool {
        let (block, bit) = self.place(w);
        let starts = &mut self.blocks[block][STARTS];
        let old = *starts;
        *starts = old | 1 << bit;
        *starts != old
    }

    /// Says how many units something has. Without a call, it has none.
    #[inline(always)]
    pub fn cover(&mut self, w: Word, mut units: usize) {
        let (mut block, mut bit) = self.place(w);
        while units != 0 {
            let here = units.min(64 - bit);
            self.blocks[block][LIVE] |= low_bits(here) << bit;
            units -= here;
            (block, bit) = (block + 1, 0);
        }
    }

    /// After this, `forward` has the answers. The result is the new end.
    pub fn plan(&mut self) -> Word {
        let mut count = 0;
        self.before.reserve_exact(self.blocks.len());
        for block in &self.blocks {
            self.before.push(count);
            count += block[LIVE].count_ones();
        }
        self.first + count
    }

    /// The new word of something live.
    #[inline(always)]
    pub fn forward(&self, w: Word) -> Word {
        let (block, bit) = self.place(w);
        self.first + self.before[block] + (self.blocks[block][LIVE] & low_bits(bit)).count_ones()
    }

    /// Calls `run` for all that is live, in order, with its word, its new word and its units.
    #[inline(always)]
    pub fn each(&self, mut run: impl FnMut(Word, Word, usize)) {
        for i in 0..self.blocks.len() {
            let Block { mut starts, live } = self.block(i);
            let base = self.first + (i * 64) as u32;
            while starts != 0 {
                let bit = starts.trailing_zeros();
                starts &= starts - 1;
                let to = self.first + self.before[i] + (live & low_bits(bit as usize)).count_ones();
                // Up to the next start or the first dead unit.
                let end = (!live >> bit).trailing_zeros().min(starts.trailing_zeros() - bit);
                let units = if bit + end < 64 { end as usize } else { self.units_from(i, bit as usize) };
                run(base + bit, to, units);
            }
        }
    }

    /// The units of something that goes on in the next block.
    fn units_from(&self, block: usize, bit: usize) -> usize {
        let mut units = 64 - bit;
        for i in block + 1.. {
            let Block { starts, live } = self.block(i);
            let end = (starts | !live).trailing_zeros() as usize;
            units += end;
            if end < 64 {
                break;
            }
        }
        units
    }
}

#[cfg(test)]
mod tests {
    use super::Area;

    #[test]
    fn live_units_move_down() {
        let mut area = Area::new(1000, 2000);
        let live = [(1000, 1), (1003, 2), (1060, 200), (1260, 4), (1300, 64), (1999, 1)];
        for (w, units) in live {
            assert!(area.mark(w) && !area.mark(w) && area.has(w));
            area.cover(w, units);
        }
        assert!(!area.has(1001));
        assert_eq!(area.plan(), 1272);
        let mut found = Vec::new();
        area.each(|w, to, units| {
            assert_eq!(to, area.forward(w));
            found.push((w, to, units));
        });
        let expected =
            [(1000, 1000, 1), (1003, 1001, 2), (1060, 1003, 200), (1260, 1203, 4), (1300, 1207, 64), (1999, 1271, 1)];
        assert_eq!(found, expected);
    }
}
