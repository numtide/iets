//! Large texts, lists and buffers that only views keep.
//!
//! `substring` and `tail` give a view, so one short part of a text would keep all of it. Nobody can read the rest. So what is left
//! of such an owner becomes a new object with the part that the views show. It starts inside of the old one, over dead content.

use std::ops::Range;

use super::area::Area;
use crate::heap::views::{FIRST_SPECIAL, LONG_LIST};
use crate::heap::{STRING_BYTES, at, header, text_words};
use crate::maps::HashMap;
use crate::word::*;

/// What a view shows of an owner without a mark: bytes of a text or words of a list, from its start.
#[derive(Clone)]
pub(super) struct Part {
    pub owner: Word,
    pub is_text: bool,
    pub units: Range<usize>,
}

/// By owner: whether it has a text, and what lies between the first and the last thing that a view shows.
#[derive(Default)]
pub(super) struct Cuts(HashMap<Word, (bool, Range<usize>)>);

/// By old owner: how many units after its start the new one starts.
pub(super) type Moves = HashMap<Word, u32>;

/// The words in a unit of an area.
const UNIT: usize = 2;

impl Cuts {
    /// Notes a part, and adds what is new to `new`. What lies between two parts counts, too.
    pub fn add(&mut self, part: Part, new: &mut Vec<Part>) {
        let Part { owner, is_text, units } = part;
        let Some((_, shown)) = self.0.get_mut(&owner) else {
            self.0.insert(owner, (is_text, units.clone()));
            return new.push(Part { owner, is_text, units });
        };
        for units in [units.start..shown.start, shown.end..units.end] {
            if !units.is_empty() {
                new.push(Part { owner, is_text, units });
            }
        }
        *shown = shown.start.min(units.start)..shown.end.max(units.end);
    }

    /// Gives each owner a mark, or makes the new one from it if that is much smaller. `size` gives the words of an object.
    pub unsafe fn end(self, objects: &Area, size: impl Fn(Word) -> usize) -> Moves {
        let mut moves = Moves::default();
        for (owner, (is_text, shown)) in self.0 {
            if objects.has(owner) {
                continue;
            }
            let mut words = size(owner);
            let (mut start, new) = if is_text { new_text(&shown) } else { new_list(&shown) };
            if new.words * 2 <= words {
                unsafe { new.write(at(owner).add(start * UNIT)) };
                words = new.words;
                moves.insert(owner, start as u32);
            } else {
                // The views may need its free room, and a copy would come soon.
                start = 0;
            }
            objects.mark::<false>(owner + start as u32);
            objects.cover::<false>(owner + start as u32, words.div_ceil(UNIT));
        }
        moves
    }
}

/// The first words of an object, and its size in words.
struct Head {
    words: usize,
    first: [u32; 3],
    count: usize,
}

impl Head {
    unsafe fn write(&self, object: *mut u32) {
        (0..self.count).for_each(|i| unsafe { *object.add(i) = self.first[i] });
    }
}

/// A string that starts so many units after the owner. It has these bytes of it, and up to 7 before them.
fn new_text(shown: &Range<usize>) -> (usize, Head) {
    let start = (shown.start - STRING_BYTES * 4) / (UNIT * 4);
    let len = (shown.end - (start * UNIT + STRING_BYTES) * 4) as u32;
    (start, Head { words: text_words(len), first: [header(Kind::Str, 0), 0, len], count: 3 })
}

/// The same for a list, with these words.
fn new_list(shown: &Range<usize>) -> (usize, Head) {
    let is_long = shown.len() >= FIRST_SPECIAL as usize - 1;
    let head = if is_long { 2 } else { 1 };
    let start = (shown.start - head) / UNIT;
    let first = start * UNIT + head;
    let len = (shown.end - first) as u32;
    let words = head + len as usize;
    // One item can be there that no view shows. It has no mark.
    let count = head + (first != shown.start) as usize;
    let first = if is_long { [header(Kind::List, LONG_LIST), len, NULL] } else { [header(Kind::List, len), NULL, 0] };
    (start, Head { words, first, count })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_owner_has_what_the_views_show() {
        for (from, to) in [(12, 200), (13, 141), (19, 150), (20, 150), (1000, 1128)] {
            let (start, head) = new_text(&(from..to));
            let content = (start * UNIT + STRING_BYTES) * 4;
            assert!(content <= from && from - content < 8, "{from}");
            assert_eq!(content + head.first[2] as usize, to);
        }
        for (from, to) in [(1, 20), (2, 20), (3, 40), (4, 40), (5, 21), (9, 1 << 23), (10, 1 << 24), (11, 1 << 24)] {
            let (start, head) = new_list(&(from..to));
            assert!(start * UNIT + head.count == from, "{from}..{to}");
            assert_eq!(start * UNIT + head.words, to);
        }
    }

    #[test]
    fn a_part_is_new_once() {
        let (mut cuts, mut new) = (Cuts::default(), Vec::new());
        let mut add = |units| {
            cuts.add(Part { owner: 9, is_text: false, units }, &mut new);
            new.drain(..).map(|part| part.units).collect::<Vec<_>>()
        };
        assert_eq!(add(10..20), vec![10..20]);
        assert_eq!(add(12..20), []);
        assert_eq!(add(30..31), vec![20..31]);
        assert_eq!(add(5..40), [5..10, 31..40]);
    }
}
