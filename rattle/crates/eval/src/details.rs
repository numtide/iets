//! What an operation had when an error came: the last attribute of a selection, or the builtin whose result it forces.
//!
//! The code of `a.b.c` does not keep the sets that it goes through. So this module goes through them again, from the local
//! where the selection starts. It works while the frame of the operation is there, so `Vm::unwind` calls it.

use crate::builtins::{BUILTINS, Builtin, Last};
use crate::code::{Code, OPERATIONS, Operation, desc, op};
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
    /// The first item of the list with this descriptor. The selection is the function, which must be `head`.
    First(Box<Selection>, u32),
    /// Another expression, whose value is gone.
    Unknown,
}

enum Name {
    Known(Sym),
    /// The code of the name, from the first address to the operation that takes the name.
    Dynamic(u32, u32),
}

/// The code of `a.b.${c}`, or a part of it from the start.
struct Selection {
    start: Start,
    names: Vec<Name>,
    /// The number of operations before it.
    before: usize,
}

fn kind(code: &Code, pc: u32) -> u32 {
    code.word(pc) & 0xFF
}

fn takes_name(kind: u32) -> bool {
    matches!(kind, op::SELD | op::SELDC | op::SELDOR | op::SELDCOR)
}

/// How many words an operation takes from the operand stack, and how many it adds.
fn stack_effect(code: &Code, pc: u32) -> (u32, u32) {
    let word = code.word(pc);
    let Operation { takes, adds, .. } = OPERATIONS[(word & 0xFF) as usize];
    let parts = if matches!(word & 0xFF, op::CATS | op::CATP) { word >> 8 } else { 0 };
    (takes as u32 + parts, adds as u32)
}

/// The index after the `PUSH` whose word is on top at the end of these operations.
fn after_push(code: &Code, operations: &[u32]) -> Option<usize> {
    let mut wanted = 1;
    for (i, &pc) in operations.iter().enumerate().rev() {
        let (takes, adds) = stack_effect(code, pc);
        if wanted <= adds {
            return (kind(code, pc) == op::PUSH).then_some(i + 1);
        }
        wanted = wanted - adds + takes;
    }
    None
}

/// The operation that takes the word that was pushed before `pc`.
fn taker(code: &Code, mut pc: u32) -> Option<u32> {
    let mut words = 1;
    while kind(code, pc) != op::RET {
        let (takes, adds) = stack_effect(code, pc);
        if takes >= words {
            return Some(pc);
        }
        words = words - takes + adds;
        pc = end_of(code, pc);
    }
    None
}

/// The code of the default of a selection that has this operation.
fn default_of(code: &Code, pc: u32) -> Option<u32> {
    let has_default = matches!(kind(code, pc), op::SELOR | op::SELCOR | op::SELDOR | op::SELDCOR);
    has_default.then(|| pc + 4 * (code.word(pc) >> 8))
}

/// The selection up to the last one of these operations.
fn selection(code: &Code, operations: &[u32]) -> Option<Selection> {
    let (mut names, mut rest) = (Vec::new(), operations);
    loop {
        let (&last, before) = rest.split_last()?;
        let a = code.word(last) >> 8;
        let start = match kind(code, last) {
            op::SEL | op::SELC | op::SELOR | op::SELCOR => {
                names.push(Name::Known(code.word(last + 4)));
                rest = before;
                continue;
            }
            kind if takes_name(kind) => {
                let first = after_push(code, before)?;
                names.push(Name::Dynamic(*before.get(first)?, last));
                rest = &before[..first - 1];
                continue;
            }
            op::K => Start::Value(code.word(last + 4)),
            op::LOC => Start::Local(desc::local(a, 0)),
            op::LOCD | op::LSEL => Start::Local(desc::local(a & 0xFFFF, a >> 16)),
            op::CALL
                if a == 1
                    && let Some(function) = selection(code, before) =>
            {
                Start::First(Box::new(function), code.word(last + 4))
            }
            _ => Start::Unknown,
        };
        names.reverse();
        let before = if let Start::First(function, _) = &start { function.before } else { before.len() };
        return Some(Selection { start, names, before });
    }
}

