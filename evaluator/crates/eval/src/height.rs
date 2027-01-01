//! How many calls the evaluation of a thunk needed in a helper thread, for `max-call-depth`.
//!
//! Nix evaluates a thunk where somebody needs it first, and that is an error if too many calls are active there. So a helper
//! writes the height of each evaluation to the state of the thunk, and the main thread looks at it when it uses the value for
//! the first time. What a helper reads from another one counts as if it ran here.
//!
//! A low height is the number of records in the control stack, and each of them stands for as many calls as a record can. That
//! is too much for a long chain of thunks. So a high one is a number of calls: those of the thunk that needed most, and the
//! records in front of it are counted.
//!
//! An evaluation that did something in the order of Nix has the number of its span in place of the height. See `early.rs`.

use crate::depth::MOST_ALONE;
use crate::heap::{FIRST_OBJECT, at, read_shared, state};
use crate::par;
use crate::run::Record;
use crate::vm::Vm;
use crate::word::*;

/// A height is in the bits of a state after `EARLY`.
const UNIT: u32 = 2 * state::EARLY;
/// The first height that is a number of calls.
const HIGH: u32 = 1024 * UNIT;
const _: () = assert!(size_of::<Record>() == UNIT as usize);
/// So many calls are too many for everybody. The state of a thunk may not look like the word of an object: see `old.rs`.
const MOST: u32 = (FIRST_OBJECT - HIGH) / UNIT - 1;
/// The first number of a span. No word of an object or of a thunk is above it.
const SPAN: u32 = FIRST_IMMEDIATE;
const _: () = assert!(SPAN.is_multiple_of(UNIT));

/// The number of the span in a state. Two arguments of an application can look like such a state, with any number.
#[inline(always)]
pub(crate) fn span_in(state: u32) -> Option<u32> {
    (state >= SPAN && state & (state::EARLY | 3) == state::EARLY | state::DONE).then(|| (state - SPAN) / UNIT)
}

/// The state with the height of its span, after the main thread has used this.
pub(crate) fn without_span(state: u32, height: u32) -> u32 {
    (state % UNIT) | (height * UNIT)
}

/// The fields of `Vm` for this module, in a helper. Both are for the thunk that runs now.
#[derive(Default)]
pub(crate) struct Heights {
    /// The end of the control stack that it needed, in bytes. A low height that it read counts.
    top: u32,
    /// The most calls that it needed for something with a high height, from its own record on.
    calls: u32,
}

impl Vm {
    /// The place in the control stack in bytes.
    #[inline(always)]
    fn level(&self, place: *mut Record) -> u32 {
        (place.addr() - self.machine.first_record.addr()) as u32
    }

    /// After the push of the record of a thunk. The result is the new `sp`.
    #[inline(always)]
    pub(crate) unsafe fn open_height(&mut self, record: *mut Record, sp: *mut u32) -> *mut u32 {
        let own = Heights { top: self.level(record), calls: 0 };
        let outer = std::mem::replace(&mut self.heights, own);
        let start = std::mem::replace(&mut self.early.start, self.early.size);
        // SAFETY: a free place of the operand stack. The evaluation of the thunk starts above it.
        unsafe {
            *sp = outer.top;
            *sp.add(1) = outer.calls;
            *sp.add(2) = start;
            sp.add(3)
        }
    }

    /// At the end of a thunk. The result is its height, as a part of its state.
    #[inline(always)]
    pub(crate) unsafe fn close_height(&mut self, record: *mut Record) -> u32 {
        // SAFETY: as here.
        let (height, start) = unsafe { self.end_height(record) };
        if self.early.size == start { height } else { self.close_span(start, height) }
    }

    /// As `close_height`, for a thunk that failed.
    pub(crate) unsafe fn close_failed(&mut self, record: *mut Record) {
        // SAFETY: as here.
        let (_, start) = unsafe { self.end_height(record) };
        self.lose_span(start);
    }

    #[inline(always)]
    unsafe fn end_height(&mut self, record: *mut Record) -> (u32, u32) {
        // SAFETY: `open_height` wrote it.
        let (outer, outer_start) = unsafe {
            let saved = (*record).stack();
            (Heights { top: *saved, calls: *saved.add(1) }, *saved.add(2))
        };
        let start = std::mem::replace(&mut self.early.start, outer_start);
        let Heights { top, calls } = std::mem::replace(&mut self.heights, outer);
        let mut height = top - self.level(record);
        if height < HIGH && calls == 0 {
            self.heights.top = self.heights.top.max(top);
        } else {
            height = self.close_high(record, height, calls);
        }
        (height, start)
    }

