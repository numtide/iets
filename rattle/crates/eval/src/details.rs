//! What an operation had when an error came: the last attribute of a selection, or the builtin whose result it forces.
//!
//! The code of `a.b.c` does not keep the sets that it goes through. So this module goes through them again, from the local
//! where the selection starts. It works while the frame of the operation is there, so `Vm::unwind` calls it.

use std::ops::Range;

use crate::builtins::messages::quietly;
use crate::builtins::{BUILTINS, Last};
use crate::code::{Arg, Body, Code, Lit, OPERATIONS, desc, length_of, op};
use crate::error::{Msg, Place, Step, Trace};
use crate::pos::Pos;
use crate::report::SELECTION;
use crate::slow::ActiveFrame;
use crate::vm::Vm;
use crate::word::*;

/// The operation that ends at this address, or the one that starts there if it runs again after a force.
pub(crate) fn operation_before(code: &Code, end: u32) -> Option<u32> {
    if runs_again(code, end) {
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

/// The address after the operation that waits for a force and goes on at `pc`.
pub(crate) fn end_of_waiting(code: &Code, pc: u32) -> u32 {
    if runs_again(code, pc) { end_of(code, pc) } else { pc }
}

/// Whether the operation at `pc` runs again after its force. No other one goes on at such an address.
fn runs_again(code: &Code, pc: u32) -> bool {
    code.word(pc) & 0xFF == op::WVAR
}

/// The address after an operation.
pub(crate) fn end_of(code: &Code, pc: u32) -> u32 {
    pc + 4 * length_of(code.word(pc))
}

/// Where a selection starts.
enum Start {
    /// The descriptor of a local.
    Local(u32),
    Value(Word),
    Literal(LitId),
    /// Another expression, whose value is gone.
    Unknown,
}

#[derive(Clone, Copy)]
enum Name {
    Known(Sym),
    /// The number of the operation that takes the name.
    Dynamic(usize),
}

/// The code of `a.b.${c}`, or a part of it from the start.
struct Selection {
    start: Start,
    names: Vec<Name>,
}

/// An operation of a body, and what is there before it runs.
#[derive(Clone, Copy)]
struct Operation {
    pc: u32,
    kind: u32,
    /// The number of words on the operand stack.
    height: u32,
    /// The number of `ENTER` without `LEAVE`.
    level: u32,
}

/// The operations of a body in the order of their addresses.
struct Operations(Vec<Operation>);

impl Operations {
    fn of(code: &Code, body: BodyId) -> Operations {
        let mut found = Vec::new();
        let (mut pc, mut height, mut level) = (code.body(body).pc, 0, 0);
        let mut jumps: Vec<(u32, u32, u32)> = Vec::new();
        loop {
            let word = code.word(pc);
            let (kind, a) = (word & 0xFF, word >> 8);
            let operation = OPERATIONS[kind as usize];
            found.push(Operation { pc, kind, height, level });
            height = height - operation.takes_of(word) + operation.adds as u32;
            level = match kind {
                op::ENTER => level + 1,
                op::LEAVE => level - 1,
                _ => level,
            };
            if operation.arg == Arg::Jump {
                jumps.push((pc + 4 * a, height, level));
            }
            pc = end_of(code, pc);
            if let Some(&(_, new_height, new_level)) = jumps.iter().find(|jump| jump.0 == pc) {
                (height, level) = (new_height, new_level);
            } else if Code::ends_run(word) {
                return Operations(found);
            }
        }
    }

    /// The number of the operation that ends at `end`.
    fn ending_at(&self, end: u32) -> Option<usize> {
        self.0.partition_point(|operation| operation.pc < end).checked_sub(1)
    }

    fn at(&self, pc: u32) -> Option<usize> {
        self.0.binary_search_by_key(&pc, |operation| operation.pc).ok()
    }

    /// The `PUSH` of the set for an operation that takes a name. The code of the name is between both.
    fn push_of(&self, taker: usize) -> Option<usize> {
        let is_push = |i: &usize| self.0[*i].kind == op::PUSH && self.0[*i].height + 1 == self.0[taker].height;
        (0..taker).rev().find(is_push)
    }

    /// The operations that take the names of the selection that has these addresses.
    fn path_in(&self, range: Range<u32>) -> Option<Vec<usize>> {
        let first = self.at(range.start)?;
        let mut path = Vec::new();
        // The code of `inherit (a) b` starts with `a`.
        let is_start = |kind| finds_name(kind) || kind == op::PUSH;
        let mut i = if is_start(self.0[first].kind) { first } else { first + 1 };
        while let Some(operation) = self.0.get(i).filter(|operation| operation.pc < range.end) {
            let taker = match operation.kind {
                op::PUSH => self.takers().find(|&taker| self.push_of(taker) == Some(i)),
                kind => finds_name(kind).then_some(i),
            };
            let Some(taker) = taker else { break };
            path.push(taker);
            i = taker + 1;
        }
        Some(path)
    }

    /// The operations that take a dynamic name.
    fn takers(&self) -> impl Iterator<Item = usize> {
        (0..self.0.len()).filter(|&i| takes_name(self.0[i].kind))
    }

    /// The selection from its start to operation `last`.
    fn selection(&self, code: &Code, last: usize) -> Option<Selection> {
        let (mut names, mut i) = (Vec::new(), last);
        loop {
            let Operation { pc, kind, .. } = self.0[i];
            let a = code.word(pc) >> 8;
            let start = match kind {
                op::SEL | op::SELC | op::SELOR | op::SELCOR => {
                    names.push(Name::Known(code.word(pc + 4)));
                    i = i.checked_sub(1)?;
                    continue;
                }
                kind if takes_name(kind) => {
                    names.push(Name::Dynamic(i));
                    i = self.push_of(i)?.checked_sub(1)?;
                    continue;
                }
                op::K => Start::Value(code.word(pc + 4)),
                op::LOC => Start::Local(desc::local(a, 0)),
                op::LOCD | op::LSEL => Start::Local(desc::local(a & 0xFFFF, a >> 16)),
                op::SET => Start::Literal(a),
                op::LEAVE => {
                    i = i.checked_sub(1)?;
                    let Operation { pc, kind, .. } = self.0[i];
                    if kind == op::SET { Start::Literal(code.word(pc) >> 8) } else { Start::Unknown }
                }
                _ => Start::Unknown,
            };
            names.reverse();
            return Some(Selection { start, names });
        }
    }

    /// Whether the code of a name only reads values that are there, so nobody sees that it runs again.
    fn is_quiet(&self, taker: usize) -> bool {
        const READS: [u32; 9] = [op::K, op::LOC, op::LOCD, op::WIDE, op::LSEL, op::SEL, op::SELC, op::SELD, op::PUSH];
        let Some(push) = self.push_of(taker) else { return false };
        self.0[push + 1..taker].iter().all(|operation| READS.contains(&operation.kind))
    }
}

fn takes_name(kind: u32) -> bool {
    matches!(kind, op::SELD | op::SELDC | op::SELDOR | op::SELDCOR)
}

fn finds_name(kind: u32) -> bool {
    takes_name(kind) || matches!(kind, op::SEL | op::SELC | op::SELOR | op::SELCOR)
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
    /// `None` if it is in a set that is gone.
    cell: Option<Word>,
    path: Vec<Vec<u8>>,
    at: Option<Place>,
}

/// What `add_details` looks at: operation `failed` of a body, and its frame.
struct Failure {
    operations: Operations,
    failed: usize,
    frame: ActiveFrame,
    /// For each selection around the operation, from the inside out: the operations that take its names.
    paths: Vec<Vec<usize>>,
}

/// The code of a dynamic name that runs again.
#[derive(Clone, Copy)]
pub(crate) struct Copied {
    /// Its first address, and that of the code it comes from.
    copy: u32,
    original: u32,
    /// In bytes.
    length: u32,
}

impl Vm {
    /// Adds the step for what the operation before `end` had. `frame` is its frame.
    /// If a `tryEval` catches the error, only a dynamic name that runs again can have an effect.
    pub(crate) fn add_details(&mut self, end: u32, frame: ActiveFrame, waiting: Waiting, is_caught: bool) {
        let copied =
            self.slow.copied.iter().rev().find(|copied| (1..=copied.length).contains(&end.wrapping_sub(copied.copy)));
        let part = copied.map(|copied| copied.original..copied.original + copied.length);
        let end = copied.map_or(end, |copied| end - copied.copy + copied.original);
        if is_caught && !self.code.unit_of(end).is_some_and(|unit| self.code.units[unit as usize].calls_for_names) {
            return;
        }
        let Some(body) = end.checked_sub(4).and_then(|pc| self.code.body_of(pc)) else { return };
        let operations = Operations::of(&self.code, body);
        let Some(failed) = operations.ending_at(end) else { return };
        let paths = self.paths_around(body, &operations, failed, part);
        let failure = Failure { operations, failed, frame, paths };
        if failure.operations.0[failed].kind == op::CALL && waiting != Waiting::Not {
            self.add_called_builtin(&failure);
        }
        for path in &failure.paths {
            // The names that come later were not needed yet. In the value after `or`, no name is left.
            let next = path.iter().position(|&taker| taker >= failed).unwrap_or(path.len());
            match waiting {
                Waiting::For(thunk) if path.get(next) == Some(&failed) => {
                    self.add_selection(&failure, path, next + 1, thunk);
                }
                _ => self.add_selection(&failure, path, next, None),
            }
        }
    }

    /// `part` has the addresses of the code that runs, if it is not the whole body.
    fn paths_around(
        &mut self,
        body: BodyId,
        operations: &Operations,
        failed: usize,
        part: Option<Range<u32>>,
    ) -> Vec<Vec<usize>> {
        if !operations.0.iter().any(|operation| finds_name(operation.kind)) {
            return Vec::new();
        }
        let address = |offset: u32| operations.0[0].pc + 4 * offset;
        let part = part.unwrap_or(0..u32::MAX);
        let failed = operations.0[failed].pc;
        let Some((_, source)) = self.body_source(body) else { return Vec::new() };
        let selections = source.within.iter().filter(|within| within.text.as_bytes().starts_with(SELECTION));
        let around = selections.map(|within| address(within.first)..address(within.end));
        let around =
            around.filter(|range| range.contains(&failed) && part.start <= range.start && range.end <= part.end);
        around.filter_map(|range| operations.path_in(range)).collect()
    }

    /// The builtin whose result the call waits for.
    fn add_called_builtin(&mut self, failure: &Failure) {
        let Failure { operations, failed, .. } = failure;
        let Some(last) = failed.checked_sub(1) else { return };
        let Some(selection) = operations.selection(&self.code, last) else { return };
        let is_quiet = |name: &Name| !matches!(name, &Name::Dynamic(taker) if !operations.is_quiet(taker));
        if !selection.names.iter().all(is_quiet) {
            return;
        }
        let names = self.names_again(failure, &selection.names);
        let selected = self.last_attribute(&selection.start, &names, failure.frame);
        let function = selected.and_then(|selected| self.heap.done(selected.cell?));
        let count = self.code.word(operations.0[*failed].pc) >> 8;
        if let Some(number) = function.filter(|&function| is_builtin(function)).map(|function| function - FIRST_BUILTIN)
            && BUILTINS[number as usize].arity as u32 == count
            && matches!(BUILTINS[number as usize].last, Last::Cell | Last::Value)
        {
            self.error.add(Step::Result(number));
        }
    }

    /// Adds the steps for the last attribute that a selection had, and for the values of its dynamic names. `known` names
    /// have a value. `thunk` is the body of the last one.
    ///
    /// Nix evaluates the names again for each line that has them, and a program can see that.
    fn add_selection(&mut self, failure: &Failure, path: &[usize], known: usize, thunk: Option<BodyId>) {
        let selection = known.checked_sub(1).and_then(|last| failure.operations.selection(&self.code, path[last]));
        let has_dynamic = path.iter().any(|&taker| takes_name(failure.operations.0[taker].kind));
        if let Some(selection) = selection {
            let names = quietly(|| self.names_again(failure, &selection.names));
            if let Some((found, at)) = self.definition(&selection.start, &names, failure.frame, thunk) {
                // The set can be a selection in parentheses.
                let inner = names.len() - known;
                if has_dynamic && self.is_shown(at) {
                    self.names_again(failure, selection.names.get(inner..found.len()).unwrap_or_default());
                }
                let trace = self.error.new_trace(Trace { msg: Msg::from(found.join(&b'.')), at, always: false });
                self.error.add(Step::Defined(trace));
            }
        }
        for &taker in path.iter().filter(|_| has_dynamic) {
            let Operation { pc, kind, .. } = failure.operations.0[taker];
            if takes_name(kind)
                && let Some(value) = self.name_again(failure, taker)
            {
                let trace = Trace { msg: Msg::from(self.quoted_name(value)), at: Place::Code(pc), always: false };
                let trace = self.error.new_trace(trace);
                self.error.add(Step::Name(trace));
            }
        }
    }

    pub(crate) fn place_of_definition(&mut self, at: Place) -> Option<Pos> {
        match at {
            Place::Attribute(origin, name) => self.attr_place(origin, name),
            Place::Binding(body, name) => self.binding_pos(body, name),
            _ => None,
        }
    }

    /// Whether Nix prints the definition that is there.
    fn is_shown(&mut self, at: Place) -> bool {
        self.place_of_definition(at).is_some_and(|at| !self.files.is_derivation_file(at.file))
    }

    fn names_again(&mut self, failure: &Failure, names: &[Name]) -> Vec<Option<Sym>> {
        let again = |&name: &Name| match name {
            Name::Known(name) => Some(name),
            Name::Dynamic(taker) => self.name_again(failure, taker),
        };
        names.iter().map(again).collect()
    }

    /// Runs the code of a dynamic name again. `None` if it fails.
    fn name_again(&mut self, failure: &Failure, taker: usize) -> Option<Sym> {
        let operations = &failure.operations.0;
        let first = failure.operations.push_of(taker)? + 1;
        let (original, end) = (operations[first].pc, operations[taker].pc);
        let words = (original..end).step_by(4).map(|pc| self.code.word(pc));
        let words: Vec<u32> = words.chain([op::RET]).collect();
        let body = self.code.push_body(&words, Body::THUNK);
        self.slow.copied.push(Copied { copy: self.code.body(body).pc, original, length: end - original });
        let frame = failure.frame.outer(operations[failure.failed].level - operations[first].level);
        let waiting = self.error.set_aside();
        let name = self.evaluated_in(body, frame).and_then(|value| self.need_name(value));
        self.error.resume(waiting);
        name.ok()
    }

    /// The path and the place of the last attribute that a selection had. `thunk` is the body of its value.
    fn definition(
        &mut self,
        start: &Start,
        names: &[Option<Sym>],
        frame: ActiveFrame,
        thunk: Option<BodyId>,
    ) -> Option<(Vec<Vec<u8>>, Place)> {
        if let Some(Selected { path, at, .. }) = self.last_attribute(start, names, frame) {
            return at.map(|at| (path, at));
        }
        let names: Vec<Sym> = names.iter().copied().collect::<Option<_>>()?;
        let place = Place::Binding(thunk?, *names.last()?);
        Some((names.into_iter().map(|name| self.quoted_name(name)).collect(), place))
    }

    /// `None` if the set that has it is gone.
    fn last_attribute(&mut self, start: &Start, names: &[Option<Sym>], frame: ActiveFrame) -> Option<Selected> {
        let cell = match *start {
            Start::Local(descriptor) => frame.local(&self.code, descriptor),
            Start::Value(value) => value,
            Start::Literal(literal) => return self.attribute_of_literal(literal, names),
            Start::Unknown => return None,
        };
        let mut selected = Selected { cell: Some(cell), path: Vec::new(), at: None };
        let mut cell = cell;
        for name in names {
            let Some(name) = *name else { return None };
            let Some(set) = self.heap.done(cell).filter(|&value| self.is_set(value)) else { break };
            let Some(found) = self.get(set, name) else { break };
            cell = found;
            selected.cell = Some(cell);
            selected.path.push(self.quoted_name(name));
            selected.at = Some(Place::Attribute(self.origin_of(set), name));
        }
        Some(selected)
    }

    fn attribute_of_literal(&mut self, literal: LitId, names: &[Option<Sym>]) -> Option<Selected> {
        let Lit { shape, origin, desc, .. } = self.code.lits.get(literal);
        let mut found = Selected { cell: None, path: Vec::new(), at: None };
        let Some((name, rest)) = names.split_first() else { return Some(found) };
        let name = (*name)?;
        let Some(slot) = self.shapes.find(shape, name) else { return Some(found) };
        found.path.push(self.quoted_name(name));
        found.at = Some(Place::Attribute(origin, name));
        if !rest.is_empty() {
            let inner = self.attribute_of_literal(self.literal_of(self.code.descs.get(desc + slot))?, rest)?;
            found.path.extend(inner.path);
            found.at = inner.at.or(found.at);
        }
        Some(found)
    }

    /// The set that a thunk makes, if its code has nothing else.
    fn literal_of(&self, descriptor: u32) -> Option<LitId> {
        if descriptor & 7 != desc::THUNK {
            return None;
        }
        let pc = self.code.body(descriptor >> 3).pc;
        let (set, end) = (self.code.word(pc), self.code.word(pc + 4));
        (set & 0xFF == op::SET && end & 0xFF == op::RET).then_some(set >> 8)
    }
}
