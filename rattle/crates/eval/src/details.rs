//! What an operation had when an error came: the last attribute of a selection, or the builtin whose result it forces.
//!
//! The code of `a.b.c` does not keep the sets that it goes through. So this module goes through them again, from the local
//! where the selection starts. It works while the frame of the operation is there, so `Vm::unwind` calls it.

use crate::builtins::{BUILTINS, Last};
use crate::code::{Arg, Code, OPERATIONS, Operation, desc, op};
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

fn jump_target(code: &Code, pc: u32) -> Option<u32> {
    let word = code.word(pc);
    matches!(OPERATIONS[(word & 0xFF) as usize].arg, Arg::Jump).then_some(pc + 4 * (word >> 8))
}

/// How many frames are open inside of the first one of the body, before the operation at an address.
fn depth_at(code: &Code, address: u32) -> Option<u32> {
    let (mut pc, mut depth) = (code.body(code.body_of(address)?).pc, 0);
    let mut targets = Vec::new();
    while pc < address {
        match kind(code, pc) {
            op::ENTER => depth += 1,
            op::LEAVE => depth -= 1,
            _ => targets.extend(jump_target(code, pc).map(|target| (target, depth))),
        }
        pc = end_of(code, pc);
        // The operation before can be the end of another branch.
        if let Some(target) = targets.iter().find(|target| target.0 == pc) {
            depth = target.1;
        }
    }
    Some(depth)
}

/// The address after an operation.
pub(crate) fn end_of(code: &Code, pc: u32) -> u32 {
    let word = code.word(pc);
    let operation = OPERATIONS[(word & 0xFF) as usize];
    pc + 4 * (1 + operation.operands.len() as u32 + if operation.list { word >> 8 } else { 0 })
}

/// How many starts of selections run again for the errors of a program. In a deep recursion, each of them can take as long as
/// the program.
const MAX_AGAIN: u32 = 100;

/// The operation that failed or waits.
#[derive(Clone, Copy)]
struct Site {
    frame: ActiveFrame,
    /// See `depth_at`.
    depth: u32,
}

/// Where a selection starts.
enum Start {
    /// The descriptor of a local.
    Local(u32),
    Value(Word),
    /// The address of a `WVAR`.
    With(u32),
    /// Another expression, whose value is gone. Its code ends before the address.
    Unknown(u32),
    /// The same with both ends of the code.
    Again(u32, u32),
}

/// The last address of each one is the operation that takes the name.
enum Name {
    Known(Sym, u32),
    /// With the address where the code of the name starts.
    Dynamic(u32, u32),
}

impl Name {
    fn taken_at(&self) -> u32 {
        let (Name::Known(_, pc) | Name::Dynamic(_, pc)) = *self;
        pc
    }
}

