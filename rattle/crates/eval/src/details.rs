//! What an operation had when an error came: the last attribute of a selection, or the builtin whose result it forces.
//!
//! The code of `a.b.c` does not keep the sets that it goes through. So this module goes through them again, from the local
//! where the selection starts. It works while the frame of the operation is there, so `Vm::unwind` calls it.

use crate::builtins::{BUILTINS, Last};
use crate::code::{Code, OPERATIONS, desc, op};
use crate::error::{Msg, Place, Step, Trace};
use crate::slow::ActiveFrame;
use crate::vm::Vm;
use crate::word::*;

/// The operation that ends at this address, or the one that starts there if it runs again after a force.
pub(crate) fn operation_before(code: &Code, end: u32) -> Option<u32> {
    if code.word(end) & 0xFF == op::WVAR {
        return Some(end);
    }
    let last = *operations_until(code, end)?.last()?;
    (end_of(code, last) == end).then_some(last)
}

/// The addresses of the operations from the start of the body to `end`.
fn operations_until(code: &Code, end: u32) -> Option<Vec<u32>> {
    let mut pc = code.body(code.body_of(end.checked_sub(4)?)?).pc;
    let mut found = Vec::new();
    while pc < end {
        found.push(pc);
        pc = end_of(code, pc);
    }
    Some(found)
}

/// The address after an operation.
pub(crate) fn end_of(code: &Code, pc: u32) -> u32 {
    let word = code.word(pc);
    let operation = OPERATIONS[(word & 0xFF) as usize];
    pc + 4 * (1 + operation.operands.len() as u32 + if operation.list { word >> 8 } else { 0 })
}

/// Where a selection starts.
enum Start {
    /// The descriptor of a local.
    Local(u32),
    Value(Word),
}

/// The start of the selection up to the last one of these operations, and its names. `None` if it starts at another
/// expression, whose value is gone.
fn selection(code: &Code, operations: &[u32]) -> Option<(Start, Vec<Sym>)> {
    let kind = |pc: u32| code.word(pc) & 0xFF;
    let mut operations = operations;
    if let [before @ .., push, _, last] = operations
        && matches!(kind(*last), op::SELD | op::SELDC | op::SELDOR | op::SELDCOR)
        && kind(*push) == op::PUSH
    {
        operations = before;
    }
    let is_named = |&pc: &u32| matches!(kind(pc), op::SEL | op::SELC | op::SELOR | op::SELCOR);
    let first = operations.iter().rposition(|pc| !is_named(pc))?;
    let start = operations[first];
    let a = code.word(start) >> 8;
    let value = match kind(start) {
        op::K => Start::Value(code.word(start + 4)),
        op::LOC => Start::Local(desc::local(a, 0)),
        op::LOCD | op::LSEL => Start::Local(desc::local(a & 0xFFFF, a >> 16)),
        _ => return None,
    };
    Some((value, operations[first + 1..].iter().map(|&pc| code.word(pc + 4)).collect()))
}

/// The last attribute that a selection found.
struct Selected {
    cell: Word,
    path: Vec<Vec<u8>>,
    at: Option<Place>,
}

impl Vm {
    /// Adds the step for what the operation before `end` had. `frame` is its frame. `is_waiting` if it had no error of its own.
    pub(crate) fn add_details(&mut self, end: u32, frame: ActiveFrame, is_waiting: bool) {
        let Some(operations) = operations_until(&self.code, end) else { return };
        let Some((&last, before)) = operations.split_last() else { return };
        let word = self.code.word(last);
        if word & 0xFF == op::CALL {
            let function = self.walk_selection(before, frame).and_then(|selected| self.heap.done(selected.cell));
            let function = function.filter(|&function| is_waiting && is_builtin(function));
            if let Some(number) = function.map(|function| function - FIRST_BUILTIN)
                && BUILTINS[number as usize].arity as u32 == word >> 8
                && matches!(BUILTINS[number as usize].last, Last::Cell | Last::Value)
            {
                self.error.add(Step::Result(number));
            }
        } else if let Some(Selected { path, at: Some(at), .. }) = self.walk_selection(&operations, frame) {
            let trace = self.error.new_trace(Trace { msg: Msg::from(path.join(&b'.')), at, always: false });
            self.error.add(Step::Defined(trace));
        }
    }

    fn walk_selection(&mut self, operations: &[u32], frame: ActiveFrame) -> Option<Selected> {
        let (start, names) = selection(&self.code, operations)?;
        let cell = match start {
            Start::Local(descriptor) => frame.local(&self.code, descriptor),
            Start::Value(value) => value,
        };
        let mut selected = Selected { cell, path: Vec::new(), at: None };
        for name in names {
            let Some(set) = self.heap.done(selected.cell).filter(|&value| self.is_set(value)) else { break };
            let Some(cell) = self.get(set, name) else { break };
            selected.cell = cell;
            selected.path.push(self.quoted_name(name));
            selected.at = Some(Place::Attribute(self.origin_of(set), name));
        }
        Some(selected)
    }
}
