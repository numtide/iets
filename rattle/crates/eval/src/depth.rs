//! The count of the active calls, for `max-call-depth`.
//!
//! Nobody counts when a call starts. `Machine::limit` is the lowest height of the control stack that can have too many calls.
//! At this height, the calls are counted, and there is a new limit. It is right as long as the counted records stay, so one
//! of them gets a mark. When this record goes away, the old limit comes back.
//!
//! `-`, `*`, `/` and `<` are calls for Nix, which hold the evaluation of their operands. So a record also stands for the
//! operators around the place where it goes on.
//!
//! Many builtins give a cell, and `run` forces it after the builtin. For Nix this is a part of the call.

use std::collections::HashMap;

use crate::builtins::BUILTINS;
use crate::code::{length_of, op};
use crate::details::operation_before;
use crate::run::{IN_BUILTIN, Next, Record, record};
use crate::vm::Vm;
use crate::word::*;

/// How many of these operators can lie in each other. The compiler makes calls of the inner ones.
pub(crate) const MAX_OPERATORS: u32 = 6;
/// The most calls that a record stands for: a native call that a builtin without a record makes, inside of operators.
const MOST: usize = 2 + MAX_OPERATORS as usize;
/// The count starts after the last mark. This many records without a mark are not too slow.
const FEW: usize = 64;
/// `Machine::limit` is lower by so many records while `Machine::is_pulled`.
const PULLED: usize = 1 << 36;

/// Builtins with `Last::Value` where Nix has one more level when it forces the argument.
const NESTING: [&str; 10] = [
    "abort",
    "throw",
    "toString",
    "baseNameOf",
    "__toJSON",
    "__toXML",
    "__stringLength",
    "__unsafeDiscardStringContext",
    "__unsafeDiscardOutputDependency",
    "__addDrvOutputDependencies",
];

struct Mark {
    /// The index of its record.
    place: usize,
    /// What the record had before.
    kind: u32,
    /// The calls of all records up to this one.
    calls: usize,
    /// The limit without this mark.
    limit: usize,
}

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Depth {
    marks: Vec<Mark>,
    /// `Machine::limit` as an index, for no nested functions.
    limit: usize,
    /// The calls around the task of a helper thread.
    before: usize,
    /// The answers of `calls_waiting_at`.
    waiting: HashMap<(u32, bool), usize>,
    /// The operator that is one call too many.
    pub(crate) failed: Option<u32>,
}

impl Vm {
    /// Sets `max-call-depth`. This is for before the evaluation.
    pub fn set_max_calls(&mut self, calls: u32) {
        self.machine.max_calls = calls as usize;
        self.set_limit(self.limit_after(0, 0));
    }

    /// The calls that Nix has around the work of this helper thread. It has no records now.
    pub(crate) fn set_calls_before(&mut self, calls: u32) {
        self.depth.before = calls as usize;
        self.depth.marks.clear();
        self.set_limit(self.limit_after(0, self.depth.before));
    }

    /// At least as many calls as are active now, for a helper that evaluates a part of them. With too many, it can only give up
    /// where the main thread goes on. An exact count takes longer, so it is for a deep stack.
    pub(crate) fn active_calls(&mut self) -> u32 {
        let height = self.records().len();
        let (first, calls) = self.counted();
        let native = self.native_calls() + MOST;
        let most = calls + (height - first) * MOST + native;
        let calls = if most < self.machine.max_calls / 2 { most } else { self.calls_of(height) + native };
        calls as u32
    }

    /// The limit if the first `count` records stand for `calls`.
    fn limit_after(&self, count: usize, calls: usize) -> usize {
        count + (self.machine.max_calls + 1).saturating_sub(calls) / MOST
    }

    /// How many native functions are active that Nix counts as calls. `start_call` only changes `Machine::limit`.
    fn native_calls(&self) -> usize {
        let limit = self.machine.first_record.wrapping_add(self.depth.limit);
        limit.addr().wrapping_sub(self.true_limit().addr()) / size_of::<Record>()
    }