/// The code of `a.b.${c}`, or a part of it from the start.
struct Selection {
    start: Start,
    /// The address of an operation of the start that has the frame of the start.
    pc: u32,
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

/// Whether one of these operations jumps to the address, as after an `if`.
fn is_target(code: &Code, operations: &[u32], address: u32) -> bool {
    operations.iter().any(|&pc| jump_target(code, pc) == Some(address))
}

/// The selection up to the last one of these operations.
fn selection(code: &Code, operations: &[u32]) -> Option<Selection> {
    let (mut names, mut rest) = (Vec::new(), operations);
    loop {
        let (&last, before) = rest.split_last()?;
        let a = code.word(last) >> 8;
        let start = match kind(code, last) {
            _ if !names.is_empty() && is_target(code, before, end_of(code, last)) => Start::Unknown(end_of(code, last)),
            op::SEL | op::SELC | op::SELOR | op::SELCOR => {
                names.push(Name::Known(code.word(last + 4), last));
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
            op::WVAR => Start::With(last),
            _ => Start::Unknown(end_of(code, last)),
        };
        names.reverse();
        let function = if kind(code, last) == op::CALL { selection(code, before) } else { None };
        let before = function.map_or(before.len(), |function| function.before);
        return Some(Selection { start, pc: last, names, before });
    }
}

/// The dynamic names that a selection has after the address `pc`.
fn later_names(code: &Code, mut pc: u32) -> Vec<Name> {
    let mut names = Vec::new();
    loop {
        match kind(code, pc) {
            op::SEL | op::SELC | op::SELOR | op::SELCOR | op::LEAVE => {}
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

/// The value of a selection, up to the last attribute that it found.
struct Selected {
    cell: Word,
    last: Option<Found>,
}

/// An attribute that a selection found.
struct Found {
    path: Vec<Vec<u8>>,
    at: Place,
    /// The operation that found it.
    pc: u32,
}

impl Vm {
    /// Adds the step for what the operation before `end` had. `frame` is its frame.
    pub(crate) fn add_details(&mut self, end: u32, frame: ActiveFrame, waiting: Waiting) {
        let Some(operations) = operations_until(&self.code, end) else { return };
        let Some((&last, before)) = operations.split_last() else { return };
        let Some(depth) = depth_at(&self.code, last) else { return };
        let site = Site { frame, depth };
        let word = self.code.word(last);
        if word & 0xFF == op::CALL {
            let selected = self.walk_selection(before, site).and_then(|selected| self.heap.done(selected.cell));
            let function =
                if waiting == Waiting::Not { None } else { selected.or_else(|| self.function_again(last, site)) };
            if let Some(function) = function {
                let args = self.args_again(last, frame);
                self.add_result(function, &args);
            }
        }
        let (mut rest, mut waiting) = (&operations[..], waiting);
        while let Some(mut selection) = self.selection(rest) {
            // The name itself can be what is wrong.
            if waiting == Waiting::Not
                && let Some(&Name::Dynamic(first, end)) = selection.names.last()
                && self.value_of_name(first, end, site).is_none()
            {
                selection.names.pop();
            }
            self.add_definition(&selection, site, waiting);
            // The operation can be in the expression of a dynamic name. Its set is a selection, too.
            let is_let = |&pc: &u32| matches!(kind(&self.code, pc), op::ENTER | op::SETS);
            let Some(push) = rest[..selection.before].iter().rposition(|pc| !is_let(pc)) else { break };
            if kind(&self.code, rest[push]) != op::PUSH || !self.is_in_part(rest[push], last) {
                break;
            }
            (rest, waiting) = (&rest[..push], Waiting::Not);
        }
        let names = later_names(&self.code, end);
        self.add_names(&names, site);
        self.add_absent(&operations, site);
    }

    /// Adds the steps for the selections whose default has the last operation, the inner ones first.
    fn add_absent(&mut self, operations: &[u32], site: Site) {
        let Some((&failed, before)) = operations.split_last() else { return };
        let mut seen = None;
        for i in (0..before.len()).rev() {
            let Some(default) = default_of(&self.code, before[i]) else { continue };
            if seen == Some(default) || !self.is_in_part(default, failed) {
                continue;
            }
            seen = Some(default);
            if let Some(selection) = self.selection(&before[..=i]) {
                self.add_definition(&selection, site, Waiting::Not);
            }
        }
    }

    fn add_definition(&mut self, selection: &Selection, site: Site, waiting: Waiting) {
        if let Some(Found { path, at, pc }) = self.definition(selection, site, waiting) {
            let trace = self.error.new_trace(Trace { msg: Msg::from(path.join(&b'.')), at, always: false });
            self.error.add(Step::Defined(trace, pc));
        }
    }

    /// Adds the step for a failure of what a builtin gave as its result, if a call with so many arguments runs the builtin.
    ///
    /// A function can give the builtin that gets the other arguments. Only a new call can tell which one.
    pub(crate) fn add_result(&mut self, function: Word, args: &[Word]) {
        let (inner, held) = self.innermost(function);
        let arity = match self.heap.lambda(inner) {
            Some((body, _)) => self.code.body(body).arity as u32,
            None if is_builtin(inner) => BUILTINS[(inner - FIRST_BUILTIN) as usize].arity as u32,
            None => return,
        };
        let Some((first, others)) = args.split_at_checked((arity - held) as usize) else { return };
        if !others.is_empty() {
            if let Some(function) = self.quietly(|vm| vm.call_again(function, first)) {
                self.add_result(function, others);
            }
        } else if is_builtin(inner) {
            self.add_builtin_result(inner - FIRST_BUILTIN);
        }
    }

    pub(crate) fn add_builtin_result(&mut self, number: u32) {
        let gives_cell = matches!(BUILTINS[number as usize].last, Last::Cell | Last::Value);
        if gives_cell && !self.error.is_about_builtin(number) {
            self.error.add(Step::Result(number));
        }
    }

    /// Adds the steps for the values of dynamic names. The result has all names whose value is known.
    fn add_names(&mut self, names: &[Name], site: Site) -> Vec<Option<Sym>> {
        let value = |name: &Name| match *name {
            Name::Known(name, _) => Some(name),
            Name::Dynamic(first, end) => {
                let name = self.value_of_name(first, end, site)?;
                let msg = Msg::from(self.quoted_name(name));
                let trace = self.error.new_trace(Trace { msg, at: Place::Code(end), always: false });
                self.error.add(Step::Name(trace));
                Some(name)
            }
        };
        names.iter().map(value).collect()
    }

    /// Nix, too, evaluates a name again to show it.
    fn value_of_name(&mut self, first: u32, end: u32, site: Site) -> Option<Sym> {
        let frame = self.frame_at(first, site)?;
        let value = self.run_again(first, end, frame)?;
        if !self.heap.is_string(value) || self.heap.context(value) != 0 {
            return None;
        }
        Some(self.syms.intern(&self.text_of(value).to_vec()))
    }

    /// The last attribute that a selection had.
    fn definition(&mut self, selection: &Selection, site: Site, waiting: Waiting) -> Option<Found> {
        if let Some(selected) = self.last_attribute(selection, site) {
            return selected.last;
        }
        let Waiting::For(Some(thunk)) = waiting else { return None };
        let names: Option<Vec<Sym>> = self.add_names(&selection.names, site).into_iter().collect();
        let names = names?;
        let at = Place::Binding(thunk, *names.last()?);
        let path = names.into_iter().map(|name| self.quoted_name(name)).collect();
        Some(Found { path, at, pc: selection.names.last()?.taken_at() })
    }

    fn walk_selection(&mut self, operations: &[u32], site: Site) -> Option<Selected> {
        let end = end_of(&self.code, *operations.last()?);
        if is_target(&self.code, operations, end) {
            return None;
        }
        let selection = self.selection(operations)?;
        self.last_attribute(&selection, site)
    }

    /// The selection up to the last one of these operations. Its start can need a second run.
    fn selection(&mut self, operations: &[u32]) -> Option<Selection> {
        let mut selection = selection(&self.code, operations)?;
        if let Start::Unknown(end) = selection.start
            && !selection.names.is_empty()
            && self.error.again < MAX_AGAIN
        {
            if let Some(first) = self.start_of_selection(end) {
                selection.start = Start::Again(first, end);
                selection.pc = first;
                selection.before = operations.partition_point(|&pc| pc < first);
            }
            self.error.again += 1;
        }
        Some(selection)
    }

    /// The function of the call at `call`, if its code is no selection.
    fn function_again(&mut self, call: u32, site: Site) -> Option<Word> {
        if self.error.again >= MAX_AGAIN {
            return None;
        }
        self.error.again += 1;
        let first = self.start_of_function(call)?;
        let frame = self.frame_at(first, site)?;
        self.quietly(|vm| vm.run_again(first, call, frame))
    }

    fn frame_at(&self, pc: u32, site: Site) -> Option<ActiveFrame> {
        let depth = depth_at(&self.code, pc)?;
        site.depth.checked_sub(depth).map(|inner| site.frame.outer(inner))
    }

    fn found_in_with(&mut self, pc: u32, frame: ActiveFrame) -> Option<Word> {
        let (count, name) = (self.code.word(pc) >> 8, self.code.word(pc + 4));
        (0..count).find_map(|i| {
            let set = self.heap.done(frame.local(&self.code, self.code.word(pc + 8 + 4 * i)))?;
            if self.is_set(set) { self.get(set, name) } else { None }
        })
    }

    fn last_attribute(&mut self, selection: &Selection, site: Site) -> Option<Selected> {
        let names = self.add_names(&selection.names, site);
        let frame = self.frame_at(selection.pc, site)?;
        let cell = match selection.start {
            Start::Local(descriptor) => frame.local(&self.code, descriptor),
            Start::Value(value) => value,
            Start::With(pc) => self.found_in_with(pc, frame)?,
            Start::Again(first, end) => self.quietly(|vm| vm.run_again(first, end, frame))?,
            Start::Unknown(_) => return None,
        };
        let (mut cell, mut path, mut last) = (cell, Vec::new(), None);
        for (name, taken) in names.into_iter().zip(&selection.names) {
            let Some(name) = name else { return None };
            let value = match selection.start {
                Start::Again(..) => self.quietly(|vm| vm.call_again(cell, &[])),
                _ => self.heap.done(cell),
            };
            let Some(set) = value.filter(|&value| self.is_set(value)) else { break };
            let Some(found) = self.get(set, name) else { break };
            cell = found;
            path.push(self.quoted_name(name));
            last = Some((Place::Attribute(self.origin_of(set), name), taken.taken_at()));
        }
        Some(Selected { cell, last: last.map(|(at, pc)| Found { path, at, pc }) })
    }
}
