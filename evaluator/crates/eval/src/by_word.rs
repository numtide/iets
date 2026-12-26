//! What a thread remembers about words, only to be faster.

use crate::drv::Long;
use crate::set::Found;
use crate::word::Word;

/// Tables with words in them or as their keys. A new one goes here and nowhere else, because a collection and the way back to an
/// older heap know only this struct. A thread without a turn has empty ones: see `team::Caches`.
#[derive(Default)]
pub(crate) struct ByWord {
    /// The last texts, by their `sample`, or 0.
    pub texts: Vec<Word>,
    /// The last searches in overlays.
    pub searches: Vec<Found>,
    /// The hashes of long strings.
    pub hashes: Vec<Long>,
}

impl ByWord {
    pub fn new() -> ByWord {
        ByWord { texts: crate::heap::no_texts(), searches: crate::set::no_searches(), hashes: Vec::new() }
    }

    /// `renew` gives the new word of what is live.
    pub fn move_words(&mut self, renew: &dyn Fn(Word) -> Option<Word>) {
        let ByWord { texts, searches, hashes } = self;
        for text in texts.iter_mut().filter(|text| **text != 0) {
            *text = renew(*text).unwrap_or(0);
        }
        searches.iter_mut().for_each(|found| found.overlay = 0);
        hashes.clear();
    }
}