    /// `Machine::limit` without the effect of `set_pulled`.
    fn true_limit(&self) -> *mut Record {
        self.machine.limit.wrapping_add(if self.machine.is_pulled { PULLED } else { 0 })
    }

    /// While this is on, each place that compares a height with `Machine::limit` finds the height too large. So the run loop
    /// needs no other test to find out that it is time for `collect.rs`.
    pub(crate) fn set_pulled(&mut self, is_pulled: bool) {
        let limit = self.true_limit();
        self.machine.limit = limit.wrapping_sub(if is_pulled { PULLED } else { 0 });
        self.machine.is_pulled = is_pulled;
    }

    fn set_limit(&mut self, limit: usize) {
        let nested = self.native_calls();
        self.depth.limit = limit;
        let is_pulled = std::mem::take(&mut self.machine.is_pulled);
        self.machine.limit = self.machine.first_record.wrapping_add(limit).wrapping_sub(nested);
        self.set_pulled(is_pulled);
    }

    /// How many calls are too many, if `more` calls start now.
    pub(crate) fn excess(&mut self, more: usize) -> usize {
        if self.machine.cs < self.true_limit() {
            return 0;
        }
        let height = self.records().len();
        let calls = self.calls_of(height) + self.native_calls() + more;
        let excess = calls.saturating_sub(self.machine.max_calls + 1);
        if excess == 0 {
            self.raise_limit(height);
        }
        excess
    }

    /// How many records the last count has, and their calls.
    fn counted(&self) -> (usize, usize) {
        self.depth.marks.last().map_or((0, self.depth.before), |mark| (mark.place + 1, mark.calls))
    }

    /// The calls that the first `count` records stand for. The last mark is one of them.
    fn calls_of(&mut self, count: usize) -> usize {
        let (first, calls) = self.counted();
        calls + (first..count).map(|i| self.calls_at(i)).sum::<usize>()
    }

    fn raise_limit(&mut self, height: usize) {
        let first = self.depth.marks.last().map_or(0, |mark| mark.place + 1);
        if first == height {
            return;
        }
        // A mark far below the top is not removed soon.
        let middle = first + (height - first) / 2;
        for place in [middle, height - 1] {
            let calls = self.calls_of(place + 1);
            let limit = self.limit_after(place + 1, calls);
            if limit > height + self.native_calls() || place == middle && height - first > FEW {
                self.add_mark(place, calls);
                self.set_limit(limit);
                return;
            }
        }
    }

    fn add_mark(&mut self, place: usize, calls: usize) {
        let kind = std::mem::replace(&mut self.records()[place].kind, record::MARK);
        debug_assert_ne!(kind, record::MARK, "a second mark");
        self.depth.marks.push(Mark { place, kind, calls, limit: self.depth.limit });
    }

    /// Marks a record for `collect.rs`, if it can have a mark: there is none on a higher record.
    pub(crate) fn mark(&mut self, record: usize) {
        let first = self.depth.marks.last().map_or(0, |mark| mark.place + 1);
        // The lower mark stays longer, so the next count is short.
        let lower = record.checked_sub(FEW).filter(|&lower| lower > first);
        for place in lower.into_iter().chain((record >= first).then_some(record)) {
            let calls = self.calls_of(place + 1);
            self.add_mark(place, calls);
        }
    }

    /// Gives the record after the end of the stack its kind back.
    #[cold]
    #[inline(never)]
    pub(crate) fn remove_mark(&mut self) -> u32 {
        let mark = self.depth.marks.pop().expect("a mark");
        self.set_limit(mark.limit);
        if record::is_native(mark.kind) {
            self.look_outside();
        }
        mark.kind
    }

