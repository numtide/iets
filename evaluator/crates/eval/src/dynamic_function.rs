//! Names of the functions that are the value of a dynamic name.
//!
//! In `{ ${n} = x: x; }` Nix gives the function its name when it makes the set. The name belongs to the code, so the last set
//! that was made gives the name to the functions of all these sets. A helper gives no name: see `early.rs`.

use crate::code::{Code, Unit};
use crate::vm::Vm;
use crate::word::*;

/// In place of the name in `Code::names` and `Late::name`.
pub(crate) const NAMED_LATER: Sym = NONE - 1;

impl Code {
    /// The name of a function after a sequential evaluation. See `Vm::function_name`.
    pub fn name_of(&self, body: BodyId) -> Option<Sym> {
        let name = self.first_name_of(body)?;
        if name == NAMED_LATER { self.blocks.later_names.get(self.value_of_name(body) as u64) } else { Some(name) }
    }

    /// The name that the compiler gave.
    pub(crate) fn first_name_of(&self, body: BodyId) -> Option<Sym> {
        let Unit { name, name_end, .. } = self.units.get(self.unit_of_body(body)?);
        self.name_between(name, name_end, body)
    }

    /// As `first_name_of`, for a body whose name lies in this part of `names`.
    pub(crate) fn name_between(&self, first: u32, end: u32, body: BodyId) -> Option<Sym> {
        let names = self.names.part(first, end - first);
        names.binary_search_by_key(&body, |entry| entry.0).ok().map(|at| names[at].1)
    }

    /// The thunk that makes this function. The compiler ends a function, then the function around it, then the thunk.
    fn value_of_name(&self, function: BodyId) -> BodyId {
        let Unit { body_end, of, .. } = self.units.get(self.unit_of_body(function).expect("a unit"));
        let outer = (function + 1..body_end).find(|&body| self.first_name_of(body) != Some(NAMED_LATER));
        outer.unwrap_or_else(|| self.lates.get(of.late).body)
    }
}

impl Vm {
    /// The name of a function, as errors show it. `x: { a }: b` has two functions with one name.
    pub fn function_name(&mut self, body: BodyId) -> Option<Sym> {
        let name = self.code.first_name_of(body)?;
        if name != NAMED_LATER {
            return Some(name);
        }
        self.need_main().ok()?;
        let _lock = self.code.blocks.lock();
        self.code.name_of(body)
    }

    /// `cell` is the new value of `name`.
    #[cold]
    #[inline(never)]
    pub(crate) fn name_dynamic_function(&mut self, cell: Word, name: Sym) {
        let Some(body) = self.heap.waiting_body(cell) else { return };
        if self.is_helper() { self.note_function_ahead(body, name) } else { self.name_function(body, name) }
    }

    pub(crate) fn name_function(&mut self, body: BodyId, name: Sym) {
        let _lock = self.code.blocks.lock();
        self.code.blocks.later_names.set(body as u64, name);
    }
}
