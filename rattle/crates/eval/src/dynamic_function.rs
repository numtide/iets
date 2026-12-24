//! Names of the functions that are the value of a dynamic name.
//!
//! In `{ ${n} = x: x; }` Nix gives the function its name when it makes the set. The name belongs to the code, so the last set
//! that was made gives the name to the functions of all these sets.

use crate::code::Code;
use crate::vm::Vm;
use crate::word::*;

/// In place of the name in `Code::names` and `Late::name`.
pub(crate) const NAMED_LATER: Sym = NONE - 1;

/// In place of the name in `Code::later_names`: sets with several names were made, and nobody knows which one was the last.
const ONE_OF_MANY: Sym = NONE - 2;

impl Code {
    /// The name of a function after a sequential evaluation. See `Vm::function_name`.
    pub fn name_of(&self, body: BodyId) -> Option<Sym> {
        let name = self.first_name_of(body)?;
        if name == NAMED_LATER { self.later_names.get(self.value_of_name(body) as u64) } else { Some(name) }
    }

    /// The name that the compiler gave.
    pub(crate) fn first_name_of(&self, body: BodyId) -> Option<Sym> {
        let at = self.names.all().binary_search_by_key(&body, |entry| entry.0).ok()?;
        Some(self.names[at].1)
    }

    /// The thunk that makes this function. The compiler ends a function, then the function around it, then the thunk.
    fn value_of_name(&self, function: BodyId) -> BodyId {
        let unit = self.unit_of(self.body(function).pc).expect("a unit") as usize;
        let end = self.units.all().get(unit + 1).map_or(self.bodies.len(), |next| next.body);
        let outer = (function + 1..end).find(|&body| self.first_name_of(body) != Some(NAMED_LATER));
        outer.unwrap_or_else(|| self.lates.get(self.units[unit].late).body)
    }
}

impl Vm {
    /// The name of a function, as errors show it. `x: { a }: b` has two functions with one name.
    pub fn function_name(&mut self, body: BodyId) -> Option<Sym> {
        let _lock = self.code.lock();
        let name = self.code.name_of(body);
        if name == Some(ONE_OF_MANY) {
            let _ = self.need_order();
            return None;
        }
        name
    }

    /// `cell` is the new value of `name`.
    #[cold]
    #[inline(never)]
    pub(crate) fn name_dynamic_function(&mut self, cell: Word, name: Sym) {
        let Some(body) = self.heap.waiting_body(cell) else { return };
        let _lock = self.code.lock();
        let before = self.code.later_names.get(body as u64);
        let is_last = self.knows_order() || before.is_none_or(|before| before == name);
        self.code.later_names.set(body as u64, if is_last { name } else { ONE_OF_MANY });
    }
}
