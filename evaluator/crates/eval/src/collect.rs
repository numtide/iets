//! Frees what nobody can reach, inside of one evaluation.
//!
//! # The rule for all code of the evaluator
//!
//! 1. Only a *safe point* frees or moves something. There are four: the start of a function in `run`, the end of a call whose
//!    record has a mark (`end_marked`), the macro `safe_point` in a long loop of native code, and `Vm::between_results`. An
//!    allocation is not a safe point.
//! 2. Native code can keep words, addresses and slices of the heap while it forces a cell or calls a function. What existed
//!    before that stays where it is: a safe point in there only frees what was made later. So a new builtin needs nothing.
//! 3. A builtin with a `safe_point` says that it has no words but its arguments and those that it names there. All other
//!    words, addresses and slices that it had are wrong after the call. Only the function in the table of the builtins can say so.
//!    A function that it calls needs a `Caller`, and it gives `Caller::Any` to what it calls while it has other words.
//!    The same holds for `Vm::ready`, `Vm::opened` and all functions with a `Caller`: what the native code has goes into `held`, or onto
//!    the stack of `Vm::keep` if something in between has its own `Caller`.
//! 4. The program has only handles while it calls something that takes `Caller::Program`.
//! 5. A safe point can free a `ShapeId`, an `OriginId` or its list, and the number of an error, if nothing live has it. An origin or
//!    an error can get this number again. Native code keeps the shapes and origins that are older than its `run`. Code that reads an
//!    origin after a call with a safe point of its own makes this call inside of `Vm::keeping`, and it reads a shape again from its
//!    set. An error that has to wait goes to `Errors::set_aside`.
//! 6. What outlives a safe point in a field of `Vm`, and is a word or comes from one, such as a key or a hash, belongs to
//!    `move_tables` in `tables.rs`. That function names all fields, so a new one does not compile without an answer. A table that
//!    only makes something faster goes into `ByWord`. A new `static` or `thread_local` must have no words.
//! 7. A word in the code stays good only if `keep_all` comes after it, and only the main thread can do that. A helper has to stop.
//! 8. An answer about a cell is old as soon as something is forced or called, also if the word is still the same: a thunk has a
//!    value now, a text has a symbol now. So a loop asks again after each item that was not done. See `elem`.
//! 9. A new kind of object needs its size and its cells in `mark.rs` and `slide.rs`, and in `old.rs` if something writes to it
//!    after it was made. An operation that reads a slot needs an `Arg` or an `Operand` that `uses.rs` knows.
//!
//! With `Options::collect_stress`, each safe point frees all that it can, and what is freed gets a pattern that no value has. So
//! a break of the rule soon gives a crash or a wrong value. A debug build also checks after each collection and each way back that
//! every word in the heap and in the tables is the start of something.
//!
//! # How a safe point knows what native code has
//!
//! It does not. Each `run` pushes a `NATIVE` record, which stands for the native code below it, and writes down where the heap ends
//! (`Machine::starts`). All that this native code can have lies before this place, the *fence*. A collection reads the whole part
//! before the fence as roots, and frees and moves only the part after it. The records and the operand stack from there on belong to
//! `run`, which has nothing else when a function starts.
//!
//! So a loop in Nix code can free all that it made. Native code that waits in `Vm::opened` or `Vm::ready` has said what it has: it is
//! *open*, its words are roots, and the fence is that of the next lower native code that is not. In Nixpkgs, nearly all code runs below
//! `derivationStrict`, `map`, `foldl'` or a comparison. If one of them is not open, all garbage before it stays, for example the whole
//! system before this one. For shapes and origins, the first look at the heap after such a start notes how many there are (`Look`),
//! because that needs a lock. So the ones that came between both stay until the native code ends.
//!
//! Native code that makes much without a frame, such as `//`, calls `Vm::look_soon`, or the next look would come too late.
//!
//! With several threads, only the main thread has safe points, and no helper works during a collection: see `pause.rs`.

mod area;
#[cfg(debug_assertions)]
mod check;
mod cut;
mod goal;
mod held;
mod mark;
mod old;
mod pause;
mod results;
mod roots;
mod slide;
mod tables;
mod team;
#[cfg(test)]
mod tests;
mod uses;

use std::sync::atomic::{AtomicU8, Ordering};

