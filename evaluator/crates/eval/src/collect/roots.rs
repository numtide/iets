//! The places outside of the new part of the heap that have a word of it.

use std::ops::Range;

use super::team::Crew;
use crate::word::Word;

/// Neighbours are one run, because a list in the old part can have millions of new items.
#[derive(Clone, Copy)]
struct Run {
    first: *mut Word,
    count: usize,
}

// SAFETY: only the thread that has the run writes to its places. See `mark.rs` for the time before the move.
unsafe impl Send for Run {}
unsafe impl Sync for Run {}

impl Run {
    fn end(&self) -> *mut Word {
        self.first.wrapping_add(self.count)
    }

    fn places(self) -> impl Iterator<Item = *mut Word> {
        (0..self.count).map(move |i| self.first.wrapping_add(i))
    }
}

/// A place can be here twice.
#[derive(Default)]
pub(super) struct Roots {
    runs: Vec<Run>,
    count: usize,
}

impl Roots {
    #[inline(always)]
    pub fn push(&mut self, place: *mut Word) {
        self.count += 1;
        match self.runs.last_mut() {
            Some(last) if last.end() == place => last.count += 1,
            _ => self.runs.push(Run { first: place, count: 1 }),
        }
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn append(&mut self, mut others: Roots) {
        self.count += others.count;
        self.runs.append(&mut others.runs);
    }

    /// Has each place once: it would get a wrong word if it came two times.
    pub fn sorted(self) -> SortedRoots {
        let mut runs = self.runs;
        runs.sort_unstable_by_key(|run| run.first);
        let mut end = std::ptr::null_mut();
        for run in &mut runs {
            let last = run.end().max(end);
            let first = run.first.max(end);
            // SAFETY: both are in the run, or both are the end of the runs before it.
            *run = Run { first, count: unsafe { last.offset_from_unsigned(first) } };
            end = last;
        }
        SortedRoots { runs, count: self.count }
    }
}

pub(super) struct SortedRoots {
    runs: Vec<Run>,
    count: usize,
}

impl SortedRoots {
    /// The places from `from` on.
    pub fn after(&self, from: *mut Word) -> impl Iterator<Item = *mut Word> {
        let first = self.runs.partition_point(|run| run.end() <= from);
        self.runs[first..].iter().flat_map(|run| run.places()).skip_while(move |&place| place < from)
    }

    /// Changes the words of all places.
    pub unsafe fn change(&self, crew: Crew, change: impl Fn(Word) -> Word + Sync) {
        const PART: usize = 1 << 10;
        const MANY: usize = 1 << 16;
        let crew = if self.count < MANY { Crew { count: 1, ..crew } } else { crew };
        crew.each(self.runs.len().div_ceil(PART), |i| {
            let part: Range<usize> = i * PART..((i + 1) * PART).min(self.runs.len());
            for place in self.runs[part].iter().flat_map(|run| run.places()) {
                // SAFETY: a place that a marker has read, and it is here once.
                unsafe { *place = change(*place) };
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_place_changes_once() {
        let mut words: Vec<Word> = (0..100).collect();
        let first = words.as_mut_ptr();
        let (mut roots, mut others) = (Roots::default(), Roots::default());
        let place = |i: usize| first.wrapping_add(i);
        (10..20).for_each(|i| roots.push(place(i)));
        [5, 90, 12, 12].into_iter().for_each(|i| roots.push(place(i)));
        (15..30).for_each(|i| others.push(place(i)));
        roots.append(others);
        assert_eq!((roots.count(), roots.runs.len()), (29, 6));
        let roots = roots.sorted();
        assert_eq!(roots.after(place(27)).collect::<Vec<_>>(), [27, 28, 29, 90].map(place));
        for crew in [1, 3] {
            unsafe { roots.change(Crew { count: crew, near: None }, |w| w + 1000) };
        }
        let changed: Vec<Word> = (0..100).filter(|&i| words[i as usize] == i + 2000).collect();
        assert_eq!(changed, [5].into_iter().chain(10..30).chain([90]).collect::<Vec<_>>());
    }
}
