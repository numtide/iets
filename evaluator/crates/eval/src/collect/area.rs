//! What is live in the new part of the objects or of the thunks, and where it goes.
//!
//! A unit has 8 bytes, as a step of a word. All live units move down over the dead ones and keep their order, so the new place
//! of a unit is the number of live units before it.
//!
//! With `MANY`, several threads mark at the same time.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::word::Word;

/// The numbers of 64 units: a bit for each one where something live starts, and a bit for each live one. After `plan`, the first
/// number is how many live units are before them.
type Block = [u64; 2];
const STARTS: usize = 0;
const BEFORE: usize = 0;
const LIVE: usize = 1;

const BLOCK_UNITS: usize = 64;
/// So many blocks, 512 KiB of the heap, are one job for a thread that moves the live units.
const REGION: usize = 1 << 10;

pub(super) struct Area {
    /// Everything before this word stays as it is.
    pub first: Word,
    pub end: Word,
    /// A vector of arrays costs nothing for blocks that nobody touches.
    blocks: Vec<Block>,
    /// The numbers change through this pointer only.
    place: *mut u64,
}

// SAFETY: several threads change the numbers with `MANY` only.
unsafe impl Sync for Area {}

/// The lowest `n` bits.
#[inline(always)]
fn low_bits(n: usize) -> u64 {
    if n >= BLOCK_UNITS { !0 } else { (1 << n) - 1 }
}

/// What is live in some blocks of an area.
#[derive(Clone, Copy, Default)]
pub(super) struct Count {
    /// The first unit where something starts, from the start of the area, or `NONE`.
    start: u32,
    /// The live units before `start`, which belong to something that starts in an earlier region, and all of them.
    tail: u32,
    live: u32,
}

const NONE: u32 = u32::MAX;

/// Where the things go that start in a region. All numbers are units from the start of the area.
#[derive(Clone)]
pub(super) struct Region {
    pub start: usize,
    pub to: Range<usize>,
    /// The live units before the region.
    before: u32,
}

impl Area {
    pub fn new(first: Word, end: Word) -> Area {
        // One block more, so that a search for a dead unit finds one.
        let count = (end - first) as usize / BLOCK_UNITS + 2;
        let mut blocks = vec![[0; 2]; count];
        let place = blocks.as_mut_ptr().cast();
        Area { first, end, blocks, place }
    }

    #[inline(always)]
    pub fn contains(&self, w: Word) -> bool {
        w.wrapping_sub(self.first) < self.end - self.first
    }

    #[inline(always)]
    fn place(&self, w: Word) -> (usize, usize) {
        debug_assert!(self.contains(w), "the word {w:#x}");
        let unit = (w - self.first) as usize;
        (unit / BLOCK_UNITS, unit % BLOCK_UNITS)
    }

    #[inline(always)]
    fn at(&self, block: usize, which: usize) -> *mut u64 {
        debug_assert!(block < self.blocks.len());
        // SAFETY: a block of this area.
        unsafe { self.place.add(block * 2 + which) }
    }

    #[inline(always)]
    fn read(&self, block: usize, which: usize) -> u64 {
        // SAFETY: as in `at`. Another thread can change it now.
        unsafe { (*(self.at(block, which) as *const AtomicU64)).load(Ordering::Relaxed) }
    }

    /// Adds bits, and gives the old number.
    #[inline(always)]
    fn add<const MANY: bool>(&self, block: usize, which: usize, bits: u64) -> u64 {
        // SAFETY: as in `at`.
        unsafe {
            let number = self.at(block, which);
            if MANY {
                return (*(number as *const AtomicU64)).fetch_or(bits, Ordering::Relaxed);
            }
            let old = *number;
            *number = old | bits;
            old
        }
    }

    /// Before `plan`: whether something has a mark.
    #[inline(always)]
    pub fn has(&self, w: Word) -> bool {
        let (block, bit) = self.place(w);
        self.read(block, STARTS) >> bit & 1 != 0
    }

    /// True if it had no mark.
    #[inline(always)]
    pub fn mark<const MANY: bool>(&self, w: Word) -> bool {
        if MANY && self.has(w) {
            return false;
        }
        let (block, bit) = self.place(w);
        self.add::<MANY>(block, STARTS, 1 << bit) >> bit & 1 == 0
    }

    /// Says how many units something has. Without a call, it has none.
    #[inline(always)]
    pub fn cover<const MANY: bool>(&self, w: Word, mut units: usize) {
        let (mut block, mut bit) = self.place(w);
        while units != 0 {
            let here = units.min(BLOCK_UNITS - bit);
            self.add::<MANY>(block, LIVE, low_bits(here) << bit);
            units -= here;
            (block, bit) = (block + 1, 0);
        }
    }

