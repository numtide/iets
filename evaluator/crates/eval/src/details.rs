//! What an operation had when an error came: the last attribute of a selection, or the builtin whose result it forces.
//!
//! The code of `a.b.c` does not keep the sets that it goes through. So this module goes through them again, from the local
//! where the selection starts. It works while the frame of the operation is there, so `Vm::unwind` calls it.

use std::ops::Range;

use crate::builtins::host::is_nameless;
use crate::builtins::messages::quietly;
use crate::builtins::{BUILTINS, Builtin, Last};
use crate::code::{Arg, Body, Code, MAX_LOCAL_SLOT, OPERATIONS, desc, length_of, op};
use crate::error::{Failed, Msg, Place, Step, Trace};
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

/// How many expressions run again for the traces of a program. In a deep recursion, each of them can take as long as the
/// program.
const MAX_AGAIN: u32 = 100;

/// Where a selection starts.
enum Start {
    /// The descriptor of a local.
    Local(u32),
    Value(Word),
    /// The address of a `WVAR`.
    With(u32),
    /// Another expression, whose value is gone.
    Unknown,
}

#[derive(Clone, Copy)]
struct Name {
    /// `None` for a dynamic one.
    known: Option<Sym>,
    /// The number of the operation that takes it.
    taker: usize,
}

/// The code of `a.b.${c}`, or a part of it from the start.
struct Selection {
    start: Start,
    /// The number of the last operation of the start.
    at: usize,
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
    /// Whether there is a jump to it, as after an `if`.
    is_target: bool,
}

/// The operations of a body in the order of their addresses.
struct Operations(Vec<Operation>);