use crate::builtins::{BUILTINS, internal_builtin};
use crate::code::{Code, table};
use crate::error::Place;
use crate::heap::{EndWords, FIRST_OBJECT, at, state, word_of};
use crate::par;
use crate::run::{IN_BUILTIN, Next, Record, Regs, record};
use crate::sys::{self, OPERANDS_END};
use crate::vm::Vm;
use crate::word::*;

pub(crate) use goal::FIRST_GOAL;
pub use held::{Caller, Handle, Held, Seen};
pub use results::Results;

use area::Area;
use goal::{Goal, Weight};
use held::{AllOpened, Handles};
use mark::{Ground, Marker};
use old::Crossings;
use results::Copy;
use roots::SortedRoots;
use slide::{DEAD, Slide};
use team::Crew;
use uses::Uses;

const MIB: usize = 1 << 20;
/// After a look that was too far inside to free enough, a place that is not further outside waits for this part of the heap.
const NEXT_TRY: usize = 256;
/// No value has this word in it. As a header, it has no kind.
const POISON: u32 = 0xC0C0_C0C0;

/// A safe point of native code between two steps of a loop: `safe_point!(vm, caller, [WORD..], [HELD..])`. The variables get the
/// new words. See the rule above. It also asks if this thread has to end: see `ahead.rs`.
#[macro_export]
macro_rules! safe_point {
    ($vm:expr, $caller:expr, [$($word:ident),*], [$($held:expr),*]) => {
        if $vm.heap.is_past_outer_limit() {
            $vm.go_on_ahead()?;
            [$($word),*] = $vm.safe_point_now($caller, [$($word),*], &mut [$(&mut $held),*]);
        }
    };
}

/// The fields of `Vm` for this module.
pub(crate) struct Collector {
    /// The upper records have the later ones.
    looks: Vec<Look>,
    /// Everything before this stays for ever, because the code has words of it.
    floor: EndWords,
    floor_births: Births,
    goal: Goal,
    /// A collection comes at one of these words, too, because the room for objects or that for thunks is nearly full.
    full: EndWords,
    /// This is a helper, or a helper has left with its part of the heap.
    pub is_off: bool,
    /// The helpers have no room, until the end of `Goal::is_resting`.
    is_resting: bool,
    /// Where the heap ended after the last collection.
    settled: EndWords,
    /// Places where an object starts, for `old.rs`.
    borders: Vec<EndWords>,
    crossings: Crossings,
    /// Other threads can make a part of the heap. It stays true.
    is_mixed: bool,
    /// One thread has made all before this, and nothing before a fence up to here has words of what comes after it.
    single_until: EndWords,
    /// For a helper: see `Team::is_other_pause`.
    last_pause: u32,
    /// The last look that was too far inside: the first record of its `run`, and the bytes in the heap.
    tried: (usize, usize),
    /// See `collect_all`.
    wants_all: bool,
    /// How often the heap was collected, and how often a copy of it went back.
    pub(crate) count: u64,
    returns: u64,
    /// See `results.rs`. Nothing before its ends has moved since.
    copy: Option<Copy>,
    /// How many copies there were.
    copies: u64,
    /// The places that native code reads after a call with a safe point of its own. See `Vm::keeping`.
    places: Vec<Place>,
    /// See `Vm::keep`.
    kept: Vec<Word>,
    opened: AllOpened,
    /// The highest `Vm::first_closed` of all looks.
    #[cfg(test)]
    most_closed: usize,
    /// The safe points after the last collection, and all of them, for `Options::collect_stress`.
    points: usize,
    all_points: usize,
    /// See `look_in_test`.
    waits_for_new: bool,
    /// The bytes after the fence, in all collections of a test.
    tested: usize,
    /// How many bytes the heap had at the last `look_at_memory_inside`.
    measured: usize,
    handles: Handles,
    /// Not in a helper.
    uses: Option<Uses>,
}

/// The first look at the heap since the start of some `run`s, whose `NATIVE` records follow each other. See `Births`.
struct Look {
    /// The last one of these records.
    last: usize,
    births: Births,
}

/// How many shapes and origins there were. Native code can have these numbers.
#[derive(Clone, Copy, Default)]
struct Births {
    shapes: ShapeId,
    origins: OriginId,
}

