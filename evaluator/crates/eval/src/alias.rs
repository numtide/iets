//! Names that share one cell in Nix.
//!
//! In `let a = b; b = x: x; in` Nix fills the slots in the order of its symbols. If it fills the slot of `b` first, `a` gets
//! the cell of `b`. If not, `a` gets a new cell. `[ a ] == [ b ]` and a printer show the difference. The compiler does not
//! know this order (see `rank.rs`), so `a` always gets a thunk, whose code is `ALIAS`. `Vm::shared_cell` finds the cell that
//! Nix has.

use crate::code::op;
use crate::maps::HashMap;
use crate::vm::Vm;
use crate::word::*;

/// A thunk with `ALIAS` that ran.
#[derive(Clone, Copy)]
struct Alias {
    /// What the slot of the other name had.
    target: Word,
    pc: u32,
}

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Aliases {
    /// The thunks that are not in `known`.
    new: Vec<(Word, Alias)>,
    known: HashMap<Word, Alias>,
}

impl Aliases {
    /// The targets of the thunks that are live.
    pub(crate) fn targets(&mut self, is_live: impl Fn(Word) -> bool) -> Vec<Word> {
        self.known.extend(self.new.drain(..));
        self.known.iter().filter(|(thunk, _)| is_live(**thunk)).map(|(_, alias)| alias.target).collect()
    }

    /// `renew` gives the new word of what is live.
    pub(crate) fn move_words(&mut self, renew: &dyn Fn(Word) -> Option<Word>) {
        self.known.extend(self.new.drain(..));
        let known = std::mem::take(&mut self.known).into_iter();
        let moved = known
            .filter_map(|(thunk, Alias { target, pc })| Some((renew(thunk)?, Alias { target: renew(target)?, pc })));
        self.known = moved.collect();
    }

    fn find(&mut self, thunk: Word) -> Option<Alias> {
        self.known.extend(self.new.drain(..));
        self.known.get(&thunk).copied()
    }
}

impl Vm {
    /// `pc` is the `ALIAS` that runs for `thunk`.
    #[inline(always)]
    pub(crate) fn note_alias(&mut self, thunk: Word, target: Word, pc: u32) {
        let _lock = self.aliases.lock();
        self.aliases.new.push((thunk, Alias { target, pc }));
    }

    /// The cell that Nix has in the place of this one.
    pub(crate) fn shared_cell(&mut self, mut cell: Word) -> Word {
        while let Some(Alias { target, pc }) = self.alias_of(cell) {
            let (name, other) = (self.code.word(pc + 4), self.code.word(pc + 8));
            if name == other || self.first_made(&[name, other]) != Some(other) {
                break;
            }
            cell = target;
        }
        cell
    }

    /// Whether the current error came because this cell needed its own value. For Nix, it does not run any more.
    pub(crate) fn needed_itself(&mut self, cell: Word) -> bool {
        self.error.cycle != NONE && self.shared_cell(self.error.cycle) == cell
    }

    /// Whether `thunk` waits at `pc` for the other name, and Nix has no thunk there. Then the error is where `thunk` is needed.
    pub(crate) fn is_extra_step(&mut self, thunk: Word, pc: u32) -> bool {
        self.alias_of(thunk).is_some_and(|alias| alias.pc + 12 == pc) && self.shared_cell(thunk) != thunk
    }

    /// Whether Nix can have a value where this cell waits.
    pub(crate) fn is_late_or_alias(&self, cell: Word) -> bool {
        self.heap.waiting_body(cell).is_some_and(|body| {
            self.code.late_of(body).is_some() || self.code.word(self.code.body(body).pc) & 0xFF == op::ALIAS
        })
    }

    fn alias_of(&mut self, cell: Word) -> Option<Alias> {
        if !is_thunk(cell) {
            return None;
        }
        let Some(body) = self.heap.waiting_body(cell) else {
            let _lock = self.aliases.lock();
            return self.aliases.find(cell);
        };
        let pc = self.code.body(body).pc;
        let word = self.code.word(pc);
        if word & 0xFF != op::ALIAS {
            return None;
        }
        self.heap.slot_of_waiting(cell, word >> 8).map(|target| Alias { target, pc })
    }

    /// Whether Nix has the same cell in both places if its symbols have the right order.
    pub(crate) fn can_be_one_cell(&mut self, x: Word, y: Word) -> bool {
        self.last_target(x) == self.last_target(y)
    }

    fn last_target(&mut self, mut cell: Word) -> Word {
        while let Some(Alias { target, .. }) = self.alias_of(cell) {
            cell = target;
        }
        cell
    }

    /// Whether Nix has the same cell in both places. The values of both cells are there, and they are the same word.
    #[cold]
    #[inline(never)]
    pub(crate) fn is_one_cell(&mut self, x: Word, y: Word) -> bool {
        self.shared_cell(x) == self.shared_cell(y)
    }
}
