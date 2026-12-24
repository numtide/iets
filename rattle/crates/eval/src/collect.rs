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
//! 4. The program has only handles while it calls something that takes `Caller::Program`.
//! 5. An `OriginId` stays the same for ever, but a safe point can free its list if nothing live has this origin. Code that reads
//!    an origin after a call with a safe point of its own makes this call inside of `Vm::keeping`.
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
//! It does not. Each `run` pushes a `NATIVE` record, which stands for the native code below it. The first look at the heap after
//! that gives the record a *look*: where the heap ended. All that this native code can have lies before this place, the
//! *fence*. A collection reads the whole part before the fence as roots, and frees and moves only the part after it. The records
//! and the operand stack from there on belong to `run`, which has nothing else when a function starts.
//!
//! So a loop in Nix code can free all that it made. A builtin that calls functions, such as `sort`, can free what these calls
//! make, but its own part only with a `safe_point`. A look comes at least after each 32 MiB, so that a fence is not much too high.
//!
//! With several threads, only the main thread has safe points, and no helper works during a collection: see `pause.rs`.

mod area;
#[cfg(debug_assertions)]
mod check;
mod held;
mod mark;
mod old;
mod pause;
mod results;
mod slide;
mod tables;
#[cfg(test)]
mod tests;
mod uses;

use crate::builtins::{BUILTINS, internal_builtin};
use crate::code::Code;
use crate::error::Place;
use crate::heap::{EndWords, FIRST_OBJECT, at, word_of};
use crate::par;
use crate::run::{IN_BUILTIN, Next, Record, Regs, record};
use crate::sys::OPERANDS_END;
use crate::vm::Vm;
use crate::word::*;

pub use held::{Caller, Handle, Held, Seen};
pub use results::Results;

use area::Area;
use held::Handles;
use mark::Marker;
use results::Copy;
use slide::{DEAD, Slide};
use uses::Uses;

const MIB: usize = 1 << 20;
/// Nothing is freed before the heap has so many bytes. An ordinary system needs less.
pub(crate) const FIRST_GOAL: usize = 512 * MIB;
/// If more than this part of what a collection could free is live, the heap grows because the program needs it, and the next one
/// would free little, too. Then each thread can first make `GROWTH` times the live bytes, because all of them wait for a collection.
const MUCH: usize = 4;
const GROWTH: usize = 2;
/// How many bytes of objects are made between two looks at the heap.
const STEP: usize = 32 * MIB;
/// After a look that was too far inside to free enough, a place that is not further outside waits for this part of the heap.
const NEXT_TRY: usize = 256;
/// No value has this word in it. As a header, it has no kind.
const POISON: u32 = 0xC0C0_C0C0;