    pub fn regions(&self) -> usize {
        self.blocks.len().div_ceil(REGION)
    }

    fn blocks_of(&self, region: usize) -> Range<usize> {
        region * REGION..((region + 1) * REGION).min(self.blocks.len())
    }

    /// The first step of a plan, for each region in any order.
    pub fn count(&self, region: usize) -> Count {
        let mut found = Count { start: NONE, tail: 0, live: 0 };
        for block in self.blocks_of(region) {
            let (starts, live) = (self.read(block, STARTS), self.read(block, LIVE));
            if found.start == NONE && starts != 0 {
                let bit = starts.trailing_zeros();
                found.start = (block * BLOCK_UNITS) as u32 + bit;
                found.tail = found.live + (live & low_bits(bit as usize)).count_ones();
            }
            found.live += live.count_ones();
        }
        found
    }

    /// The second step, for one thread. It returns the new end, too.
    pub fn plan(&self, counts: &[Count]) -> (Vec<Region>, Word) {
        let mut live = 0;
        let mut regions: Vec<Region> = Vec::with_capacity(counts.len());
        for count in counts {
            let to = (live + count.tail) as usize;
            let start = if count.start == NONE { usize::MAX } else { count.start as usize };
            regions.push(Region { start, to: to..to, before: live });
            live += count.live;
        }
        let mut end = live as usize;
        for region in regions.iter_mut().rev() {
            region.to.end = end;
            // A region where nothing starts moves nothing.
            region.to.start = if region.start == usize::MAX { end } else { region.to.start };
            end = region.to.start;
        }
        (regions, self.first + live)
    }

    /// The last step, for each region in any order. After it, `forward` has the answers, and nobody may ask for a mark.
    pub fn number(&self, regions: &[Region], region: usize) {
        let mut before = regions[region].before as u64;
        for block in self.blocks_of(region) {
            // SAFETY: only this thread has the region.
            unsafe { *self.at(block, BEFORE) = before };
            before += self.read(block, LIVE).count_ones() as u64;
        }
    }

    /// The new word of something live.
    #[inline(always)]
    pub fn new_word(&self, w: Word) -> Option<Word> {
        let unit = w.wrapping_sub(self.first) as usize;
        let (block, bit) = (unit / BLOCK_UNITS, unit % BLOCK_UNITS);
        if block >= self.blocks.len() {
            return None;
        }
        // SAFETY: as in `at`. Nobody changes a number after `plan`.
        let (before, live) = unsafe { (*self.at(block, BEFORE), *self.at(block, LIVE)) };
        (live >> bit & 1 != 0).then(|| self.first + before as u32 + (live & low_bits(bit)).count_ones())
    }

    /// The new word of the first live unit from this one on. `end` is the new end of all.
    pub fn new_place(&self, w: Word, end: Word) -> Word {
        if w < self.first {
            return w;
        }
        let (block, bit) = ((w - self.first) as usize / BLOCK_UNITS, (w - self.first) as usize % BLOCK_UNITS);
        if block >= self.blocks.len() {
            return end;
        }
        // SAFETY: as in `new_word`.
        let before = unsafe { *self.at(block, BEFORE) };
        self.first + before as u32 + (self.read(block, LIVE) & low_bits(bit)).count_ones()
    }

    /// The first live unit from this one on, or `end`, which is the end of a region.
    #[inline(always)]
    fn next_live(&self, unit: usize, end: usize) -> usize {
        let (mut block, bit) = (unit / BLOCK_UNITS, unit % BLOCK_UNITS);
        let mut live = self.read(block, LIVE) >> bit << bit;
        while live == 0 {
            block += 1;
            if block * BLOCK_UNITS >= end {
                return end;
            }
            live = self.read(block, LIVE);
        }
        block * BLOCK_UNITS + live.trailing_zeros() as usize
    }

    /// Calls `run` for all that starts in a region, in order, with its word and its new word. `run` returns the units.
    #[inline(always)]
    pub fn each(&self, regions: &[Region], region: usize, mut run: impl FnMut(Word, Word) -> usize) {
        let Region { start, ref to, .. } = regions[region];
        let end = self.blocks_of(region).end * BLOCK_UNITS;
        let (mut unit, mut to) = (start, self.first + to.start as u32);
        while unit < end {
            let units = run(self.first + unit as u32, to);
            to += units as u32;
            unit += units;
            if unit < end {
                unit = self.next_live(unit, end);
            }
        }
    }

