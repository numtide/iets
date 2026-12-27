//! The numbers that the host has for cells and values of this evaluator. All other code of `host` gets a word only from here.

use native::host::layout::{CORE, Ref};

use crate::word::*;

#[derive(Default)]
pub(super) struct Numbers;

impl Numbers {
    /// It is never 0.
    pub fn number(&self, word: Word) -> Ref {
        Ref { id: 1 << 32 | word as u64, side: CORE, zero: 0 }
    }

    pub fn word(&self, id: u64) -> Word {
        id as Word
    }
}