    #[cold]
    #[inline(never)]
    fn close_span(&mut self, start: u32, height: u32) -> u32 {
        match self.end_span(start, height / UNIT) {
            Ok(Some(number)) => SPAN + number * UNIT,
            _ => height,
        }
    }

    /// The height in the state of a thunk, whose value this thread is about to use.
    #[cold]
    #[inline(never)]
    fn height_of_span(&mut self, height: u32) -> u32 {
        if height < SPAN { height } else { self.use_span((height - SPAN) / UNIT) * UNIT }
    }

    #[cold]
    #[inline(never)]
    fn close_high(&mut self, record: *mut Record, height: u32, calls: u32) -> u32 {
        let calls = calls.max(height / UNIT * self.calls_of_record());
        let height = HIGH + calls.min(MOST) * UNIT;
        self.note_high(height, record);
        height
    }

    /// The most calls that a record stands for in all code until now.
    fn calls_of_record(&self) -> u32 {
        MOST_ALONE as u32 + self.code.most_operators()
    }

    /// The use of the value of a thunk with this state at the place `cs`.
    #[inline(always)]
    pub(crate) fn note_height(&mut self, state: u32, cs: *mut Record) {
        let mut height = state & !(UNIT - 1);
        if height >= HIGH {
            height = self.height_of_span(height);
            if height >= HIGH {
                return self.note_high(height, cs);
            }
        }
        if height != 0 {
            self.heights.top = self.heights.top.max(self.level(cs) + height);
        }
    }

    #[cold]
    #[inline(never)]
    fn note_high(&mut self, height: u32, cs: *mut Record) {
        let inner = (height - HIGH) / UNIT;
        let Some(records) = self.records_since_thunk(cs) else { return };
        if self.heights.calls < inner + records as u32 * self.calls_of_record() {
            self.heights.calls = self.heights.calls.max(inner + self.calls_of_last(records) as u32);
        }
    }

    /// The stack has this height, but perhaps no thunk that runs there.
    pub(crate) fn note_top(&mut self, cs: *mut Record) {
        self.heights.top = self.heights.top.max(self.level(cs));
    }

    /// Before the use of the value of a thunk that is done, at the place `cs`. False if this can be too deep for Nix.
    /// After many errors a session has one thread, and values of its helpers are left.
    #[inline(always)]
    pub(crate) fn may_use<const HELPER: bool>(&mut self, thunk: *mut u32, state: u32, cs: *mut Record) -> bool {
        if HELPER {
            self.note_height(state, cs);
            return true;
        }
        state & state::EARLY == 0 || self.use_early(thunk, state, cs)
    }

    /// The value of a cell, if it is there and may be used at the place `cs`.
    #[inline(always)]
    pub(crate) fn known<const HELPER: bool>(&mut self, cell: Word, cs: *mut Record) -> Option<Word> {
        if !HELPER || !is_thunk(cell) {
            return self.heap.settled(cell);
        }
        // SAFETY: the address of a thunk.
        let (state, value) = unsafe { read_shared::<true>(at(cell)) };
        if state & 3 != state::DONE {
            return None;
        }
        self.note_height(state, cs);
        Some(value)
    }

    /// As `may_use`, for the main thread and a value that is `EARLY`.
    #[inline(never)]
    pub(crate) fn use_early(&mut self, thunk: *mut u32, state: u32, cs: *mut Record) -> bool {
        // SAFETY: the state of a thunk that is done. Another thread can read it now.
        unsafe { par::publish(thunk, state & (state::EARLY - 1)) };
        let mut height = state & !(UNIT - 1);
        if height >= HIGH {
            height = self.height_of_span(height);
        }
        let is_low = height < HIGH && cs.wrapping_add((height / UNIT) as usize) < self.machine.limit.get();
        // After a stop, the limit is wrong, and the next call ends the evaluation.
        is_low
            || self.has_calls_for(cs, height)
            || native::host::was_stopped()
            || self.need_order("perhaps too many calls").is_ok()
    }

    /// Whether an evaluation with this height has surely not too many calls at the place `cs`.
    #[cold]
    #[inline(never)]
    fn has_calls_for(&mut self, cs: *mut Record, height: u32) -> bool {
        let calls = if height < HIGH { height / UNIT * self.calls_of_record() } else { (height - HIGH) / UNIT };
        calls < MOST && self.active_calls_at(cs) + calls as usize <= self.machine.max_calls
    }
}
