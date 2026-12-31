//! The count of the active calls, for `max-call-depth`.
//!
//! Nobody counts when a call starts. `Machine::limit` is the lowest height of the control stack that can have too many calls.
//! At this height, the calls are counted, and there is a new limit. It is right as long as the counted records and the native
//! functions below them stay, so one of them gets a mark. When this record goes away, the old limit comes back.
//!
//! `-`, `*`, `/` and `<` are calls for Nix, which hold the evaluation of their operands. So a record also stands for the
//! operators around the place where it goes on.
//!
//! Many builtins give a cell, and `run` forces it after the builtin. For Nix this is a part of the call.

use crate::builtins::BUILTINS;
use crate::code::{length_of, op};
use crate::details::operation_before;
use crate::error::Place;
use crate::run::{IN_BUILTIN, Next, Record, record};
use crate::vm::Vm;
use crate::word::*;

/// How many of these operators can lie in each other. The compiler makes calls of the inner ones.
pub(crate) const MAX_OPERATORS: u32 = 6;
/// The most calls that a record stands for: a native call that a builtin without a record makes,
pub(crate) const MOST_ALONE: usize = 2;
/// and the operators around it.
const MOST: usize = MOST_ALONE + MAX_OPERATORS as usize;
/// This many records can be counted again and again.
const FEW: usize = 64;
/// `active_calls` counts at most about so many.
const SPAN: usize = 512;
/// The places of `Depth::waiting`.
const KNOWN: usize = 1 << 12;
/// `Machine::limit` is lower by so many records while `Machine::is_pulled`.
pub(crate) const PULLED: usize = 1 << 36;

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
    /// At least so many native functions stay as long as this record does.
    native: usize,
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
    /// The last answers of `calls_waiting_at`: what it was asked, and the calls. `height.rs` asks very often.
    waiting: Vec<(u32, u32)>,
    /// The operator that is one call too many.
    pub(crate) failed: Option<u32>,
}

impl Vm {
    /// Sets `max-call-depth`. This is for before the evaluation.
    pub fn set_max_calls(&mut self, calls: u32) {
        self.machine.max_calls = calls as usize;
        self.set_limit(self.limit_after(0, 0, 0));
    }

    /// The calls that Nix has around the work that this thread starts now. It has no records.
    pub(crate) fn set_calls_before(&mut self, calls: u32) {
        self.depth.before = calls as usize;
        self.depth.marks.clear();
        self.depth.limit = self.limit_after(0, self.depth.before, 0);
        // `stop` of the host can have changed it. The end of the last question can have come before the look that `pull` wants.
        let is_pulled = std::mem::take(&mut self.machine.is_pulled);
        self.machine.limit.set(self.machine.first_record.wrapping_add(self.depth.limit));
        self.set_pulled(is_pulled);
    }

    /// The host has made so many calls around the next work of this thread, or they end.
    pub(crate) fn count_calls_outside(&mut self, calls: u32, start: bool) {
        let limit = self.machine.limit.get();
        let calls = calls as usize;
        self.machine.limit.set(if start { limit.wrapping_sub(calls) } else { limit.wrapping_add(calls) });
    }

    /// The calls that are active now.
    pub(crate) fn depth_now(&mut self) -> u32 {
        let height = self.records().len();
        (self.calls_of(height) + self.native_calls() + self.calls_of_native()) as u32
    }

    /// Lets the host end the work of this thread. See `native::host`.
    pub(crate) fn watch_limit(&mut self) {
        native::host::watch(self.par.me, std::ptr::from_mut(&mut self.machine.limit).cast());
    }

    /// The calls that are active at the place `cs`, where the main thread is.
    pub(crate) fn active_calls_at(&mut self, cs: *mut Record) -> usize {
        self.machine.cs = cs;
        let height = self.records().len();
        self.calls_of(height) + self.native_calls()
    }

    /// How many records the thunk that runs has up to the place `cs`, with its own one. `None` if no thunk runs.
    pub(crate) fn records_since_thunk(&mut self, cs: *mut Record) -> Option<usize> {
        self.machine.cs = cs;
        let height = self.records().len();
        (1..=height).find(|&count| is_thunk(self.kind_at(height - count)))
    }