impl Operations {
    fn of(code: &Code, body: BodyId) -> Operations {
        let mut found = Vec::new();
        let (mut pc, mut height, mut level) = (code.body(body).pc, 0, 0);
        let mut jumps: Vec<(u32, u32, u32)> = Vec::new();
        let mut is_target = false;
        loop {
            let word = code.word(pc);
            let (kind, a) = (word & 0xFF, word >> 8);
            let operation = OPERATIONS[kind as usize];
            found.push(Operation { pc, kind, height, level, is_target });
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
            let jump = jumps.iter().find(|jump| jump.0 == pc);
            is_target = jump.is_some();
            if let Some(&(_, new_height, new_level)) = jump {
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
                    names.push(Name { known: Some(code.word(pc + 4)), taker: i });
                    i = i.checked_sub(1)?;
                    continue;
                }
                kind if takes_name(kind) => {
                    names.push(Name { known: None, taker: i });
                    i = self.push_of(i)?.checked_sub(1)?;
                    continue;
                }
                _ if self.0.get(i + 1).is_some_and(|next| next.is_target) => Start::Unknown,
                op::K => Start::Value(code.word(pc + 4)),
                op::LOC if a <= MAX_LOCAL_SLOT => Start::Local(desc::local(a, 0)),
                op::LOCD | op::LSEL => Start::Local(desc::local(a & 0xFFFF, a >> 16)),
                op::WVAR => Start::With(pc),
                _ => Start::Unknown,
            };
            names.reverse();
            return Some(Selection { start, at: i, names });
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

/// The value of a selection, up to the last attribute that it found.
struct Selected {
    cell: Word,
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
    is_caught: bool,
    /// Nobody can see the traces.
    is_quick: bool,
}

impl Failure {
    /// The frame of another operation of the body.
    fn frame_at(&self, operation: usize) -> ActiveFrame {
        let level = |i: usize| self.operations.0[i].level;
        self.frame.outer(level(self.failed).saturating_sub(level(operation)))
    }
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
    /// If a `tryEval` catches the error, only a dynamic name that runs again can have an effect. But a thunk that failed keeps its
    /// error with these traces, and another use of it can show them.
    pub(crate) fn add_details(&mut self, end: u32, frame: ActiveFrame, waiting: Waiting, is_caught: bool) {
        let copied =
            self.slow.copied.iter().rev().find(|copied| (1..=copied.length).contains(&end.wrapping_sub(copied.copy)));
        let part = copied.map(|copied| copied.original..copied.original + copied.length);
        let end = copied.map_or(end, |copied| end - copied.copy + copied.original);
        let is_quick = is_caught && !self.options.show_trace;
        if is_quick && !self.code.unit_of(end).is_some_and(|unit| self.code.units.get(unit).calls_for_names) {
            return;
        }
        let Some(body) = end.checked_sub(4).and_then(|pc| self.code.body_of(pc)) else { return };
        let operations = Operations::of(&self.code, body);
        let Some(failed) = operations.ending_at(end) else { return };
        let paths = self.paths_around(body, &operations, failed, part);
        let failure = Failure { operations, failed, frame, paths, is_caught, is_quick };
        self.stay_alone(|vm| vm.add_failure(&failure, waiting));
    }

    fn add_failure(&mut self, failure: &Failure, waiting: Waiting) {
        let failed = failure.failed;
        if failure.operations.0[failed].kind == op::CALL && waiting != Waiting::Not {
            self.add_called_builtin(failure);
        }
        for path in &failure.paths {
            // The names that come later were not needed yet. In the value after `or`, no name is left.
            let next = path.iter().position(|&taker| taker >= failed).unwrap_or(path.len());
            match waiting {
                Waiting::For(thunk) if path.get(next) == Some(&failed) => {
                    self.add_selection(failure, path, next + 1, thunk);
                }
                _ => self.add_selection(failure, path, next, None),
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
        if failure.is_quick {
            return;
        }
        let function = self.selected_function(failure).or_else(|| self.function_again(failure));
        if let Some(function) = function {
            let args = self.args_again(failure.operations.0[failure.failed].pc, failure.frame);
            self.add_result(function, &args);
        }
    }

    /// The function of the call, if its code is a selection or a name.
    fn selected_function(&mut self, failure: &Failure) -> Option<Word> {
        let Failure { operations, failed, .. } = failure;
        if operations.0[*failed].is_target {
            return None;
        }
        let selection = operations.selection(&self.code, failed.checked_sub(1)?)?;
        let is_quiet = |name: &Name| name.known.is_some() || operations.is_quiet(name.taker);
        if matches!(selection.start, Start::Unknown) || !selection.names.iter().all(is_quiet) {
            return None;
        }
        let names = self.names_again(failure, &selection.names);
        let selected = self.last_attribute(failure, &selection, &names)?;
        self.heap.done(selected.cell)
    }

    fn function_again(&mut self, failure: &Failure) -> Option<Word> {
        let Failure { operations, failed, .. } = failure;
        let first = operations.at(self.start_of_function(operations.0[*failed].pc)?)?;
        self.again(|vm| vm.run_part(failure, first, *failed))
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
            if let Some(function) = self.again(|vm| vm.called(function, first)) {
                self.add_result(function, others);
            }
        } else if is_builtin(inner) {
            self.add_builtin_result(inner - FIRST_BUILTIN);
        }
    }

    pub(crate) fn add_builtin_result(&mut self, number: u32) {
        let Builtin { name, last, .. } = BUILTINS[number as usize];
        let gives_cell = matches!(last, Last::Cell | Last::Value) && !is_nameless(name);
        if gives_cell && !self.error.is_about_builtin(number) {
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
            if let Some((found, at)) = self.definition(failure, &selection, &names, thunk) {
                // The set can be a selection in parentheses.
                let inner = names.len() - known;
                if has_dynamic && self.is_shown(at) {
                    let names = selection.names.get(inner..found.len()).unwrap_or_default();
                    self.with_new_texts(!failure.is_caught, |vm| vm.names_again(failure, names));
                }
                let trace = self.error.new_trace(Trace { msg: Msg::from(found.join(&b'.')), at, always: false });
                let taker = selection.names[found.len() - 1].taker;
                self.error.add(Step::Defined(trace, failure.operations.0[taker].pc));
            }
        }
        for &taker in path.iter().filter(|_| has_dynamic) {
            let Operation { pc, kind, .. } = failure.operations.0[taker];
            if takes_name(kind)
                && let Some(value) = self.with_new_texts(!failure.is_caught, |vm| vm.name_again(failure, taker))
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
        names.iter().map(|name| name.known.or_else(|| self.name_again(failure, name.taker))).collect()
    }

    /// Runs the code of a dynamic name again. `None` if it fails.
    fn name_again(&mut self, failure: &Failure, taker: usize) -> Option<Sym> {
        let first = failure.operations.push_of(taker)? + 1;
        let waiting = self.error.set_aside();
        let name = self.run_part(failure, first, taker).and_then(|value| self.need_name(value));
        self.error.resume(waiting);
        name.ok()
    }

    /// Runs a part of the body again.
    fn run_part(&mut self, failure: &Failure, first: usize, end: usize) -> Result<Word, Failed> {
        let operations = &failure.operations.0;
        let (original, end) = (operations[first].pc, operations[end].pc);
        let words = (original..end).step_by(4).map(|pc| self.code.word(pc));
        let words: Vec<u32> = words.chain([op::RET]).collect();
        let body = self.add_body(|code| code.push_body(&words, Body::THUNK));
        self.slow.copied.push(Copied { copy: self.code.body(body).pc, original, length: end - original });
        self.evaluated_in(body, failure.frame_at(first))
    }

    /// The result of something that ran before the current error. It prints nothing this time.
    fn again(&mut self, run: impl FnOnce(&mut Vm) -> Result<Word, Failed>) -> Option<Word> {
        if self.error.again >= MAX_AGAIN {
            return None;
        }
        self.error.again += 1;
        let waiting = self.error.set_aside();
        let result = quietly(|| run(self));
        self.error.resume(waiting);
        result.ok()
    }

    /// The path and the place of the last attribute that a selection had. `thunk` is the body of its value.
    fn definition(
        &mut self,
        failure: &Failure,
        selection: &Selection,
        names: &[Option<Sym>],
        thunk: Option<BodyId>,
    ) -> Option<(Vec<Vec<u8>>, Place)> {
        if let Some(Selected { path, at, .. }) = self.last_attribute(failure, selection, names) {
            return at.map(|at| (path, at));
        }
        let names: Vec<Sym> = names.iter().copied().collect::<Option<_>>()?;
        let place = Place::Binding(thunk?, *names.last()?);
        Some((names.into_iter().map(|name| self.quoted_name(name)).collect(), place))
    }

    /// `None` if the value of the start is not known.
    fn last_attribute(&mut self, failure: &Failure, selection: &Selection, names: &[Option<Sym>]) -> Option<Selected> {
        let frame = failure.frame_at(selection.at);
        let is_new = matches!(selection.start, Start::Unknown);
        let cell = match selection.start {
            Start::Local(descriptor) => frame.local(&self.code, descriptor),
            Start::Value(value) => value,
            Start::With(pc) => self.found_in_with(pc, frame)?,
            Start::Unknown => self.start_again(failure, selection.at)?,
        };
        let mut selected = Selected { cell, path: Vec::new(), at: None };
        for name in names {
            let name = (*name)?;
            let known = self.heap.done(selected.cell);
            let value = if is_new && known.is_none() { self.again(|vm| vm.forced(selected.cell)) } else { known };
            let Some(set) = value.filter(|&value| self.is_set(value)) else { break };
            let Some(found) = self.get(set, name) else { break };
            selected.cell = found;
            selected.path.push(self.quoted_name(name));
            selected.at = Some(Place::Attribute(self.origin_of(set), name));
        }
        Some(selected)
    }

    fn found_in_with(&mut self, pc: u32, frame: ActiveFrame) -> Option<Word> {
        let (count, name) = (self.code.word(pc) >> 8, self.code.word(pc + 4));
        (0..count).find_map(|i| {
            let set = self.heap.done(frame.local(&self.code, self.code.word(pc + 8 + 4 * i)))?;
            if self.is_set(set) { self.get(set, name) } else { None }
        })
    }

    /// The value of the expression that a selection starts with. `last` is its last operation.
    fn start_again(&mut self, failure: &Failure, last: usize) -> Option<Word> {
        let operations = &failure.operations;
        if failure.is_quick {
            return None;
        }
        let end = last + 1;
        let first = operations.at(self.start_of_selection(operations.0.get(end)?.pc)?)?;
        self.again(|vm| vm.run_part(failure, first, end))
    }
}