    /// Where the kind of a record is, which can have a mark.
    pub(crate) fn place_of_kind(&mut self, place: usize) -> *mut u32 {
        if self.records()[place].kind != record::MARK {
            return &raw mut self.records()[place].kind;
        }
        let mark = self.depth.marks.binary_search_by_key(&place, |mark| mark.place).expect("the mark of a record");
        &raw mut self.depth.marks[mark].kind
    }

    /// The kind that a record had before its mark.
    pub(crate) fn kind_at(&mut self, place: usize) -> u32 {
        unsafe { *self.place_of_kind(place) }
    }

    /// Whether a `tryEval` waits.
    pub(crate) fn has_try(&mut self) -> bool {
        let is_marked = self.depth.marks.iter().any(|mark| mark.kind == record::TRY);
        is_marked || self.records().iter().any(|record| record.kind == record::TRY)
    }

    /// The calls that no record has when a native function runs.
    pub(crate) fn calls_of_native(&mut self) -> usize {
        let pc = self.native_place();
        (pc & IN_BUILTIN) as usize + self.operators_around(pc & !IN_BUILTIN)
    }

    /// The calls that wait at an address: operators, and a builtin in front of it whose result is a thunk that runs.
    fn calls_waiting_at(&mut self, pc: u32, is_thunk: bool) -> usize {
        if let Some(&known) = self.depth.waiting.get(&(pc, is_thunk)) {
            return known;
        }
        let has_builtin =
            is_thunk && operation_before(&self.code, pc).is_some_and(|pc| self.code.word(pc) & 0xFF == op::CALL);
        let calls = self.operators_from(pc).len() + has_builtin as usize;
        self.depth.waiting.insert((pc, is_thunk), calls);
        calls
    }

    fn calls_at(&mut self, place: usize) -> usize {
        let record = self.records()[place];
        let waiting = if is_thunk(record.kind) {
            self.calls_waiting_at(record.pc, true)
        } else if matches!(record.kind & 0xFF, record::RETURN | record::NATIVE | record::BUILTIN) {
            let is_nested = record.kind as u8 == record::BUILTIN as u8
                && NESTING.contains(&BUILTINS[(record.kind >> 8) as usize].name);
            is_nested as usize + (record.pc & IN_BUILTIN) as usize + self.operators_around(record.pc & !IN_BUILTIN)
        } else {
            0
        };
        self.is_call(&record) as usize + waiting
    }

    /// Whether Nix has a call for this record. A native force is a part of a call that is counted already, or of an operator.
    fn is_call(&self, record: &Record) -> bool {
        const NATIVE_CALL: u32 = record::NATIVE | (Next::Apply as u32) << 8;
        if is_thunk(record.kind) {
            return self.heap.is_applying(record.kind);
        }
        // Without the stamp of a native call.
        matches!(record.kind & 0xFFFF, record::RETURN | record::FUNCTOR | NATIVE_CALL)
    }

    /// How many operators hold the code that goes on at `pc`, or have their operation there.
    pub(crate) fn operators_around(&mut self, pc: u32) -> usize {
        self.calls_waiting_at(pc, false)
    }

    /// The addresses of these operators, the inner one first. They come later in the same body.
    fn operators_from(&self, pc: u32) -> Vec<u32> {
        let (mut at, mut found) = (pc, Vec::new());
        while at != 0 {
            let word = self.code.word(at);
            let operands = match word & 0xFF {
                op::RET | op::LATE => break,
                op::SUB | op::MUL | op::DIV => word >> 8,
                op::JLT | op::JNLT => self.code.word(at + 4),
                _ => 0,
            };
            if at - 4 * operands < pc {
                found.push(at);
            }
            at += 4 * length_of(word);
        }
        found
    }

    /// The error is in the operator with this number around `pc`, from the inside out. The number 0 is the operation itself.
    pub(crate) fn note_failed(&mut self, pc: u32, number: usize) {
        let operators = self.operators_from(pc);
        self.depth.failed = number.checked_sub(1).and_then(|i| operators.get(i).or(operators.last())).copied();
    }
}