    /// So many regions have to move before this one can.
    pub fn regions_before(&self, regions: &[Region], region: usize) -> usize {
        let Region { start, ref to, .. } = regions[region];
        if to.is_empty() || to.start == start {
            0
        } else {
            region.min((to.end.min(start) - 1) / (REGION * BLOCK_UNITS) + 1)
        }
    }

    /// Calls `run` for all live units of what starts in a region: where some of them follow each other, where they go, and how
    /// many they are.
    #[inline(always)]
    pub fn runs(&self, regions: &[Region], region: usize, mut run: impl FnMut(Word, Word, usize)) {
        let Region { start, ref to, .. } = regions[region];
        let (mut unit, mut to, end) = (start, to.start, to.end);
        while to < end {
            let units = self.live_units(unit, end - to);
            if unit != to {
                run(self.first + unit as u32, self.first + to as u32, units);
            }
            to += units;
            unit += units;
            if to < end {
                unit = self.next_live(unit, usize::MAX);
            }
        }
    }

    /// How many live units follow each other from this one on, and at most `most`.
    #[inline(always)]
    fn live_units(&self, unit: usize, most: usize) -> usize {
        let (block, bit) = (unit / BLOCK_UNITS, unit % BLOCK_UNITS);
        let mut units = (!(self.read(block, LIVE) >> bit)).trailing_zeros() as usize;
        if units == BLOCK_UNITS - bit {
            let mut block = block + 1;
            while units < most {
                let live = (!self.read(block, LIVE)).trailing_zeros() as usize;
                units += live;
                if live < BLOCK_UNITS {
                    break;
                }
                block += 1;
            }
        }
        units.min(most)
    }
}

#[cfg(test)]
mod tests {
    use super::Area;

    fn moved<const MANY: bool>(live: &[(u32, usize)], end: u32) -> (Vec<(u32, u32, usize)>, u32) {
        let area = Area::new(1000, end);
        for &(w, units) in live {
            assert!(area.mark::<MANY>(w) && !area.mark::<MANY>(w) && area.has(w));
            area.cover::<MANY>(w, units);
        }
        assert!(!area.has(1001));
        let counts: Vec<_> = (0..area.regions()).map(|region| area.count(region)).collect();
        let (regions, end) = area.plan(&counts);
        (0..area.regions()).for_each(|region| area.number(&regions, region));
        let mut found = Vec::new();
        for region in 0..area.regions() {
            let count = found.len();
            area.each(&regions, region, |w, to| {
                assert_eq!(Some(to), area.new_word(w));
                let units = live.iter().find(|live| live.0 == w).expect("something that starts here").1;
                found.push((w, to, units));
                units
            });
            if let (Some(first), Some(last)) = (found.get(count), found.last()) {
                assert_eq!(regions[region].to, first.1 as usize - 1000..last.1 as usize + last.2 - 1000);
            }
        }
        let mut runs = vec![None; (end - 1000) as usize];
        for region in 0..area.regions() {
            area.runs(&regions, region, |from, to, units| {
                (0..units).for_each(|i| runs[to as usize - 1000 + i] = Some(from as usize + i));
            });
        }
        let units = found.iter().flat_map(|&(w, _, units)| (0..units).map(move |i| w as usize + i));
        // What stays at its place has no run.
        assert!(units.zip(0..).all(|(from, to)| runs[to] == (from != to + 1000).then_some(from)));
        assert!((0..area.regions()).all(|region| area.regions_before(&regions, region) <= region));
        (found, end)
    }

    #[test]
    fn live_units_move_down() {
        let live = [(1000, 1), (1003, 2), (1060, 200), (1260, 4), (1300, 64), (1999, 1)];
        let expected =
            [(1000, 1000, 1), (1003, 1001, 2), (1060, 1003, 200), (1260, 1203, 4), (1300, 1207, 64), (1999, 1271, 1)];
        assert_eq!(moved::<false>(&live, 2000), (expected.to_vec(), 1272));
        assert_eq!(moved::<true>(&live, 2000), (expected.to_vec(), 1272));
    }

    #[test]
    fn something_can_end_in_another_region() {
        // A region has 65,536 units.
        let live = [(1000, 1), (60_000, 200_000), (300_000, 3), (400_000, 1)];
        let expected = [(1000, 1000, 1), (60_000, 1001, 200_000), (300_000, 201_001, 3), (400_000, 201_004, 1)];
        assert_eq!(moved::<true>(&live, 500_000), (expected.to_vec(), 201_005));
    }
}