/// The dynamic names that a selection has after the address `pc`.
fn later_names(code: &Code, mut pc: u32) -> Vec<Name> {
    let mut names = Vec::new();
    loop {
        match kind(code, pc) {
            op::SEL | op::SELC | op::SELOR | op::SELCOR => {}
            op::PUSH => {
                let first = end_of(code, pc);
                let Some(operation) = taker(code, first).filter(|&pc| takes_name(kind(code, pc))) else { return names };
                names.push(Name::Dynamic(first, operation));
                pc = operation;
            }
            _ => return names,
        }
        pc = end_of(code, pc);
    }
}

/// Whether an operation waited for a value that failed. If not, it had an error of its own.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Waiting {
    Not,
    /// With the body of the thunk, if it is known.
    For(Option<BodyId>),
}

/// The last attribute that a selection found.
struct Selected {
    cell: Word,
    path: Vec<Vec<u8>>,
    at: Option<Place>,
}

impl Vm {
    /// Adds the step for what the operation before `end` had. `frame` is its frame.
    pub(crate) fn add_details(&mut self, end: u32, frame: ActiveFrame, waiting: Waiting) {
        let Some(operations) = operations_until(&self.code, end) else { return };
        let Some((&last, before)) = operations.split_last() else { return };
        let word = self.code.word(last);
        if word & 0xFF == op::CALL {
            let function = self.walk_selection(before, frame).and_then(|selected| self.heap.done(selected.cell));
            if let Some(function) = function.filter(|_| waiting != Waiting::Not) {
                let args = self.args_again(last, frame);
                self.add_result(function, &args);
            }
        }
        let (mut rest, mut waiting) = (&operations[..], waiting);
        while let Some(mut selection) = selection(&self.code, rest) {
            // The name itself can be what is wrong.
            if waiting == Waiting::Not
                && let Some(&Name::Dynamic(first, end)) = selection.names.last()
                && self.value_of_name(first, end, frame).is_none()
            {
                selection.names.pop();
            }
            self.add_definition(&selection, frame, waiting);
            // The operation can be in the expression of a dynamic name. Its set is a selection, too.
            let Some((&push, outer)) = rest[..selection.before].split_last() else { break };
            if kind(&self.code, push) != op::PUSH {
                break;
            }
            (rest, waiting) = (outer, Waiting::Not);
        }
        let names = later_names(&self.code, end);
        self.add_names(&names, frame);
        self.add_absent(&operations, frame);
    }

    /// Adds the steps for the selections whose default has the last operation, the inner ones first.
    fn add_absent(&mut self, operations: &[u32], frame: ActiveFrame) {
        let Some((&failed, before)) = operations.split_last() else { return };
        let mut seen = None;
        for i in (0..before.len()).rev() {
            let default = default_of(&self.code, before[i]).filter(|&default| default <= failed);
            if default.is_none() || default == seen {
                continue;
            }
            seen = default;
            if let Some(selection) = selection(&self.code, &before[..=i]) {
                self.add_definition(&selection, frame, Waiting::Not);
            }
        }
    }

    fn add_definition(&mut self, selection: &Selection, frame: ActiveFrame, waiting: Waiting) {
        if let Some((path, at)) = self.definition(selection, frame, waiting) {
            let trace = self.error.new_trace(Trace { msg: Msg::from(path.join(&b'.')), at, always: false });
            self.error.add(Step::Defined(trace));
        }
    }

    /// Adds the step for a failure of what a builtin gave as its result, if a call with so many arguments runs the builtin.
    ///
    /// A function can give the builtin that gets the other arguments. Only a new call can tell which one.
    pub(crate) fn add_result(&mut self, function: Word, args: &[Word]) {
        let (builtin, held) = self.innermost(function);
        if let Some((body, _)) = self.heap.lambda(builtin) {
            let missing = self.code.body(body).arity as u32 - held;
            if let Some((first, others)) = args.split_at_checked(missing as usize).filter(|args| !args.1.is_empty())
                && let Some(function) = self.call_again(function, first)
            {
                self.add_result(function, others);
            }
            return;
        }
        if !is_builtin(builtin) {
            return;
        }
        let number = builtin - FIRST_BUILTIN;
        let Builtin { arity, last, .. } = BUILTINS[number as usize];
        if arity as usize == held as usize + args.len()
            && matches!(last, Last::Cell | Last::Value)
            && !self.error.is_about_builtin(number)
        {
            self.error.add(Step::Result(number));
        }
    }