    /// The calls of so many records at the end.
    pub(crate) fn calls_of_last(&mut self, count: usize) -> usize {
        let height = self.records().len();
        (height - count..height).map(|place| self.calls_at(place)).sum()
    }

    /// At least as many calls as are active now, for a helper that evaluates a part of them. With too many, it can only give up
    /// where the main thread goes on. An exact count takes longer, so it is for a deep stack.
    pub(crate) fn active_calls(&mut self) -> u32 {
        let height = self.records().len();
        let (first, calls, _) = self.counted();
        let native = self.native_calls() + MOST;
        let most = calls + (height - first) * MOST + native;
        if most < self.machine.max_calls / 2 {
            return most as u32;
        }
        if height - first > SPAN {
            self.mark_first(|place, _| place + 1 == height);
        }
        (self.calls_of(height) + native) as u32
    }

    /// The limit if the first `count` records stand for `calls`, and at least `native` native functions stay as long as they do.
    fn limit_after(&self, count: usize, calls: usize, native: usize) -> usize {
        count + native + (self.machine.max_calls + 1).saturating_sub(calls + native) / MOST
    }

    /// How many native functions are active that Nix counts as calls. `start_call` only changes `Machine::limit`.
    fn native_calls(&self) -> usize {
        let limit = self.machine.first_record.wrapping_add(self.depth.limit);
        limit.addr().wrapping_sub(self.true_limit().addr()) / size_of::<Record>()
    }