/// A safe point of native code between two steps of a loop: `safe_point!(vm, caller, [WORD..], [HELD..])`. The variables get the
/// new words. See the rule above.
#[macro_export]
macro_rules! safe_point {
    ($vm:expr, $caller:expr, [$($word:ident),*], [$($held:expr),*]) => {
        if $vm.heap.is_past_outer_limit() {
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
    /// The next collection is for a heap with so many bytes,
    goal: usize,
    /// or for one that comes to one of these words, because the room for objects or that for thunks is nearly full.
    full: EndWords,
    /// This is a helper, or a helper has left with its part of the heap, or a host has words.
    pub is_off: bool,
    /// See `old.rs`.
    is_mixed: bool,
    /// For a helper: see `Team::is_other_pause`.
    last_pause: u32,
    /// The last look that was too far inside: the first record of its `run`, and the bytes in the heap.
    tried: (usize, usize),
    /// How often the heap was collected, and how often a copy of it went back.
    count: u64,
    returns: u64,
    /// See `results.rs`. Nothing before its ends has moved since.
    copy: Option<Copy>,
    /// How many copies there were.
    copies: u64,
    /// The origins that native code reads after a call with a safe point of its own. See `Vm::keeping`.
    origins: Vec<OriginId>,
    /// The safe points after the last collection, and all of them, for `Options::collect_stress`.
    points: usize,
    all_points: usize,
    handles: Handles,
    uses: Uses,
}

/// The first look at the heap since the start of some `run`s, whose `NATIVE` records follow each other.
struct Look {
    /// The last one of these records.
    last: usize,
    /// Where the heap ended.
    ends: EndWords,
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
            goal: FIRST_GOAL,
            full: floor,
            is_off,
            is_mixed: par::is_on(),
            last_pause: 0,
            tried: (usize::MAX, 0),
            count: 0,
            returns: 0,
            copy: None,
            copies: 0,
            origins: Vec::new(),
            points: 0,
            all_points: 0,
            handles: Handles::default(),
            uses: Uses::default(),
        }
    }

    /// Whether no native code has given something to keep.
    pub(super) fn is_empty(&mut self) -> bool {
        self.origins.is_empty() && self.handles.words().next().is_none()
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
        if !self.collector.is_off {
            self.set_pulled(true);
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn pull_with(&mut self, frame: *mut u32) -> *mut u32 {
        self.pull();
        frame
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

    /// At the start of the evaluation.
    pub(crate) fn start_looking(&mut self) {
        if self.collector.is_off {
            self.heap.stop_looking();
            return self.par.team.set_room(usize::MAX);
        }
        self.set_goal(0);
        self.look_later();
    }

    pub(crate) fn look_later(&mut self) {
        if self.collector.is_off {
            return;
        }
        self.collector.tried = (usize::MAX, 0);
        if self.options.collect_stress == 0 {
            self.heap.look_after(STEP, false);
        } else if self.has_many_tests() {
            self.heap.look_after(MIB, false);
        } else {
            self.heap.look_after(0, true);
            self.pull();
        }
    }

    /// A test with very many safe points would take hours if it looked at each of them.
    fn has_many_tests(&self) -> bool {
        self.collector.all_points >= 200_000 || self.collector.count >= 10_000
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
        self.collector.floor = self.heap.new_border();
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
        if self.collector.is_off || !self.is_time_to_try() {
            return words;
        }
        let (args, caller) = match caller {
            Caller::Any => return words,
            Caller::Program => (self.machine.sp, None),
            Caller::Builtin(args) => {
                let is_builtin = self.native_place() == Code::RETURN || self.native_place() & IN_BUILTIN != 0;
                debug_assert!(is_builtin, "a safe point of an operation");
                if !is_builtin {
                    return words;
                }
                // The run loop has written this. See `IN_BUILTIN`.
                (at(0).wrapping_add(args.0 as usize), Some(self.machine.cs))
            }
        };
        debug_assert!(caller.is_some() || self.records().is_empty(), "the program itself is no builtin");
        unsafe { self.look(Active::Native { args, words: &mut words, held, caller }) };
        words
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

    unsafe fn look(&mut self, active: Active) {
        let all = bytes_before(self.heap.end_words());
        let is_due = self.is_due();
        let (is_test, is_test_due) = self.look_in_test(all);
        if is_test && !is_due && !is_test_due {
            return self.look_later();
        }
        let (first, fence) = self.fence();
        let old = bytes_before(fence);
        // A collection reads the old part, too. A helper can take a new part before the fence is there.
        let is_good = is_due && all.saturating_sub(old) * 2 >= old;
        if (is_good || is_test_due) && self.alone(|vm| unsafe { vm.collect(first, fence, active) }).is_none() {
            return;
        }
        if is_good {
            self.set_goal_after(all, old);
        }
        if is_good || is_test && !is_due {
            return self.look_later();
        }
        self.heap.look_after(STEP, is_due);
        self.collector.tried = (first, all);
        if is_due {
            if all >= 2 * self.collector.goal {
                // No collection is possible for a long time.
                self.let_helpers_use(all);
            }
            self.look_after_run();
        }
    }

    /// After a collection. `all` bytes were there before it, and it could not free the `old` ones.
    fn set_goal_after(&mut self, all: usize, old: usize) {
        let live = bytes_before(self.heap.end_words());
        let is_much = live.saturating_sub(old) > (all - old) / MUCH;
        let threads = if self.heap.is_shared() { self.par.team.width() as usize } else { 1 };
        let more = if is_much { (live * (1 + GROWTH * threads)).saturating_sub(FIRST_GOAL) } else { 0 };
        self.set_goal(more.max(2 * live));
    }

    /// Whether the heap is large enough for a collection.
    fn is_due(&self) -> bool {
        let (ends, full) = (self.heap.end_words(), self.collector.full);
        bytes_before(ends) >= self.collector.goal || ends.objects >= full.objects || ends.thunks >= full.thunks
    }

    /// The next collection is for a heap with so many bytes.
    fn set_goal(&mut self, bytes: usize) {
        let unused = self.unused_room();
        self.collector.goal = bytes.max(FIRST_GOAL) + unused;
        // Each collection that frees nothing leaves half of the room for the next one, so there are only few of them.
        let (ends, rooms) = (self.heap.end_words(), self.heap.rooms());
        let half = |first: Word, end: Word, room: usize| end + ((room / 8) as u32).saturating_sub(end - first) / 2;
        self.collector.full = EndWords {
            objects: half(FIRST_OBJECT, ends.objects, rooms.0),
            thunks: half(FIRST_THUNK, ends.thunks, rooms.1),
        };
        self.let_helpers_use(self.collector.goal);
    }

    /// Whether this evaluation is a test (`Options::collect_stress`), and whether it wants a collection now. They come more rarely
    /// for a large heap.
    fn look_in_test(&mut self, all: usize) -> (bool, bool) {
        let stress = self.options.collect_stress as usize;
        if stress == 0 {
            return (false, false);
        }
        self.fence();
        (self.collector.points, self.collector.all_points) = (self.collector.points + 1, self.collector.all_points + 1);
        let is_due = self.collector.points >= stress * (1 + all / MIB);
        if is_due {
            self.collector.points = 0;
        }
        (true, is_due)
    }

    /// The first record that belongs to the active `run`, and the fence.
    fn fence(&mut self) -> (usize, EndWords) {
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
            return (0, self.collector.floor);
        }
        self.collector.keep_looks(known);
        if !new.is_empty() {
            self.collector.looks.push(Look { last: first - 1, ends: self.heap.new_border() });
            new.into_iter().for_each(|kind| unsafe { *kind |= record::HAS_LOOK });
        }
        let (fence, floor) = (self.collector.looks.last().expect("a look").ends, self.collector.floor);
        let fence = EndWords { objects: fence.objects.max(floor.objects), thunks: fence.thunks.max(floor.thunks) };
        (first, fence)
    }

    /// Frees all dead objects and thunks after the fence. The records before `first` belong to native code.
    #[inline(never)]
    unsafe fn collect(&mut self, first: usize, fence: EndWords, mut active: Active) {
        assert!(!self.collector.is_off, "a collection, but another one has words");
        self.collector.count += 1;
        self.drop_copy_after(fence);
        let readers = [internal_builtin("__lineOfPosition"), internal_builtin("__columnOfPosition")];
        let kinds: Vec<*mut u32> = (first..self.records().len()).map(|place| self.place_of_kind(place)).collect();
        let segment = match first.checked_sub(1) {
            Some(native) => self.records()[native].stack(),
            None => self.machine.sp,
        };
        let end = self.heap.end_words();
        let mut fp = 0;
        self.swap_failed();
        let Vm { shapes, code, origins, heap, machine, files, drvs, error, aliases, collector, par, .. } = self;
        let areas = (Area::new(fence.objects, end.objects), Area::new(fence.thunks, end.thunks));
        let slide = unsafe {
            let mut marker = Marker::new((shapes, code, origins), &mut collector.uses, areas, readers);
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
                record_roots(&mut marker, &mut *machine.first_record.add(first + i), kind);
            }
            for word in files.cells().chain(drvs.words()).chain(collector.handles.words()) {
                marker.root(word);
            }
            par.failed.iter().for_each(|failure| marker.word(failure.thunk));
            for place in error.places() {
                if let Place::Attribute(origin, _) | Place::Set(origin, _) = place {
                    marker.origin(origin);
                }
            }
            collector.origins.iter().for_each(|&origin| marker.origin(origin));
            marker.old_objects(FIRST_OBJECT, collector.is_mixed);
            marker.old_thunks(FIRST_THUNK, collector.is_mixed);
            marker.finish();
            while marker.aliases(aliases) {
                marker.finish();
            }

            let Marker { mut roots, objects, thunks, .. } = marker;
            // A place that is there twice would get a wrong word.
            roots.sort_unstable();
            roots.dedup();
            let (slide, ends) = Slide::new(objects, thunks, heap.root_frame);
            clean_stack(&slide, segment, machine.sp, &roots);
            for &root in &roots {
                *root = slide.word(*root);
            }
            slide.move_all(shapes);
            let poison = (self.options.collect_stress != 0).then_some(POISON);
            heap.shrink(ends, poison);
            if cfg!(debug_assertions) {
                heap.note_starts(fence, slide.starts());
            }
            slide
        };
        self.move_tables(&|word| slide.new_word(word));
        self.swap_failed();
        match active {
            Active::Value(_) => {}
            Active::Function(regs) => regs.fp = at(fp),
            Active::Native { held, .. } => held.iter_mut().for_each(|held| held.renewed()),
        }
        #[cfg(debug_assertions)]
        check::check_words(self);
    }
}

fn bytes_before(ends: EndWords) -> usize {
    (ends.objects - FIRST_OBJECT + (ends.thunks - FIRST_THUNK)) as usize * 8
}

/// Marks what a record needs when the value for it is there. `kind` is where its kind is.
unsafe fn record_roots(marker: &mut Marker, record: &mut Record, kind: *mut u32) {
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
unsafe fn code_roots(marker: &mut Marker, record: &mut Record, sp: *mut u32) {
    let pc = record.pc & !IN_BUILTIN;
    if pc != Code::RETURN {
        unsafe { marker.code_at(pc, &raw mut record.fp, sp) };
    }
}

/// Removes the old words of the new part from the operand stack, because a frame there can have slots that nothing has filled.
unsafe fn clean_stack(slide: &Slide, from: *mut u32, to: *mut u32, roots: &[*mut Word]) {
    let mut roots = roots[roots.partition_point(|&root| root < from)..].iter().peekable();
    unsafe {
        for i in 0..to.offset_from_unsigned(from) {
            let place = from.add(i);
            if roots.next_if(|&&root| root == place).is_none() && slide.is_new(*place) {
                *place = DEAD;
            }
        }
        crate::sys::clean(to.addr(), OPERANDS_END);
    }
}