/// What the code has at a safe point, without its records and the tables.
enum Active<'a, 'h> {
    /// The upper record gets this value.
    Value(&'a mut Word),
    /// A function starts.
    Function(&'a mut Regs),
    /// The arguments on the operand stack, the variables, and `pc` and `fp` of the code that goes on after a builtin.
    Native { args: *mut u32, words: &'a mut [Word], held: &'a mut [&'h mut dyn Held], caller: Option<*mut Record> },
}

impl Collector {
    pub fn new(is_off: bool) -> Collector {
        let floor = EndWords { objects: FIRST_OBJECT, thunks: FIRST_THUNK };
        Collector {
            looks: Vec::new(),
            floor,
            floor_births: Births::default(),
            goal: Goal::default(),
            full: floor,
            is_off,
            is_resting: false,
            settled: floor,
            borders: Vec::new(),
            crossings: Crossings::default(),
            is_mixed: par::is_on(),
            single_until: EndWords { objects: Word::MAX, thunks: Word::MAX },
            last_pause: 0,
            tried: (usize::MAX, 0),
            wants_all: false,
            count: 0,
            returns: 0,
            copy: None,
            copies: 0,
            places: Vec::new(),
            kept: Vec::new(),
            opened: AllOpened::NONE,
            #[cfg(test)]
            most_closed: 0,
            points: 0,
            all_points: 0,
            waits_for_new: false,
            tested: 0,
            measured: 0,
            handles: Handles::default(),
            uses: None,
        }
    }

    /// Whether no native code has given something to keep.
    pub(super) fn is_empty(&mut self) -> bool {
        self.places.is_empty()
            && self.kept.is_empty()
            && self.opened.is_empty()
            && self.handles.words().next().is_none()
    }

    /// `last` is the upper record that has a look. The records of all later looks are gone.
    fn keep_looks(&mut self, last: Option<usize>) {
        let Some(last) = last else { return self.looks.clear() };
        let kept = self.looks.partition_point(|look| look.last < last);
        self.looks.truncate(kept + 1);
        self.looks[kept].last = last;
    }
}

impl Vm {
    /// Lets the next start of a function look at the heap.
    #[cold]
    #[inline(never)]
    pub(crate) fn pull(&mut self) {
        if self.collector.is_off {
            self.look_at_memory();
        } else {
            self.set_pulled(true);
        }
    }

    /// For native code that makes much without any frame. The run loop looks at the heap only when it makes one.
    pub(crate) fn look_soon(&mut self) {
        if self.heap.is_past_limit() && !self.machine.is_pulled {
            self.pull();
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn pull_with(&mut self, frame: *mut u32) -> *mut u32 {
        self.pull();
        frame
    }

    /// Lets the next start of a function look at the heap, also if it has not grown.
    pub(crate) fn look_at_next_start(&mut self) {
        self.collector.tried = (usize::MAX, 0);
        self.pull();
    }

    /// If a look here is no use, the end of this `run` is the next chance.
    fn look_after_run(&mut self) {
        let native = self.collector.tried.0.wrapping_sub(1);
        if native < self.records().len() && record::is_native(self.records()[native].kind) {
            self.mark(native);
        }
    }

    /// A `run` with a mark ends. What comes next can free more.
    pub(crate) fn look_outside(&mut self) {
        if self.heap.is_past_outer_limit() {
            self.pull();
        }
    }

    /// Whether a look can have another result than the last one that was too far inside.
    fn is_time_to_try(&mut self) -> bool {
        let (first, bytes) = self.collector.tried;
        self.records().len() < first || bytes_before(self.heap.end_words()) >= bytes + bytes / NEXT_TRY
    }

    pub(crate) fn look_later(&mut self) {
        if self.collector.is_off {
            return self.look_at_memory();
        }
        self.collector.tried = (usize::MAX, 0);
        if self.options.collect_stress == 0 {
            let step = self.next_step(0);
            self.heap.look_after(step, false);
        } else if self.has_many_tests() {
            self.heap.look_after(MIB, false);
        } else {
            self.heap.look_after(0, true);
            self.pull();
        }
    }

    /// A test with very many safe points or a large heap would take hours if it looked at each of them.
    fn has_many_tests(&self) -> bool {
        const MOST_BYTES: usize = 1 << 32;
        self.collector.all_points >= 200_000 || self.collector.count >= 10_000 || self.collector.tested >= MOST_BYTES
    }

    /// How often this evaluation has freed something.
    pub fn collections(&self) -> u64 {
        self.collector.count
    }

    /// How often it went back to an older heap.
    pub fn returns(&self) -> u64 {
        self.collector.returns
    }

    /// Everything in the heap stays for ever.
    pub(crate) fn keep_all(&mut self) {
        let is_shared = self.heap.is_shared();
        self.collector.floor = if is_shared { self.heap.ends_at_start::<true>().words() } else { self.heap.own_ends() };
        self.collector.floor_births = self.births();
    }

    fn births(&self) -> Births {
        Births { shapes: self.shapes.len() as ShapeId, origins: self.origins.len() as OriginId }
    }

    /// A function starts, and the heap is past its limit.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn collect_in_code(&mut self, regs: &mut Regs) -> Next {
        if self.machine.is_pulled {
            self.set_pulled(false);
            (self.machine.sp, self.machine.cs) = (regs.sp, regs.cs);
            regs.acc = NULL;
            if self.is_time_to_try() {
                unsafe { self.look(Active::Function(regs)) };
            } else {
                self.look_after_run();
            }
        }
        Next::Run
    }

    /// `record` is the top one, and it gets the value `acc`. Gives it its kind back. This is a safe point, too: a function that is
    /// called directly has none at its start.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn end_marked(&mut self, record: *mut Record, sp: *mut u32, mut acc: Word) -> Word {
        unsafe {
            (*record).kind = self.remove_mark();
            if self.machine.is_pulled && !record::is_native((*record).kind) {
                (self.machine.sp, self.machine.cs) = (sp, record.add(1));
                self.set_pulled(false);
                if self.is_time_to_try() {
                    self.look(Active::Value(&mut acc));
                } else {
                    self.look_after_run();
                }
            }
        }
        acc
    }

    /// The rest of the macro `safe_point`.
    #[cold]
    #[inline(never)]
    pub fn safe_point_now<const N: usize>(
        &mut self,
        caller: Caller,
        mut words: [Word; N],
        held: &mut [&mut dyn Held],
    ) -> [Word; N] {
        if self.collector.is_off {
            self.look_at_memory();
            return words;
        }
        if !self.is_time_to_try() {
            return words;
        }
        let (args, caller) = match caller {
            Caller::Any => {
                self.look_at_memory_inside();
                return words;
            }
            Caller::Program => (self.machine.sp, None),
            Caller::Builtin(_) => {
                let is_builtin = self.native_place() == Code::RETURN || self.native_place() & IN_BUILTIN != 0;
                debug_assert!(is_builtin, "a safe point of an operation");
                if !is_builtin {
                    return words;
                }
                // The run loop has written this. See `IN_BUILTIN`.
                (caller.operands().expect("a builtin"), Some(self.machine.cs))
            }
            Caller::Operation(_) => (caller.operands().expect("an operation"), Some(self.machine.cs)),
        };
        debug_assert!(caller.is_some() || self.records().is_empty(), "the program itself is no builtin");
        unsafe { self.look(Active::Native { args, words: &mut words, held, caller }) };
        words
    }

    /// A collection of the whole heap, at once. Only the program itself can call it.
    pub(crate) fn collect_all(&mut self) {
        self.collector.wants_all = true;
        self.collector.tried = (usize::MAX, 0);
        self.safe_point_now(Caller::Program, [], &mut []);
        self.collector.wants_all = false;
    }

    /// Whether the heap is a quarter larger than after the last collection.
    pub(crate) fn has_grown(&self) -> bool {
        self.heap.bytes() / 5 * 4 > bytes_before(self.collector.settled)
    }

    /// The main thread is between two results: see `par/results.rs`. If no helper has one, this is the time for a collection.
    /// `is_full`: the next one has to wait for it.
    pub(crate) fn look_between_results(&mut self, is_full: bool) {
        if self.collector.is_off || !self.is_due(0) {
            return;
        }
        if is_full && self.par.team.has_results() {
            let area = self.take_area();
            let area = self.par.team.wait_for_results(area);
            self.set_area(area);
        }
        if !self.par.team.has_results() {
            self.heap.look_after(0, true);
        }
    }

    /// Keeps a word for the program. See `Caller::Program`.
    pub fn hold(&mut self, word: Word) -> Handle {
        self.collector.handles.hold(word)
    }

    pub fn held(&self, handle: Handle) -> Word {
        self.collector.handles.word(handle)
    }

    /// Nobody uses the handle again.
    pub fn drop_handle(&mut self, handle: Handle) {
        self.collector.handles.release(handle);
    }

    /// This thread has made all that exists, and goes on in its part.
    pub(crate) fn note_first_helper(&mut self) {
        if self.collector.is_off {
            return;
        }
        self.heap.has_had_helper = true;
        let (own, end) = (self.heap.own_ends(), self.heap.new_border());
        self.collector.borders.push(end);
        self.collector.crossings.note(end, vec![own.objects..end.objects, own.thunks..end.thunks]);
        self.collector.single_until = self.collector.single_until.least(own);
        if self.collector.count == 0 {
            self.set_goal(0, 0);
        }
    }

    unsafe fn look(&mut self, active: Active) {
        let all = bytes_before(self.heap.end_words());
        let border = self.heap.new_border();
        self.collector.borders.push(border);
        let (first, fence, births) = self.fence();
        let closed = fence;
        self.collector.goal.bytes = self.collector.goal.at(first);
        let needs_all = self.sweeps_logs(true);
        let wants_all = self.collector.wants_all;
        let is_program = matches!(active, Active::Native { caller: None, .. });
        let is_full = self.is_memory_full(bytes_before(fence));
        let fence =
            if wants_all || needs_all || is_full { fence } else { self.fence_after_survivors(fence, all, is_program) };
        let old = bytes_before(fence);
        let is_due = is_full || wants_all || self.is_due(first);
        let (is_test, is_test_due) = self.look_in_test(all, old);
        if is_test && !is_due && !is_test_due {
            return self.look_later();
        }
        let settled = bytes_before(self.collector.settled);
        // The tables grow with the heap. If most of what is new lies before the fence, most of the new shapes and errors belong to it.
        // The room that this thread has not filled yet is not new.
        let used = self.heap.bytes().max(old);
        let tables = if used - old >= used.saturating_sub(settled) / 2 { self.new_tables() } else { 0 };
        // A collection reads the old part, too. A helper can take a new part before the fence is there.
        let is_good = is_full || wants_all || is_due && used + tables >= Goal::least_after(old);
        let is_between = is_program && !self.par.team.has_results();
        if is_good && par::is_on() && !is_test && !is_between && self.par.team.waits_for_result() {
            self.heap.look_at_huge_pages();
            return self.heap.look_after(MIB, false);
        }
        if is_good || is_test_due {
            let Some(seen) = self.alone(|vm| unsafe { vm.collect(first, fence, births, active) }) else { return };
            self.collector.goal.rest_helpers(
                crate::ahead::all_bytes(),
                all - settled,
                crate::ahead::take_lost(),
                is_full,
            );
            if is_good {
                let is_inside = !is_program && self.par.team.are_results_large();
                if !is_full {
                    self.collector.goal.note_size(all);
                }
                self.set_goal_after(seen, first, old, settled, fence == closed, is_inside);
            }
            if is_full || sys::has_to_end(0) {
                self.leave_room();
            }
            if native::host::is_there() {
                self.note_left();
            }
        }
        if is_good || is_test && !is_due {
            return self.look_later();
        }
        if sys::has_to_end(0) {
            self.leave_room();
        }
        if is_due {
            // The main thread goes on, and it can be a long time until a collection is possible. So the helpers get more than the goal:
            // `ahead::has_share` is the limit then.
            const LEAD: usize = 128 * MIB;
            self.let_helpers_use((all + LEAD).max(self.par.team.room_for_results()));
        }
        if self.collector.is_resting && !self.collector.goal.is_resting(crate::ahead::all_bytes()) {
            self.let_helpers_use(self.collector.goal.bytes);
        }
        let step = self.next_step(old);
        let is_due_outside = self.is_due(0);
        self.heap.look_after(step, is_due_outside);
        self.collector.tried = (first, all);
        if is_due_outside {
            self.look_after_run();
        }
    }

    /// Whether this evaluation is a test (`Options::collect_stress`), and whether it wants a collection now. They come more rarely
    /// for a large heap. Most looks are in short calls of native code, where nothing is new. So the next look that has something new
    /// also wants one then.
    fn look_in_test(&mut self, all: usize, old: usize) -> (bool, bool) {
        let stress = self.options.collect_stress as usize;
        if stress == 0 {
            return (false, false);
        }
        let collector = &mut self.collector;
        (collector.points, collector.all_points) = (collector.points + 1, collector.all_points + 1);
        let (is_turn, new) = (collector.points >= stress * (1 + all / MIB), all.saturating_sub(old));
        if is_turn {
            collector.points = 0;
            collector.waits_for_new = new == 0;
        } else if !collector.waits_for_new || new == 0 {
            return (true, false);
        } else {
            collector.waits_for_new = false;
        }
        collector.tested += new;
        (true, true)
    }

    /// The first record above the upper native code that has not said what it has. `top` is the first one of the active `run`.
    fn first_closed(&mut self, top: usize) -> usize {
        let first = self.find_first_closed(top);
        #[cfg(test)]
        {
            self.collector.most_closed = self.collector.most_closed.max(first);
        }
        first
    }

    fn find_first_closed(&mut self, top: usize) -> usize {
        // SAFETY: native code that waits has its entry on its stack.
        let mut opened = unsafe { self.collector.opened.iter() }.map(|opened| opened.record).peekable();
        for place in (0..top).rev() {
            if !record::is_native(unsafe { *self.place_of_kind(place) }) {
                continue;
            }
            let record = self.machine.first_record.wrapping_add(place);
            while opened.next_if(|&upper| upper > record).is_some() {}
            if opened.peek() != Some(&record) {
                return place + 1;
            }
        }
        0
    }

    /// The first record after the native code that can have unknown words, the fence, and what else is older than this.
    fn fence(&mut self) -> (usize, EndWords, Births) {
        // The `NATIVE` records from the top down to one with a look. All lower ones have one, too.
        let (mut first, mut known, mut new) = (0, None, Vec::new());
        for place in (0..self.records().len()).rev() {
            let kind = self.place_of_kind(place);
            let number = unsafe { *kind };
            if !record::is_native(number) {
                continue;
            }
            first = first.max(place + 1);
            if number & record::HAS_LOOK != 0 {
                known = Some(place);
                break;
            }
            new.push(kind);
        }
        if first == 0 {
            return (0, self.collector.floor, self.collector.floor_births);
        }
        self.collector.keep_looks(known);
        if !new.is_empty() {
            self.collector.looks.push(Look { last: first - 1, births: self.births() });
            new.into_iter().for_each(|kind| unsafe { *kind |= record::HAS_LOOK });
        }
        let first = self.first_closed(first);
        if first == 0 {
            return (0, self.collector.floor, self.collector.floor_births);
        }
        let depth = record::native_depth(unsafe { *self.place_of_kind(first - 1) });
        assert!((depth as usize) < self.machine.starts.capacity());
        // SAFETY: each active `run` has written its own.
        let fence = unsafe { self.machine.starts.as_ptr().add(depth as usize).read() }.words();
        let births = self.collector.looks.iter().find(|look| look.last >= first - 1).expect("a look").births;
        let (floor, floor_births) = (self.collector.floor, self.collector.floor_births);
        let shapes = births.shapes.max(floor_births.shapes);
        let births = Births { shapes, origins: births.origins.max(floor_births.origins) };
        let fence = EndWords { objects: fence.objects.max(floor.objects), thunks: fence.thunks.max(floor.thunks) };
        (first, fence, births)
    }

    /// Returns what is live after the fence.
    unsafe fn collect(&mut self, first: usize, fence: EndWords, births: Births, active: Active) -> Weight {
        assert!(!self.collector.is_off, "a collection, but another one has words");
        self.collector.count += 1;
        self.drop_copy_after(fence);
        let crew = self.crew(bytes_before(self.heap.end_words()) - bytes_before(fence));
        let seen = unsafe {
            if crew.count > 1 {
                self.collect_with::<true>(first, fence, births, active, crew)
            } else {
                self.collect_with::<false>(first, fence, births, active, crew)
            }
        };
        if native::host::is_there() {
            self.release_lost();
        }
        self.collector.goal.tables = self.bytes_of_tables();
        seen
    }

    /// Whether a collection frees shapes and pairs of origins, too. It has to look at each set of the old part and of the code then.
    fn frees_shapes(&self) -> bool {
        const LEAST: usize = 8 * MIB;
        match self.options.collect_stress {
            0 => self.shapes.bytes_made().1 + self.origins.bytes_made().1 + self.slow.bytes_made() >= LEAST,
            _ => !self.collector.count.is_multiple_of(4),
        }
    }

    /// Frees all dead objects and thunks after the fence. The records before `first` belong to closed native code.
    #[inline(never)]
    unsafe fn collect_with<const MANY: bool>(
        &mut self,
        first: usize,
        fence: EndWords,
        births: Births,
        mut active: Active,
        crew: Crew,
    ) -> Weight {
        let readers = [internal_builtin("__lineOfPosition"), internal_builtin("__columnOfPosition")];
        let kinds: Vec<*mut u32> = (first..self.records().len()).map(|place| self.place_of_kind(place)).collect();
        let segment = match first.checked_sub(1) {
            Some(native) => self.records()[native].stack(),
            None => self.machine.sp,
        };
        let end = self.heap.end_words();
        // A host has the texts.
        let are_needed = !self.options.read_only && !native::host::is_there();
        let frees_shapes = self.frees_shapes();
        let mut fp = 0;
        let (seen, used, spans);
        self.swap_failed();
        self.host.shorten_cells(&self.heap);
        let sweeps = self.sweeps_logs(false);
        let Vm {
            shapes,
            code,
            origins,
            heap,
            machine,
            files,
            drvs,
            error,
            aliases,
            collector,
            par,
            host,
            ops,
            early,
            ..
        } = self;
        let uses = collector.uses.get_or_insert_with(|| Uses::new(code));
        let areas = (Area::new(fence.objects, end.objects), Area::new(fence.thunks, end.thunks));
        let logs = sweeps.then(|| early.table());
        let mut ground =
            Ground::new((shapes, code, origins), uses, areas, readers, error.numbers(), frees_shapes, logs);
        let slide = unsafe {
            let mut marker = Marker::<MANY>::new(&ground);
            match &mut active {
                Active::Value(value) => marker.root(*value),
                Active::Function(regs) => {
                    fp = word_of(regs.fp);
                    marker.code_at(regs.pc.addr() as u32, &raw mut fp, regs.sp);
                }
                Active::Native { args, words, held, caller } => {
                    if let Some(caller) = *caller {
                        code_roots(&mut marker, &mut *caller, *args);
                    }
                    let count = machine.sp.offset_from_unsigned(*args);
                    (0..count).for_each(|i| marker.root(args.add(i)));
                    words.iter_mut().for_each(|word| marker.root(word));
                    held.iter_mut().for_each(|held| held.places(&mut |place| marker.root(place)));
                }
            }
            for (i, &kind) in kinds.iter().enumerate() {
                if !record::is_native(*kind) {
                    record_roots(&mut marker, &mut *machine.first_record.add(first + i), kind);
                }
            }
            let lowest = machine.first_record.add(first);
            for opened in collector.opened.iter().take_while(|opened| opened.record >= lowest) {
                if let Some(args) = opened.args() {
                    let record = &mut *opened.record;
                    let count = record.stack().offset_from_unsigned(args);
                    code_roots(&mut marker, record, args);
                    (0..count).for_each(|i| marker.root(args.add(i)));
                }
                if !opened.cell.is_null() {
                    marker.root(opened.cell);
                }
                opened.held().iter_mut().for_each(|held| held.places(&mut |place| marker.root(place)));
            }
            let words = drvs.words(are_needed);
            let kept =
                collector.handles.words().chain(&mut collector.kept).chain(host.words()).chain(par.team.kept_words());
            for word in files.cells().chain(words).chain(kept) {
                marker.root(word);
            }
            ops.running.places(&mut |place| marker.root(place));
            for place in error.places().chain(collector.places.iter().copied()) {
                if let Place::Attribute(origin, _) | Place::Set(origin, _) = place {
                    marker.origin(origin);
                }
                if let Place::Set(_, shape) = place {
                    ground.note_shape(shape);
                }
            }
            if frees_shapes {
                let literals = code.lits.part(0, code.all_ends()[table::LITS]);
                literals.iter().map(|literal| literal.shape).for_each(|shape| ground.note_shape(shape));
            }
            let is_single = !collector.is_mixed
                || fence.objects <= collector.single_until.objects && fence.thunks <= collector.single_until.thunks;
            let old = collector.crossings.pieces(&collector.borders, fence, !is_single);
            marker.finish(&old, crew);
            while marker.aliases(aliases) {
                marker.finish(&[], crew);
            }
            // The second pass can only come to those that something else has.
            let failed =
                par.failed.iter().filter(|failure| failure.state == state::FAILED && ground.is_live(failure.thunk));
            failed.for_each(|failure| ground.note_failure(failure.second));
            let caught = par.caught_before.iter().filter(|(thunk, _)| ground.is_live(*thunk));
            caught.for_each(|&(_, number)| ground.note_failure(number));
            host.raised().for_each(|number| ground.note_failure(number));
            let roots = marker.roots.sorted();
            seen = ground.seen();
            let failures = ground.failures();
            error.free_unused(|number| failures[number as usize]);
            used = ground.used_shapes().map(|shapes| (shapes, ground.used_origins()));
            spans = ground.spans();
            let (areas, moves) = ground.end();
            let (slide, ends) = Slide::new(areas, moves, heap.root_frame, crew);
            clean_stack(&slide, segment, machine.sp, &roots);
            roots.change(crew, |w| slide.word(w));
            drvs.move_attributes(are_needed, |w| slide.new_word(w));
            let starts = cfg!(debug_assertions).then(|| slide.starts(shapes));
            slide.move_all(shapes, crew);
            let poison = (self.options.collect_stress != 0).then_some(POISON);
            collector.borders.retain(|border| border.objects <= fence.objects);
            slide.borders().for_each(|objects| collector.borders.push(EndWords { objects, ..ends }));
            collector.settled = ends;
            collector.crossings.note_collection(old, fence, ends);
            if heap.has_had_helper {
                collector.single_until = collector.single_until.least(fence);
            }
            heap.shrink(ends, poison);
            if let Some(starts) = starts {
                heap.note_starts(fence, starts);
            }
            slide
        };
        if let Some(spans) = spans {
            self.sweep_logs(spans);
        }
        if let Some((of_shapes, of_origins)) = used {
            let is_used = |used: &[AtomicU8], number: u32| used[number as usize].load(Ordering::Relaxed) != 0;
            let is_test = cfg!(debug_assertions) || self.options.collect_stress != 0;
            self.shapes.free_unused(is_test, |shape| shape < births.shapes || is_used(&of_shapes, shape));
            self.origins.free_unused(births.origins, |origin| is_used(&of_origins, origin));
            self.slow.forget_plans();
        }
        self.move_tables(&|word| slide.new_word(word));
        let ends = self.collector.settled;
        crate::ahead::move_pieces(|word| slide.new_word(word), |word| slide.new_place(word, ends));
        self.swap_failed();
        match active {
            Active::Value(_) => {}
            Active::Function(regs) => regs.fp = at(fp),
            Active::Native { held, .. } => held.iter_mut().for_each(|held| held.renewed()),
        }
        let lowest = self.machine.first_record.wrapping_add(first);
        // SAFETY: as in `first_closed`.
        unsafe {
            let opened = self.collector.opened.iter().take_while(|opened| opened.record >= lowest);
            opened.for_each(|opened| opened.held().iter_mut().for_each(|held| held.renewed()));
        }
        #[cfg(debug_assertions)]
        check::check_words(self);
        seen
    }
}

fn bytes_before(ends: EndWords) -> usize {
    (ends.objects - FIRST_OBJECT + (ends.thunks - FIRST_THUNK)) as usize * 8
}

/// Marks what a record needs when the value for it is there. `kind` is where its kind is.
unsafe fn record_roots<const MANY: bool>(marker: &mut Marker<MANY>, record: &mut Record, kind: *mut u32) {
    let sp = record.stack();
    let mut args = |count: usize| (0..count).for_each(|i| unsafe { marker.root(sp.add(i)) });
    unsafe {
        let has_code = if is_thunk(*kind) {
            marker.root_word(kind);
            true
        } else {
            let number = (*kind >> 8) as usize;
            match *kind & 0xFF {
                record::RETURN => true,
                record::BUILTIN => {
                    args(BUILTINS[number].arity as usize - 1);
                    true
                }
                record::MORE => {
                    args(number);
                    false
                }
                record::PATTERN => {
                    marker.root_word(&raw mut record.pc);
                    marker.root(&raw mut record.fp);
                    false
                }
                record::TRY | record::CONTEXT | record::FUNCTOR => {
                    marker.root(&raw mut record.pc);
                    false
                }
                kind => unreachable!("a record with the kind {kind}"),
            }
        };
        if has_code {
            code_roots(marker, record, sp);
        }
    }
}

/// Marks what the code needs that goes on at the `pc` of a record.
unsafe fn code_roots<const MANY: bool>(marker: &mut Marker<MANY>, record: &mut Record, sp: *mut u32) {
    let pc = record.pc & !IN_BUILTIN;
    if pc != Code::RETURN {
        unsafe { marker.code_at(pc, &raw mut record.fp, sp) };
    }
}

/// Removes the old words of the new part from the operand stack, because a frame there can have slots that nothing has filled.
unsafe fn clean_stack(slide: &Slide, from: *mut u32, to: *mut u32, roots: &SortedRoots) {
    let mut roots = roots.after(from).peekable();
    unsafe {
        for i in 0..to.offset_from_unsigned(from) {
            let place = from.add(i);
            if roots.next_if(|&root| root == place).is_none() && slide.is_new(*place) {
                *place = DEAD;
            }
        }
        crate::sys::clean(to.addr(), OPERANDS_END);
    }
}