    fn set_limit(&mut self, limit: usize) {
        let nested = self.native_calls();
        self.depth.limit = limit;
        let is_pulled = std::mem::take(&mut self.machine.is_pulled);
        self.machine.limit.set(self.machine.first_record.wrapping_add(limit).wrapping_sub(nested));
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

    /// How many records the last count has, their calls, and `Mark::native`.
    fn counted(&self) -> (usize, usize, usize) {
        self.depth.marks.last().map_or((0, self.depth.before, 0), |mark| (mark.place + 1, mark.calls, mark.native))
    }

    /// The calls that the first `count` records stand for. The last mark is one of them.
    fn calls_of(&mut self, count: usize) -> usize {
        let (first, calls, _) = self.counted();
        calls + (first..count).map(|i| self.calls_at(i)).sum::<usize>()
    }

    /// Marks a record that gives at least half of the new room above the stack. The lowest one of them stays longest, and the next
    /// count starts there. A mark at the top would go away with its record, so a deep stack would be counted again and again.
    fn raise_limit(&mut self, height: usize) {
        let (first, ..) = self.counted();
        let native = self.native_calls();
        let needed = height + native;
        let calls = self.calls_of(height);
        let room = self.limit_after(height, calls, native) - needed;
        self.mark_first(|place, limit| limit > needed + room / 2 || place + 1 == height && height - first > FEW);
    }

    /// Marks the first record that is good, if there is one. `is_good` gets its place and the limit after it.
    fn mark_first(&mut self, is_good: impl Fn(usize, usize) -> bool) {
        let (first, mut calls, mut native) = self.counted();
        for place in first..self.records().len() {
            calls += self.calls_at(place);
            let kind = self.records()[place].kind;
            if record::is_native(kind) {
                let started_later = self.machine.native_depth - record::native_depth(kind);
                native = native.max(self.native_calls().saturating_sub(started_later as usize));
            }
            let limit = self.limit_after(place + 1, calls, native);
            if is_good(place, limit) {
                self.records()[place].kind = record::MARK;
                self.depth.marks.push(Mark { place, kind, calls, native, limit: self.depth.limit });
                self.set_limit(limit);
                return;
            }
        }
    }

    /// Marks a record for `collect.rs`, if it can have a mark: there is none on it or on a higher one.
    pub(crate) fn mark(&mut self, record: usize) {
        // The lower mark stays longer, so the next count is short.
        for wanted in [record.saturating_sub(FEW), record] {
            if wanted >= self.counted().0 {
                self.mark_first(|place, _| place == wanted);
            }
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

    /// The kind that a record had before its mark.
    pub(crate) fn kind_at(&mut self, place: usize) -> u32 {
        // SAFETY: a record or a mark, which nothing changes here.
        unsafe { *self.place_of_kind(place) }
    }

    /// `Machine::limit` without the effect of `set_pulled`.
    fn true_limit(&self) -> *mut Record {
        self.machine.limit.get().wrapping_add(if self.machine.is_pulled { PULLED } else { 0 })
    }

    /// While this is on, each place that compares a height with `Machine::limit` finds the height too large. So the run loop
    /// needs no other test to find out that it is time for `collect.rs`.
    pub(crate) fn set_pulled(&mut self, is_pulled: bool) {
        let limit = self.true_limit();
        self.machine.limit.set(limit.wrapping_sub(if is_pulled { PULLED } else { 0 }));
        self.machine.is_pulled = is_pulled;
        // `stop` can come at any time, and this must not write over its limit.
        if !is_pulled && native::host::was_stopped() {
            self.machine.limit.set(std::ptr::without_provenance_mut(native::host::STOPPED_LIMIT));
        }
    }

    /// Where the kind of a record is, which can have a mark.
    pub(crate) fn place_of_kind(&mut self, place: usize) -> *mut u32 {
        if self.records()[place].kind != record::MARK {
            return &raw mut self.records()[place].kind;
        }
        let mark = self.depth.marks.binary_search_by_key(&place, |mark| mark.place).expect("the mark of a record");
        &raw mut self.depth.marks[mark].kind
    }

    /// Whether a `tryEval` waits, or a host that ignores errors. After an evaluation in order, nothing finds the lines of an error
    /// later, so it needs them now: the host can ask for the same value again.
    pub(crate) fn has_try(&mut self) -> bool {
        let is_marked = self.depth.marks.iter().any(|mark| mark.kind == record::TRY);
        let is_tried = self.host.is_tried && self.has_second_pass();
        is_marked || is_tried || self.records().iter().any(|record| record.kind == record::TRY)
    }

    /// The calls that no record has when a native function runs.
    pub(crate) fn calls_of_native(&mut self) -> usize {
        let pc = self.native_place();
        (pc & IN_BUILTIN) as usize + self.operators_around(pc & !IN_BUILTIN)
    }

    /// The calls that wait at an address: operators, and a builtin in front of it whose result is a thunk that runs.
    fn calls_waiting_at(&mut self, pc: u32, is_thunk: bool) -> usize {
        let (asked, place) = (pc | is_thunk as u32, (pc / 2 + is_thunk as u32) as usize % KNOWN);
        if let Some(&(_, calls)) = self.depth.waiting.get(place).filter(|known| known.0 == asked) {
            return calls as usize;
        }
        let has_builtin =
            is_thunk && operation_before(&self.code, pc).is_some_and(|pc| self.code.word(pc) & 0xFF == op::CALL);
        let calls = self.operators_from(pc).len() + has_builtin as usize;
        self.depth.waiting.resize(KNOWN, (0, 0));
        self.depth.waiting[place] = (asked, calls as u32);
        calls
    }

    fn calls_at(&mut self, place: usize) -> usize {
        let record = Record { kind: self.kind_at(place), ..self.records()[place] };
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
        // The upper half of a native record has other things.
        matches!(record.kind & 0xFFFF & !record::HAS_LOOK, record::RETURN | record::FUNCTOR | NATIVE_CALL)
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

    /// The error is in the operator with this number around `pc`, from the inside out. The number 0 is the operation itself. A
    /// larger number is the level of a builtin in `NESTING`, which has no place in Nix.
    pub(crate) fn note_failed(&mut self, pc: u32, number: usize) {
        let operators = self.operators_from(pc);
        self.depth.failed = number.checked_sub(1).and_then(|i| operators.get(i)).copied();
        self.error.current.at = if number > operators.len() { Place::Unknown } else { Place::Caller };
    }
}