    /// Adds the steps for the values of dynamic names. The result has all names whose value is known.
    fn add_names(&mut self, names: &[Name], frame: ActiveFrame) -> Vec<Option<Sym>> {
        let value = |name: &Name| match *name {
            Name::Known(name) => Some(name),
            Name::Dynamic(first, end) => {
                let name = self.value_of_name(first, end, frame)?;
                let msg = Msg::from(self.quoted_name(name));
                let trace = self.error.new_trace(Trace { msg, at: Place::Code(end), always: false });
                self.error.add(Step::Name(trace));
                Some(name)
            }
        };
        names.iter().map(value).collect()
    }

    /// Nix, too, evaluates a name again to show it.
    fn value_of_name(&mut self, first: u32, end: u32, frame: ActiveFrame) -> Option<Sym> {
        let value = self.run_again(first, end, frame)?;
        if !self.heap.is_string(value) || self.heap.context(value) != 0 {
            return None;
        }
        Some(self.syms.intern(&self.text_of(value).to_vec()))
    }

    /// The path and the place of the last attribute that a selection had.
    fn definition(
        &mut self,
        selection: &Selection,
        frame: ActiveFrame,
        waiting: Waiting,
    ) -> Option<(Vec<Vec<u8>>, Place)> {
        if let Some(Selected { path, at, .. }) = self.last_attribute(selection, frame) {
            return at.map(|at| (path, at));
        }
        let Waiting::For(Some(thunk)) = waiting else { return None };
        let names: Option<Vec<Sym>> = self.add_names(&selection.names, frame).into_iter().collect();
        let names = names?;
        let place = Place::Binding(thunk, *names.last()?);
        Some((names.into_iter().map(|name| self.quoted_name(name)).collect(), place))
    }

    fn walk_selection(&mut self, operations: &[u32], frame: ActiveFrame) -> Option<Selected> {
        let selection = selection(&self.code, operations)?;
        self.last_attribute(&selection, frame)
    }

    /// The first item of a list, if the function is the builtin `head`.
    fn first_item(&mut self, function: Word, list: u32, frame: ActiveFrame) -> Option<Word> {
        let function = self.heap.done(function).filter(|&function| is_builtin(function))?;
        if BUILTINS[(function - FIRST_BUILTIN) as usize].name != "__head"
            || !matches!(list & 7, desc::LOCAL | desc::WIDE_LOCAL)
        {
            return None;
        }
        let list = self.heap.done(frame.local(&self.code, list)).filter(|&list| self.heap.is_list(list))?;
        (list != EMPTY_LIST).then(|| self.heap.item(list, 0))
    }

    fn last_attribute(&mut self, selection: &Selection, frame: ActiveFrame) -> Option<Selected> {
        let names = self.add_names(&selection.names, frame);
        let cell = match selection.start {
            Start::Local(descriptor) => frame.local(&self.code, descriptor),
            Start::Value(value) => value,
            Start::First(ref function, list) => {
                let function = self.last_attribute(function, frame)?.cell;
                self.first_item(function, list, frame)?
            }
            Start::Unknown => return None,
        };
        let mut selected = Selected { cell, path: Vec::new(), at: None };
        for name in names {
            let Some(name) = name else { return None };
            let Some(set) = self.heap.done(selected.cell).filter(|&value| self.is_set(value)) else { break };
            let Some(cell) = self.get(set, name) else { break };
            selected.cell = cell;
            selected.path.push(self.quoted_name(name));
            selected.at = Some(Place::Attribute(self.origin_of(set), name));
        }
        Some(selected)
    }
}
