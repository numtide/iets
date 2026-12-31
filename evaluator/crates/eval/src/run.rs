//! The loop that runs code.
//!
//! The registers are locals of one function, and all calls, returns and forces of code stay in it. What is rare goes to
//! `slow.rs`: `run` breaks out of the inner loop with a `Next`, and `Vm::transfer` gives the registers for the next
//! operation back.
//!
//! A frame starts on the operand stack. The first thunk or function that keeps it moves it to the heap and changes `fp`.
//! For a short time, two copies can exist: a strict last argument runs with the `fp` of its caller, and the control record
//! below it still has the old address. This is safe, because a slot is filled once, and the old copy stays below `sp`.

use std::hint::cold_path;
use std::sync::atomic::{AtomicPtr, Ordering};

use crate::builtins::{BUILTINS, Last};
use crate::code::{self, Body, Code, Together, desc, op, part};
use crate::collect::Caller;
use crate::depth::PULLED;
use crate::error::Step;
use crate::heap::{
    Ends, SLOTS, at, copy_arguments, copy_words, header, read_pair, read_shared, state, word_of, write_pair,
};
use crate::par;
use crate::sys::{CODE_START, Stacks, opaque, pointer};
use crate::team::Claim;
use crate::vm::Vm;
use crate::word::*;

/// What to do with the value in `acc`. `kind` is one of `record`, or the word of a thunk that gets the value.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct Record {
    pub kind: u32,
    pub pc: u32,
    pub fp: Word,
    /// The low half of the address.
    pub sp: u32,
}

impl Record {
    #[inline(always)]
    pub fn stack(self) -> *mut u32 {
        pointer(whole_address(self.sp)) as *mut u32
    }
}

pub(crate) mod record {
    /// Continue at `pc` with `fp`.
    pub const RETURN: u32 = 0;
    /// `NATIVE | next << 8 | HAS_LOOK | native_depth << 16`: leave `run`. `next` tells whether native code calls a function or
    /// forces a cell. `Machine::native_depth` is for `depth.rs`. See `IN_BUILTIN` for `pc` and `fp`.
    pub const NATIVE: u32 = 1;
    /// The record has a look, see `collect.rs`.
    pub const HAS_LOOK: u32 = 1 << 15;
    /// `BUILTIN | number << 8`: `acc` is its last argument. The other ones lie at `sp`.
    pub const BUILTIN: u32 = 2;
    /// `MORE | n << 8`: apply `acc` to the `n` words at `sp`. `pc` = the builtin that gives `acc`, or 0.
    pub const MORE: u32 = 3;
    /// `acc` is the argument of a set pattern. `pc` = the function word. `fp` = the cell of the argument, or `HOLE`.
    pub const PATTERN: u32 = 4;
    /// `tryEval`. `pc` = the cell of its argument. `fp` is no frame but `Team::given` at the start.
    pub const TRY: u32 = 5;
    /// `addErrorContext`. `pc` = the cell of the text.
    pub const CONTEXT: u32 = 6;
    /// A step of a call through `__functor`. `pc` = the set.
    pub const FUNCTOR: u32 = 7;
    /// Another record, whose kind is in the last mark of `depth.rs`.
    pub const MARK: u32 = 8;

    const DEPTH: u32 = 16;
    const _: () = assert!(super::MAX_NATIVE_DEPTH < 1 << (31 - DEPTH));

    #[inline(always)]
    pub fn native(next: super::Next, depth: u32) -> u32 {
        NATIVE | (next as u32) << 8 | depth << DEPTH
    }

    pub fn is_native(kind: u32) -> bool {
        !crate::word::is_thunk(kind) && kind & 0xFF == NATIVE
    }

    pub fn native_depth(kind: u32) -> u32 {
        kind >> DEPTH
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Regs {
    pub pc: *const u32,
    pub fp: *mut u32,
    pub sp: *mut u32,
    pub cs: *mut Record,
    pub acc: Word,
    /// For `Next::Apply`: how many arguments lie below `sp`.
    pub count: u32,
    pub next: Next,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Next {
    Run,
    /// Force the cell in `acc`, then continue at `pc` with `fp`.
    Force,
    /// Apply `acc`, then give the result to the record on top.
    Apply,
    /// Handle the error in `vm.error`.
    Fail,
    /// A function starts, and it is time to look at the heap. See `collect.rs`.
    Collect,
}

/// The `count` for `Next::Fail` if the free record has the frame, and not `fp`.
pub(crate) const IN_RECORD: u32 = u32::MAX;

/// The arguments of a builtin: an index into the operand stack.
#[derive(Clone, Copy)]
pub struct Args(pub(crate) u32);

/// The desk writes it from another thread at Ctrl-C: see `native/src/host/desk.rs`.
pub(crate) struct Limit(AtomicPtr<Record>);

impl Limit {
    #[inline(always)]
    pub fn get(&self) -> *mut Record {
        self.0.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub fn set(&self, limit: *mut Record) {
        self.0.store(limit, Ordering::Relaxed);
    }
}

/// The fields of `Vm` for this module.
pub(crate) struct Machine {
    /// The ends of both stacks while no `run` is active, or while one waits for a native function.
    pub sp: *mut u32,
    pub cs: *mut Record,
    pub first_record: *mut Record,
    /// `max-call-depth` of Nix.
    pub max_calls: usize,
    /// At this height of the control stack, the calls are counted. See `depth.rs`. Each level of `nested` makes it one lower.
    pub limit: Limit,
    /// How many `run` and other recursive native functions are active.
    pub native_depth: u32,
    pub most_native: u32,
    /// By `native_depth`: where the heap ended at the start of each active `run`. All that the native code below it can have is
    /// older. Not in a helper. It has no length, only room: `run` writes there without a test.
    pub starts: Vec<Ends>,
    /// A helper gives up at these addresses, because its stacks are smaller than those of the main thread.
    pub operand_limit: usize,
    pub control_limit: usize,
    /// Whether the next start of a function goes to `Next::Collect`. See `Vm::pull`.
    pub is_pulled: bool,
    /// `cs` of the loop that runs now, in a debug build.
    pub active: *mut Record,
}

/// A call has at most two native levels: one that compares or prints, and one that forces a part of it. Each one can use
/// 50 KB: see `NATIVE_STACK`.
pub(crate) const MAX_NATIVE_DEPTH: u32 = 2 * MAX_CALLS;

/// The native stack of each thread that evaluates. Only touched pages take memory. A helper with a smaller one would give up
/// where the main thread can go on, again and again for each level of a deep value.
pub const NATIVE_STACK: usize = 1 << 30;

/// The default of `max-call-depth`.
const MAX_CALLS: u32 = 10_000;

/// A bit in `Record::pc` of a builtin whose call has no other record. The first record after the top one has a `pc`, too: it
/// tells where native code runs, and `run` leaves it as it is. For a builtin, it also has the `fp` of the code that called it, and
/// this code goes on with the `fp` that is there after the call, because a safe point can move the frame.
pub(crate) const IN_BUILTIN: u32 = 1;

impl Machine {
    pub fn new(stacks: Stacks) -> Machine {
        let records = pointer(stacks.control) as *mut Record;
        assert!(cfg!(miri) || stacks.control > PULLED * size_of::<Record>(), "the place of the control stack");
        // `mmap` gives zeros, and the replacement for Miri does not.
        #[cfg(miri)]
        unsafe {
            records.write_bytes(0, 1 << 12)
        };
        Machine {
            sp: pointer(stacks.operands) as *mut u32,
            cs: records,
            first_record: records,
            max_calls: MAX_CALLS as usize,
            limit: Limit(AtomicPtr::new(records)),
            native_depth: 0,
            most_native: MAX_NATIVE_DEPTH,
            starts: Vec::new(),
            operand_limit: stacks.operands + stacks.operand_bytes / 4 * 3,
            control_limit: stacks.control + stacks.control_bytes / 4 * 3,
            is_pulled: false,
            active: records,
        }
    }
}

impl Vm {
    /// The value of a cell, or `ERR`.
    #[inline(always)]
    pub fn force(&mut self, cell: Word) -> Word {
        match self.heap.settled(cell) {
            Some(value) => value,
            None => self.force_open(cell),
        }
    }

    /// As `force`, for a cell that is not settled.
    #[inline(always)]
    pub(crate) fn force_open(&mut self, cell: Word) -> Word {
        if par::has_early() { self.force_early(cell) } else { self.force_alone(cell) }
    }

    /// `force_open` if no value can be `EARLY`.
    #[inline(always)]
    pub(crate) fn force_alone(&mut self, cell: Word) -> Word {
        unsafe { self.run::<false, false, false>(cell, 0, Next::Force) }
    }

    /// The value of a cell if using it now needs no evaluation and is no error.
    #[inline(always)]
    pub(crate) fn known_now(&mut self, cell: Word) -> Option<Word> {
        let cs = self.machine.cs;
        if self.is_helper() { self.known::<true>(cell, cs) } else { self.known::<false>(cell, cs) }
    }

    #[inline(never)]
    pub(crate) fn force_early(&mut self, cell: Word) -> Word {
        // SAFETY: the address of a thunk, because the value is not settled.
        let (state, value) = unsafe { read_shared::<true>(at(cell)) };
        if state & 3 != state::DONE {
            return unsafe { self.run_with_others(cell, 0, Next::Force) };
        }
        let cs = self.machine.cs;
        let may_use = if self.is_helper() {
            self.note_height(state, cs);
            true
        } else {
            state & state::EARLY == 0 || self.use_early(at(cell), state, cs)
        };
        if may_use { value } else { ERR }
    }

    unsafe fn run_with_others(&mut self, acc: Word, count: u32, next: Next) -> Word {
        unsafe {
            if self.is_helper() {
                self.run::<true, true, false>(acc, count, next)
            } else if par::is_on() {
                self.run::<true, false, false>(acc, count, next)
            } else {
                self.run::<false, false, true>(acc, count, next)
            }
        }
    }

    /// The value of `f` applied to `args`, or `ERR`. `f` can be a cell.
    pub fn call(&mut self, f: Word, args: &[Word]) -> Word {
        if self.machine.cs >= self.machine.limit.get() && !self.may_nest() {
            return self.fail_native_call();
        }
        unsafe {
            for (i, &arg) in args.iter().enumerate() {
                *self.machine.sp.add(i) = arg;
            }
        }
        let count = args.len() as u32;
        if par::has_early() {
            unsafe { self.run_with_others(f, count, Next::Apply) }
        } else {
            unsafe { self.run::<false, false, false>(f, count, Next::Apply) }
        }
    }

    /// Argument `i` of a builtin.
    #[inline(always)]
    pub fn arg(&self, a: Args, i: u32) -> Word {
        let place = at(0).wrapping_add(a.0.wrapping_add(i) as usize);
        debug_assert!(place < self.machine.sp);
        unsafe { *place }
    }

    pub fn set_arg(&mut self, a: Args, i: u32, w: Word) {
        let place = at(0).wrapping_add((a.0 + i) as usize);
        assert!(place < self.machine.sp);
        unsafe { *place = w }
    }

    /// Adds words to the operand stack. The place of the first one can have it already.
    pub(crate) fn push_operands<const N: usize>(&mut self, words: [Word; N]) -> Args {
        let sp = self.machine.sp;
        // SAFETY: the stack has room for the operands of any operation, and native code uses it only from here on.
        unsafe { (sp as *mut [Word; N]).write(words) };
        self.machine.sp = sp.wrapping_add(N);
        args_at(sp)
    }

    /// Removes these operands and all after them.
    pub(crate) fn drop_operands(&mut self, first: Args) {
        self.machine.sp = at(0).wrapping_add(first.0 as usize);
    }

    #[inline(always)]
    unsafe fn body_at(&self, b: BodyId) -> Body {
        unsafe { *self.code.bodies.entry_at(b as usize) }
    }

    /// The address of the code of a body. Another thread can compile a late one now.
    #[inline(always)]
    unsafe fn code_of<const MANY: bool>(&self, b: BodyId) -> *const u32 {
        let place = unsafe { &raw const (*self.code.bodies.entry_at(b as usize)).pc };
        code::at(if MANY { unsafe { par::read(place) } } else { unsafe { *place } })
    }

    #[inline(always)]
    unsafe fn cache_at<const MANY: bool>(&self, index: u32) -> u64 {
        unsafe {
            let place = self.code.caches.entry_at(index as usize);
            if MANY { par::read_both(place as *const u32) } else { *place }
        }
    }

    #[inline(always)]
    pub(crate) unsafe fn set_cache<const MANY: bool>(&self, index: u32, cache: u64) {
        unsafe {
            let place = self.code.caches.entry_at(index as usize);
            if MANY { par::publish_both(place as *mut u32, cache) } else { *place = cache }
        }
    }

    #[inline(always)]
    pub(crate) fn note_active(&mut self, cs: *mut Record) {
        if cfg!(debug_assertions) {
            self.machine.active = cs;
        }
    }

    #[inline(always)]
    fn leave(&mut self, result: Word, sp: *mut u32, cs: *mut Record) -> Word {
        self.machine.native_depth = self.machine.native_depth.wrapping_sub(1);
        self.machine.sp = sp;
        self.machine.cs = cs;
        self.note_active(cs);
        result
    }

    /// How many arguments a partial application holds.
    #[inline(always)]
    unsafe fn held_count(&self, w: Word) -> Option<u32> {
        if !is_obj(w) {
            return None;
        }
        let header = unsafe { *at(w) };
        if header as u8 == Kind::Pap as u8 { Some(header >> 8) } else { None }
    }

    /// The body and the frame of a function. For any other word, a body without a parameter.
    #[inline(always)]
    unsafe fn function(&self, w: Word) -> (Body, Word) {
        if !is_obj(w) {
            return (Body::THUNK, 0);
        }
        let (header, frame) = unsafe { read_pair(at(w)) };
        if header as u8 != Kind::Lambda as u8 {
            return (Body::THUNK, 0);
        }
        (unsafe { self.body_at(header >> 8) }, frame)
    }

    /// Room for the frame of a body, and the new `sp`.
    #[inline(always)]
    pub(crate) unsafe fn new_frame<const MANY: bool>(
        &mut self,
        header: u32,
        in_heap: bool,
        sp: *mut u32,
    ) -> (*mut u32, *mut u32) {
        crate::count!(self.heap.counts.frames);
        let words = SLOTS + (header >> 8) as usize;
        if in_heap {
            if self.heap.is_past_limit() {
                cold_path();
                self.pull();
            }
            return (self.heap.alloc_in::<MANY>(words), sp);
        }
        let frame = sp.map_addr(|address| address.wrapping_add(7) & !7);
        let end = unsafe { frame.add(words) };
        if MANY && end.addr() > self.machine.operand_limit {
            return (self.heap.alloc(words), sp);
        }
        (frame, end)
    }

    /// Moves a frame from the operand stack to the heap.
    #[inline(never)]
    pub(crate) unsafe fn promote<const MANY: bool>(&mut self, frame: *mut u32) -> *mut u32 {
        crate::count!(self.heap.counts.promoted);
        unsafe {
            let words = SLOTS + (*frame >> 8) as usize;
            let copy = self.heap.alloc_in::<MANY>(words);
            copy_words(frame, copy, words);
            // The last thing, so that a frame of this function costs nothing.
            if self.heap.is_past_limit() { self.pull_with(copy) } else { copy }
        }
    }

    /// What a descriptor makes, and the frame, which can move.
    #[inline(always)]
    pub(crate) unsafe fn build<const MANY: bool>(&mut self, descriptor: u32, frame: *mut u32) -> (Word, *mut u32) {
        unsafe {
            if desc::is_thunk(descriptor) {
                let frame = self.in_heap::<MANY>(frame);
                if MANY {
                    self.heap.thunk_room(2);
                }
                return (self.heap.new_thunk(descriptor, word_of(frame)), frame);
            }
            // Two branches are cheaper than the jump table that LLVM makes from four of them.
            let descriptor = opaque(descriptor);
            if descriptor & 3 == desc::LOCAL {
                let holder = outer_frame(frame, (descriptor & 0xFFFF) >> 2);
                return (*holder.add(SLOTS + (descriptor >> 16) as usize), frame);
            }
            if descriptor & 3 == desc::CONST {
                return (*self.code.consts.entry_at((descriptor >> 2) as usize), frame);
            }
            if descriptor as u8 == desc::FUNCTION as u8 {
                let frame = self.in_heap::<MANY>(frame);
                return (self.heap.new_lambda::<MANY>(descriptor, word_of(frame)), frame);
            }
            (self.wide_local(descriptor, frame), frame)
        }
    }

    #[inline(always)]
    pub(crate) unsafe fn in_heap<const MANY: bool>(&mut self, frame: *mut u32) -> *mut u32 {
        if frame.addr() < CODE_START { unsafe { self.promote::<MANY>(frame) } } else { frame }
    }

    /// Runs until the record that it pushes gets a value. `count` words lie above `machine.sp`. `MANY` is for one of
    /// several threads, `HELPER` for a helper, and `AFTER` for the only thread if there were helpers before.
    #[inline(never)]
    unsafe fn run<const MANY: bool, const HELPER: bool, const AFTER: bool>(
        &mut self,
        mut acc: Word,
        mut count: u32,
        mut next: Next,
    ) -> Word {
        if self.machine.native_depth >= self.machine.most_native {
            return self.fail_calls();
        }
        if MANY && !self.can_start::<HELPER>() {
            return self.stop();
        }
        self.machine.native_depth += 1;
        debug_assert!(self.machine.cs == self.machine.active, "the loop outside of this one has not saved its stacks");
        unsafe {
            let mut pc = code::at(Code::RETURN);
            let mut fp = at(self.heap.root_frame);
            let mut sp = self.machine.sp;
            let mut cs = self.machine.cs;

            macro_rules! save {
                () => {
                    self.machine.sp = sp;
                    self.machine.cs = cs;
                    (*cs).pc = pc.addr() as u32;
                };
            }
            macro_rules! push_record {
                ($kind:expr, $pc:expr, $fp:expr, $sp:expr) => {
                    (*cs).kind = $kind;
                    (*cs).pc = $pc;
                    (*cs).fp = $fp;
                    (*cs).sp = $sp.addr() as u32;
                    cs = cs.add(1);
                };
            }
            macro_rules! build {
                ($descriptor:expr) => {{
                    let (word, frame) = self.build::<MANY>($descriptor, fp);
                    fp = frame;
                    word
                }};
            }
            // The set in `acc`, and the slot of a name or `NONE`, if a cache has it.
            macro_rules! known_slot {
                ($name:expr, $cache:expr) => {{
                    if is_obj(acc) {
                        let object = at(acc);
                        let (header, shape) = read_shared::<MANY>(object);
                        let last = self.cache_at::<MANY>($cache);
                        if header as u8 != Kind::Set as u8 {
                            None
                        } else if shape == last as u32 {
                            Some((object, (last >> 32) as u32))
                        } else {
                            let slot = self.shapes.recent(shape, $name);
                            if let Some(slot) = slot {
                                self.set_cache::<MANY>($cache, code::cache(shape, slot));
                                Some((object, slot))
                            } else {
                                None
                            }
                        }
                    } else {
                        None
                    }
                }};
            }
            macro_rules! jump_if {
                ($condition:expr, $distance:expr, $length:expr) => {
                    pc = pc.add(if $condition { $distance as usize } else { $length });
                };
            }
            macro_rules! pop {
                () => {{
                    sp = sp.sub(1);
                    *sp
                }};
            }

            // What comes after the start of a function: its code, but a heap with much garbage comes first.
            macro_rules! started {
                () => {
                    if cs >= self.machine.limit.get() {
                        cold_path();
                        Next::Collect
                    } else {
                        Next::Run
                    }
                };
            }

            // Starts a function without a pattern that takes exactly `count` arguments. Else, the result is false.
            macro_rules! enter {
                ($function:expr, $arguments:expr, $copy:expr) => {{
                    let (body, frame) = self.function($function);
                    let fits = body.arity as u32 == count && body.form == NONE;
                    if fits {
                        let (new, new_sp) = self.new_frame::<MANY>(body.header, body.in_heap != 0, sp);
                        write_pair(new, body.header, frame);
                        $copy($arguments, new.add(SLOTS), count as usize);
                        sp = new_sp;
                        fp = new;
                        pc = code::at(body.pc);
                        next = started!();
                    }
                    fits
                }};
            }

            (*cs).kind = record::native(next, self.machine.native_depth);
            if !HELPER {
                let start = self.machine.starts.as_mut_ptr().add(self.machine.native_depth as usize);
                start.write(self.heap.ends_at_start::<MANY>());
            }
            (*cs).sp = sp.addr() as u32;
            cs = cs.add(1);
            sp = sp.add(count as usize);
            loop {
                if next == Next::Force {
                    next = Next::Run;
                    if is_thunk(acc) {
                        let thunk = at(acc);
                        let (state, second) = read_shared::<MANY>(thunk);
                        // Nix does not mark an application that runs, so one that needs itself starts again.
                        let runs_again = state & state::BUSY_APPLY != 0 && (!MANY || self.is_own(state));
                        if state & 3 == state::DONE {
                            acc = second;
                            if (MANY || AFTER) && !self.may_use::<HELPER>(thunk, state, cs) {
                                pc = code::at(Code::RETURN);
                                next = Next::Fail;
                            }
                        } else if state & 3 == state::BUSY && !runs_again {
                            if MANY {
                                save!();
                                if self.meet_busy(acc, state) {
                                    next = Next::Force;
                                    continue;
                                }
                            }
                            if !MANY || !self.par.stopped {
                                self.fail_forced(acc, (sp, cs), pc.addr() as u32, word_of(fp));
                            }
                            pc = code::at(Code::RETURN);
                            next = Next::Fail;
                        } else {
                            let busy = if state & 3 == state::CODE {
                                state ^ (state::CODE ^ state::BUSY)
                            } else {
                                state & !3 | state::BUSY | state::BUSY_APPLY
                            };
                            if !MANY {
                                *thunk = busy;
                            } else if !runs_again {
                                match self.claim::<HELPER>(thunk, state, second, busy, (sp, cs)) {
                                    Claim::Mine => {}
                                    Claim::Again => {
                                        next = Next::Force;
                                        continue;
                                    }
                                    Claim::Stop => {
                                        self.stop();
                                        pc = code::at(Code::RETURN);
                                        next = Next::Fail;
                                        continue;
                                    }
                                }
                            }
                            push_record!(acc, pc.addr() as u32, word_of(fp), sp);
                            if HELPER {
                                sp = self.open_height(cs.sub(1), sp);
                            }
                            if state & 3 == state::CODE {
                                fp = at(second);
                                pc = self.code_of::<MANY>(state >> 2);
                            } else {
                                acc = second;
                                count = par::argument_count(state);
                                let arguments = thunk.add(SLOTS);
                                if cs >= self.machine.limit.get() && !self.check_depth(cs) {
                                    pc = code::at(Code::RETURN);
                                    next = Next::Fail;
                                } else if !enter!(acc, arguments, copy_arguments::<MANY>) {
                                    pc = code::at(Code::RETURN);
                                    std::ptr::copy_nonoverlapping(arguments, sp, count as usize);
                                    sp = sp.add(count as usize);
                                    next = Next::Apply;
                                }
                            }
                        }
                    }
                }
                if next == Next::Apply
                    && !enter!(acc, sp.sub(count as usize), copy_words)
                    && let Some(mut function) = self.known::<HELPER>(acc, cs)
                {
                    if let Some(held) = self.held_count(function) {
                        function = self.insert_held(function, sp.sub(count as usize), count);
                        count += held;
                        sp = sp.add(held as usize);
                    }
                    acc = function;
                    if let Some((number, frame)) = self.heap.lambda(function) {
                        let body = self.body_at(number);
                        let arity = body.arity as u32;
                        let args = sp.sub(count as usize);
                        pc = code::at(Code::RETURN);
                        next = Next::Run;
                        if count < arity {
                            acc = self.heap.partial(function, std::slice::from_raw_parts(args, count as usize));
                        } else {
                            if count > arity {
                                push_record!(
                                    record::MORE | count.wrapping_sub(arity) << 8,
                                    0,
                                    0,
                                    args.add(arity as usize)
                                );
                            }
                            if body.form != NONE {
                                acc = *args;
                                push_record!(record::PATTERN, function, acc, sp);
                                next = Next::Force;
                                continue;
                            }
                            let (new, new_sp) = self.new_frame::<MANY>(body.header, body.in_heap != 0, sp);
                            write_pair(new, body.header, frame);
                            for i in 0..arity as usize {
                                *new.add(SLOTS + i) = *args.add(i);
                            }
                            sp = new_sp;
                            fp = new;
                            pc = code::at(body.pc);
                            next = started!();
                        }
                    }
                }
                if next != Next::Run {
                    self.note_active(cs);
                    let regs = self.transfer(Regs { pc, fp, sp, cs, acc, count, next });
                    if regs.pc.is_null() {
                        return self.leave(regs.acc, regs.sp, regs.cs);
                    }
                    Regs { pc, fp, sp, cs, acc, count, next } = regs;
                    if next != Next::Run {
                        continue;
                    }
                }
                // A label is visible only for the macros inside of its loop.
                'code: loop {
                    macro_rules! leave_to {
                        ($next:expr) => {
                            leave_to!($next, 0)
                        };
                        // `count` always gets a value here, so that the loop does not keep it.
                        ($next:expr, $count:expr) => {{
                            if matches!($next, Next::Fail | Next::Collect) {
                                cold_path();
                            }
                            next = $next;
                            count = $count;
                            break 'code;
                        }};
                    }
                    // Pushes the record of a call. `sp` is without its arguments.
                    macro_rules! push_return {
                        ($then:expr, $sp:expr) => {
                            push_record!(record::RETURN, ($then).addr() as u32, word_of(fp), $sp);
                            if cs >= self.machine.limit.get() && !self.check_depth(cs) {
                                leave_to!(Next::Fail);
                            }
                        };
                    }
                    // An operator that Nix counts as a call.
                    macro_rules! check_operator {
                        () => {
                            if cs >= self.machine.limit.get() && !self.check_operator(cs, pc.addr() as u32) {
                                leave_to!(Next::Fail);
                            }
                        };
                    }
                    // Continues with the code of a thunk whose state is `CODE`.
                    macro_rules! run_thunk {
                        ($thunk:expr, $state:expr, $frame:expr, $then:expr) => {{
                            let busy = $state ^ (state::CODE ^ state::BUSY);
                            if !MANY {
                                *$thunk = busy;
                            } else {
                                let Claim::Mine = self.claim::<HELPER>($thunk, $state, $frame, busy, (sp, cs)) else {
                                    pc = $then;
                                    leave_to!(Next::Force);
                                };
                            }
                            push_record!(acc, ($then).addr() as u32, word_of(fp), sp);
                            if HELPER {
                                sp = self.open_height(cs.sub(1), sp);
                            }
                            fp = at($frame);
                            pc = self.code_of::<MANY>($state >> 2);
                            continue 'code;
                        }};
                    }
                    // Before the use of the value of a thunk.
                    macro_rules! check_use {
                        ($thunk:expr, $state:expr) => {
                            if (MANY || AFTER) && !self.may_use::<HELPER>($thunk, $state, cs) {
                                pc = code::at(Code::RETURN);
                                leave_to!(Next::Fail);
                            }
                        };
                    }
                    // `acc = force(acc)`, then continues at `then`.
                    macro_rules! force {
                        ($then:expr) => {
                            if is_thunk(acc) {
                                let thunk = at(acc);
                                let (state, second) = read_shared::<MANY>(thunk);
                                if state & 3 == state::DONE {
                                    acc = second;
                                    check_use!(thunk, state);
                                } else if state & 3 == state::CODE {
                                    run_thunk!(thunk, state, second, $then);
                                } else {
                                    pc = $then;
                                    leave_to!(Next::Force);
                                }
                            }
                        };
                    }
                    // `acc = force(*place)`. The place gets the value, if Nix cannot see the difference and no other thread can
                    // read the place now.
                    macro_rules! force_place {
                        ($place:expr, $then:expr) => {
                            acc = *$place;
                            if is_thunk(acc) {
                                let thunk = at(acc);
                                let (state, second) = read_shared::<MANY>(thunk);
                                if !MANY && state == state::DONE {
                                    acc = second;
                                    *$place = second;
                                } else if state & 3 == state::DONE {
                                    acc = second;
                                    check_use!(thunk, state);
                                } else if state & 3 == state::CODE {
                                    run_thunk!(thunk, state, second, $then);
                                } else {
                                    pc = $then;
                                    leave_to!(Next::Force);
                                }
                            }
                        };
                    }
                    // `acc` = the result of a function that returns `ERR` for a failure.
                    macro_rules! try_acc {
                        ($value:expr) => {
                            acc = $value;
                            if acc == ERR {
                                leave_to!(Next::Fail);
                            }
                        };
                    }
                    // Starts a function with a set pattern. `cell` is the cell of the argument or `HOLE`.
                    macro_rules! bind_pattern {
                        ($function:expr, $cell:expr, $argument:expr) => {
                            let frame = self.bind_pattern($function, $cell, $argument, sp);
                            if frame.is_null() {
                                pc = code::at(Code::RETURN);
                                leave_to!(Next::Fail);
                            }
                            if frame.addr() < CODE_START {
                                sp = frame.add(SLOTS + (*frame >> 8) as usize);
                            }
                            fp = frame;
                            pc = self.code_of::<MANY>(*at($function) >> 8);
                            if cs >= self.machine.limit.get() {
                                leave_to!(Next::Collect);
                            }
                        };
                    }
                    crate::count!(
                        *self.heap.counts.operations.entry(self.code.operations_at(pc.addr() as u32)).or_default()
                    );
                    self.note_active(cs);
                    'returns: {
                        // After native code that can have moved the frame: then only the record knows it. Another value for `fp` in the middle
                        // of the loop would cost each call some instructions, also where this never runs.
                        macro_rules! go_on_after {
                            ($then:expr, $sp:expr) => {
                                if acc == ERR {
                                    leave_to!(Next::Fail, IN_RECORD);
                                }
                                if (*cs).fp != word_of(fp) {
                                    (*cs).kind = record::RETURN;
                                    (*cs).pc = $then.addr() as u32;
                                    (*cs).sp = $sp.addr() as u32;
                                    cs = cs.add(1);
                                    break 'returns;
                                }
                            };
                        }
                        // For an operation that often is the last one of its body.
                        macro_rules! return_or_continue {
                            ($next:expr) => {
                                if $next == code::operation(op::RET, 0) {
                                    break 'returns;
                                }
                                continue 'code;
                            };
                        }
                        // One arm for each kind of jump: a shared one has to find out its kind again.
                        macro_rules! jump_if_bool {
                            ($wanted:expr) => {{
                                let a = *pc >> 8;
                                if acc != TRUE && acc != FALSE {
                                    self.fail_condition(acc);
                                    leave_to!(Next::Fail);
                                }
                                jump_if!(acc == $wanted, a, 1);
                            }};
                        }
                        macro_rules! jump_if_constant {
                            ($wanted:expr) => {{
                                let a = *pc >> 8;
                                let constant = *pc.add(1);
                                let equal = acc == constant || is_obj(acc) && self.equals_constant(acc, constant);
                                jump_if!(equal == $wanted, a, 2);
                            }};
                        }
                        macro_rules! jump_if_has {
                            ($wanted:expr) => {{
                                let a = *pc >> 8;
                                let has = if let Some((_, slot)) = known_slot!(*pc.add(1), *pc.add(2)) {
                                    slot != NONE
                                } else {
                                    self.find(acc, *pc.add(1), *pc.add(2)) != ERR
                                };
                                jump_if!(has == $wanted, a, 3);
                            }};
                        }
                        'calls: {
                            match *(pc as *const u8) as u32 {
                                op::RET => break 'returns,
                                op::CALL => break 'calls,
                                op::K => {
                                    let next = *pc.add(2);
                                    acc = *pc.add(1);
                                    pc = pc.add(2);
                                    force!(pc);
                                    return_or_continue!(next);
                                }
                                op::LOC => {
                                    let a = *pc >> 8;
                                    let place = fp.add(SLOTS + a as usize);
                                    pc = pc.add(1);
                                    force_place!(place, pc);
                                }
                                op::ALIAS => {
                                    let place = fp.add(SLOTS + (*pc >> 8) as usize);
                                    self.note_alias((*cs.sub(1)).kind, *place, pc.addr() as u32);
                                    pc = pc.add(3);
                                    force_place!(place, pc);
                                }
                                op::LOCD => {
                                    let word = *pc;
                                    let a = word >> 8;
                                    let place = outer_frame(fp, word >> 24).add(SLOTS + (a & 0xFFFF) as usize);
                                    pc = pc.add(1);
                                    force_place!(place, pc);
                                }
                                op::WIDE => {
                                    let place = outer_frame(fp, *pc.add(2)).add(SLOTS + *pc.add(1) as usize);
                                    pc = pc.add(3);
                                    force_place!(place, pc);
                                }
                                op::LSEL => {
                                    let word = *pc;
                                    let a = word >> 8;
                                    let place = outer_frame(fp, word >> 24).add(SLOTS + (a & 0xFFFF) as usize);
                                    pc = pc.add(1);
                                    force_place!(place, pc);
                                    if let Some((object, slot)) = known_slot!(*pc.add(1), *pc.add(2))
                                        && slot != NONE
                                    {
                                        pc = pc.add(3);
                                        force_place!(object.add(SLOTS + slot as usize), pc);
                                    }
                                }
                                op::SEL => {
                                    if let Some((object, slot)) = known_slot!(*pc.add(1), *pc.add(2))
                                        && slot != NONE
                                    {
                                        pc = pc.add(3);
                                        force_place!(object.add(SLOTS + slot as usize), pc);
                                        continue 'code;
                                    }
                                    try_acc!(self.select(acc, *pc.add(1), *pc.add(2)));
                                    pc = pc.add(3);
                                    force!(pc);
                                }
                                op::SELOR => {
                                    let a = *pc >> 8;
                                    if let Some((object, slot)) = known_slot!(*pc.add(1), *pc.add(2)) {
                                        if slot == NONE {
                                            pc = pc.add(a as usize);
                                            continue 'code;
                                        }
                                        pc = pc.add(3);
                                        force_place!(object.add(SLOTS + slot as usize), pc);
                                        continue 'code;
                                    }
                                    let found = self.find(acc, *pc.add(1), *pc.add(2));
                                    if found == ERR {
                                        pc = pc.add(a as usize);
                                        continue 'code;
                                    }
                                    acc = found;
                                    pc = pc.add(3);
                                    force!(pc);
                                }
                                op::SELC => {
                                    try_acc!(self.select(acc, *pc.add(1), *pc.add(2)));
                                    pc = pc.add(3);
                                }
                                op::SELCOR => {
                                    let a = *pc >> 8;
                                    let found = self.find(acc, *pc.add(1), *pc.add(2));
                                    if found == ERR {
                                        pc = pc.add(a as usize);
                                        continue 'code;
                                    }
                                    acc = found;
                                    pc = pc.add(3);
                                }
                                op::SELD | op::SELDC => {
                                    let word = *pc;
                                    let set = pop!();
                                    save!();
                                    try_acc!(self.select_dynamic(set, acc));
                                    pc = pc.add(1);
                                    if word & 0xFF == op::SELD {
                                        force!(pc);
                                    }
                                }
                                op::SELDOR | op::SELDCOR => {
                                    let word = *pc;
                                    let a = word >> 8;
                                    let set = pop!();
                                    save!();
                                    try_acc!(self.find_dynamic(set, acc));
                                    if acc == HOLE {
                                        pc = pc.add(a as usize);
                                        continue 'code;
                                    }
                                    pc = pc.add(1);
                                    if word & 0xFF == op::SELDOR {
                                        force!(pc);
                                    }
                                }
                                op::JHAS => jump_if_has!(true),
                                op::JNHAS => jump_if_has!(false),
                                op::JHASD => {
                                    let a = *pc >> 8;
                                    let set = pop!();
                                    save!();
                                    try_acc!(self.find_dynamic(set, acc));
                                    jump_if!(acc != HOLE, a, 1);
                                }
                                op::CHKS => {
                                    if !self.is_set(acc) {
                                        self.fail_set(acc);
                                        leave_to!(Next::Fail);
                                    }
                                    pc = pc.add(1);
                                }
                                op::JMP => pc = pc.add((*pc >> 8) as usize),
                                op::JF => jump_if_bool!(FALSE),
                                op::JT => jump_if_bool!(TRUE),
                                op::JEQK => jump_if_constant!(true),
                                op::JNEK => jump_if_constant!(false),
                                op::JEQ | op::JNE => {
                                    let word = *pc;
                                    let a = word >> 8;
                                    let left = pop!();
                                    save!();
                                    (*cs).fp = word_of(fp);
                                    let equal = self.operands_eq(left, acc);
                                    fp = at((*cs).fp);
                                    let Ok(equal) = equal else {
                                        self.error.set_step(Step::Operand);
                                        leave_to!(Next::Fail);
                                    };
                                    jump_if!(equal == (word & 0xFF == op::JEQ), a, 1);
                                }
                                op::JLT | op::JNLT => {
                                    let word = *pc;
                                    let a = word >> 8;
                                    let left = pop!();
                                    check_operator!();
                                    let less = if is_small_int(left) && is_small_int(acc) {
                                        ((left << 3) as i32) < ((acc << 3) as i32)
                                    } else {
                                        save!();
                                        (*cs).fp = word_of(fp);
                                        let less = self.is_operand_less(left, acc);
                                        fp = at((*cs).fp);
                                        let Ok(less) = less else { leave_to!(Next::Fail) };
                                        less
                                    };
                                    jump_if!(less == (word & 0xFF == op::JLT), a, 2);
                                }
                                op::PUSH => {
                                    *sp = acc;
                                    sp = sp.add(1);
                                    pc = pc.add(1);
                                }
                                op::PUSHK => {
                                    *sp = *pc.add(1);
                                    sp = sp.add(1);
                                    pc = pc.add(2);
                                }
                                op::PUSHS => {
                                    let a = *pc >> 8;
                                    let is_part = self.heap.is_string(acc) || is_small_int(acc) && a & part::FIRST != 0;
                                    if !is_part {
                                        save!();
                                        (*cs).fp = word_of(fp);
                                        acc = self.string_part(acc, a, Caller::Operation(args_at(sp.sub(1))));
                                        *sp = acc;
                                        go_on_after!(pc.add(1), sp.add(1));
                                    }
                                    *sp = acc;
                                    sp = sp.add(1);
                                    pc = pc.add(1);
                                }
                                op::SETS => {
                                    let word = *pc;
                                    let a = word >> 8;
                                    let first = SLOTS + *pc.add(1) as usize;
                                    let descs = pc.add(2);
                                    for i in 0..a as usize {
                                        let word = build!(*descs.add(i));
                                        *fp.add(first + i) = word;
                                    }
                                    pc = descs.add(a as usize);
                                }
                                op::ENTER => {
                                    let a = *pc >> 8;
                                    fp = self.in_heap::<MANY>(fp);
                                    let header = header(Kind::Frame, a & code::MAX_FRAME);
                                    let (new, new_sp) = self.new_frame::<MANY>(header, a > code::MAX_FRAME, sp);
                                    write_pair(new, header, word_of(fp));
                                    sp = new_sp;
                                    fp = new;
                                    pc = pc.add(1);
                                }
                                op::LEAVE => {
                                    fp = at(*fp.add(1));
                                    pc = pc.add(1);
                                }
                                op::SET => {
                                    let word = *pc;
                                    let a = word >> 8;
                                    let lit = *self.code.lits.entry_at(a as usize);
                                    let object = self.alloc_set(lit.shape, lit.n as usize, lit.origin);
                                    let descs = self.code.descs.entry_at(lit.desc as usize);
                                    for i in 0..lit.n as usize {
                                        let word = build!(*descs.add(i));
                                        *object.add(SLOTS + i) = word;
                                    }
                                    acc = if lit.n == 0 { EMPTY_SET } else { word_of(object) };
                                    let next = *pc.add(1);
                                    pc = pc.add(1);
                                    return_or_continue!(next);
                                }
                                op::LSET => {
                                    let a = *pc >> 8;
                                    fp = self.in_heap::<MANY>(fp);
                                    acc = self.large_literal(a, word_of(fp));
                                    pc = pc.add(1);
                                }
                                op::LIST => {
                                    let word = *pc;
                                    let a = word >> 8;
                                    let (list, items) = self.heap.new_list(a as usize);
                                    let descs = pc.add(1);
                                    for i in 0..a as usize {
                                        let word = build!(*descs.add(i));
                                        *items.add(i) = word;
                                    }
                                    acc = list;
                                    pc = descs.add(a as usize);
                                    let next = *pc;
                                    return_or_continue!(next);
                                }
                                op::ADYN => {
                                    let a = *pc >> 8;
                                    let together = Together::read(*pc.add(2));
                                    let set = pop!();
                                    save!();
                                    try_acc!(self.check_dynamic(set, acc));
                                    if acc == NULL {
                                        acc = self.add_no_name(set, together);
                                    } else {
                                        let cell = build!(*pc.add(1));
                                        acc = self.add_dynamic(set, acc, cell, a, together);
                                    }
                                    pc = pc.add(3);
                                }
                                op::MK => {
                                    let next = *pc.add(2);
                                    acc = build!(*pc.add(1));
                                    pc = pc.add(2);
                                    return_or_continue!(next);
                                }
                                op::WVAR => {
                                    let a = *pc >> 8;
                                    if MANY {
                                        self.machine.cs = cs;
                                    }
                                    let (found, cell) = self.find_in_withs(pc, fp);
                                    match found {
                                        Found::Cell => {
                                            acc = cell;
                                            pc = pc.add(2 + a as usize);
                                            force!(pc);
                                        }
                                        // The set of a `with` is not forced yet. Then this operation runs again.
                                        Found::Unforced => {
                                            acc = cell;
                                            leave_to!(Next::Force);
                                        }
                                        Found::Nothing => leave_to!(Next::Fail),
                                    }
                                }
                                op::UPD => {
                                    let right = pop!();
                                    if !self.is_set(acc) {
                                        self.fail_set(acc);
                                        leave_to!(Next::Fail);
                                    }
                                    acc = self.update(acc, right);
                                    let next = *pc.add(1);
                                    pc = pc.add(1);
                                    return_or_continue!(next);
                                }
                                op::UPDL | op::LUPD => {
                                    if !self.is_set(acc) {
                                        self.fail_set(acc);
                                        leave_to!(Next::Fail);
                                    }
                                    let (value, frame) = self.update_literal::<MANY>(acc, *pc, fp);
                                    (acc, fp) = (value, frame);
                                    let next = *pc.add(1);
                                    pc = pc.add(1);
                                    return_or_continue!(next);
                                }
                                op::LCAT => {
                                    let left = pop!();
                                    try_acc!(self.concat_two_lists(left, acc));
                                    pc = pc.add(1);
                                }
                                op::CATS | op::CATP => {
                                    let word = *pc;
                                    let a = word >> 8;
                                    let parts = sp.sub(a as usize);
                                    let slice = std::slice::from_raw_parts(parts, a as usize);
                                    try_acc!(if word & 0xFF == op::CATS {
                                        self.join_strings(slice)
                                    } else {
                                        self.join_path(slice)
                                    });
                                    sp = parts;
                                    pc = pc.add(1);
                                }
                                op::ADD => {
                                    let left = pop!();
                                    if is_small_int(left) && is_small_int(acc) {
                                        acc = self.heap.int(small_int(left) + small_int(acc));
                                    } else {
                                        save!();
                                        (*cs).fp = word_of(fp);
                                        acc = self.add(left, acc);
                                        go_on_after!(pc.add(1), sp);
                                    }
                                    pc = pc.add(1);
                                }
                                op::SUB => {
                                    let left = pop!();
                                    check_operator!();
                                    if is_small_int(left) && is_small_int(acc) {
                                        acc = self.heap.int(small_int(left) - small_int(acc));
                                    } else {
                                        save!();
                                        try_acc!(self.subtract(left, acc));
                                    }
                                    pc = pc.add(1);
                                }
                                op::MUL => {
                                    let left = pop!();
                                    check_operator!();
                                    save!();
                                    try_acc!(self.multiply(left, acc));
                                    pc = pc.add(1);
                                }
                                op::DIV => {
                                    let left = pop!();
                                    check_operator!();
                                    save!();
                                    try_acc!(self.divide(left, acc));
                                    pc = pc.add(1);
                                }
                                op::FAIL => {
                                    let a = *pc >> 8;
                                    save!();
                                    self.fail_assert(a, fp);
                                    leave_to!(Next::Fail);
                                }
                                op::LATE => {
                                    let a = *pc >> 8;
                                    let address = self.compile_at_first_use(a);
                                    if address == 0 {
                                        leave_to!(Next::Fail);
                                    }
                                    pc = code::at(address);
                                }
                                op::OVERRIDE => {
                                    let a = *pc >> 8;
                                    try_acc!(self.override_names(a, acc, fp));
                                    pc = pc.add(1);
                                }
                                // The verifier checks each body in a debug build.
                                _ => std::hint::unreachable_unchecked(),
                            }
                            continue 'code;
                        }
                        let a = *pc >> 8;
                        let descs = pc.add(1);
                        let then = descs.add(a as usize);
                        if is_obj(acc) {
                            let (head, frame) = read_pair(at(acc));
                            let body =
                                if head as u8 == Kind::Lambda as u8 { self.body_at(head >> 8) } else { Body::THUNK };
                            if body.arity as u32 == a {
                                if body.form == NONE {
                                    let old_sp = sp;
                                    let (new, new_sp) = self.new_frame::<MANY>(body.header, body.in_heap != 0, sp);
                                    let mut i = 0;
                                    loop {
                                        *new.add(SLOTS).add(i) = build!(*descs.add(i));
                                        i += 1;
                                        if i == a as usize {
                                            break;
                                        }
                                    }
                                    write_pair(new, body.header, frame);
                                    push_return!(then, old_sp);
                                    sp = new_sp;
                                    fp = new;
                                    pc = code::at(body.pc);
                                    continue 'code;
                                }
                                // The argument of a set pattern is forced first.
                                let function = acc;
                                let descriptor = *descs;
                                if desc::is_thunk(descriptor) {
                                    push_return!(then, sp);
                                    push_record!(record::PATTERN, function, HOLE, sp);
                                    pc = self.code_of::<MANY>(descriptor >> 2);
                                    continue 'code;
                                }
                                acc = build!(descriptor);
                                push_return!(then, sp);
                                if let Some(argument) = self.known::<HELPER>(acc, cs) {
                                    bind_pattern!(function, acc, argument);
                                } else {
                                    push_record!(record::PATTERN, function, acc, sp);
                                    pc = code::at(Code::RETURN);
                                    leave_to!(Next::Force);
                                }
                                continue 'code;
                            }
                        } else if let Some(number) = builtin_number(acc) {
                            let builtin = BUILTINS.get_unchecked(number as usize);
                            // Near the limit of the calls, the other way has a record that is counted.
                            let is_far = cs < self.machine.limit.get();
                            if builtin.arity as u32 == a && matches!(builtin.last, Last::Cell | Last::Value) && is_far {
                                let args = sp;
                                let last = (a as usize).wrapping_sub(1);
                                for i in 0..last {
                                    *args.add(i) = build!(*descs.add(i));
                                }
                                let descriptor = *descs.add(last);
                                if builtin.last == Last::Value {
                                    let is_new = desc::is_thunk(descriptor);
                                    if !is_new {
                                        acc = build!(descriptor);
                                        if let Some(value) = self.known::<HELPER>(acc, cs) {
                                            acc = value;
                                        }
                                    }
                                    if is_new || is_thunk(acc) {
                                        let kind = record::BUILTIN | number << 8;
                                        push_record!(kind, then.addr() as u32 | IN_BUILTIN, word_of(fp), args);
                                        sp = args.add(last);
                                        if is_new {
                                            pc = self.code_of::<MANY>(descriptor >> 2);
                                            continue 'code;
                                        }
                                        pc = code::at(Code::RETURN);
                                        leave_to!(Next::Force);
                                    }
                                } else {
                                    acc = build!(descriptor);
                                }
                                *args.add(last) = acc;
                                self.machine.sp = args.add(last + 1);
                                self.machine.cs = cs;
                                (*cs).pc = pc.addr() as u32 | IN_BUILTIN;
                                (*cs).fp = word_of(fp);
                                acc = (builtin.f)(self, args_at(args));
                                fp = at((*cs).fp);
                                if acc == ERR {
                                    leave_to!(Next::Fail);
                                }
                                pc = then;
                                let next = *pc;
                                force!(pc);
                                return_or_continue!(next);
                            }
                        }
                        let args = sp;
                        for i in 0..a as usize {
                            *args.add(i) = build!(*descs.add(i));
                        }
                        push_return!(then, args);
                        sp = args.add(a as usize);
                        leave_to!(Next::Apply, a);
                    }
                    // Half of all returns come to another return. Each field is a load of its own, because `push_record` wrote it so.
                    let mut top = cs;
                    let is_unusual = loop {
                        top = top.sub(1);
                        let kind = (*top).kind;
                        if is_thunk(kind) {
                            let done = self.heap.done_state(acc);
                            if !MANY {
                                write_pair(at(kind), done, acc);
                            } else if !self.finish_thunk::<HELPER>(top, done, acc) {
                                cs = top;
                                pc = code::at(Code::RETURN);
                                leave_to!(Next::Fail);
                            }
                        } else if kind != record::RETURN {
                            break true;
                        }
                        let then = code::at((*top).pc);
                        if *then != op::RET {
                            pc = then;
                            fp = at((*top).fp);
                            sp = pointer(whole_address((*top).sp)) as *mut u32;
                            break false;
                        }
                    };
                    cs = top;
                    self.note_active(cs);
                    if !is_unusual {
                        continue 'code;
                    }
                    let record = *top;
                    let more = record.kind >> 8;
                    match record.kind & 0xFF {
                        record::NATIVE => {
                            return self.leave(acc, record.stack(), cs);
                        }
                        record::BUILTIN => {
                            let builtin = BUILTINS.get_unchecked(more as usize);
                            pc = code::at(record.pc & !IN_BUILTIN);
                            sp = record.stack();
                            let end = sp.add(builtin.arity as usize);
                            *end.sub(1) = acc;
                            self.machine.sp = end;
                            self.machine.cs = cs;
                            acc = (builtin.f)(self, args_at(sp));
                            fp = at((*cs).fp);
                            if acc == ERR {
                                self.add_waiting(record.pc, (*cs).fp, None);
                                pc = code::at(Code::RETURN);
                                leave_to!(Next::Fail);
                            }
                            force!(pc);
                        }
                        record::MORE => {
                            pc = code::at(Code::RETURN);
                            sp = record.stack().add(more as usize);
                            leave_to!(Next::Apply, more);
                        }
                        record::MARK => {
                            acc = self.end_marked(top, sp, acc);
                            pc = code::at(Code::RETURN);
                            cs = top.add(1);
                        }
                        record::PATTERN => {
                            sp = record.stack();
                            bind_pattern!(record.pc, record.fp, acc);
                        }
                        kind => {
                            pc = code::at(Code::RETURN);
                            sp = record.stack();
                            if kind == record::TRY {
                                acc = self.try_result(true, record.pc);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The result of `find_in_withs`.
pub(crate) enum Found {
    Cell,
    Unforced,
    Nothing,
}

/// The number of a builtin. LLVM would go back from this difference to the word, and add the address of the table with a constant of
/// 64 bits.
#[inline(always)]
fn builtin_number(w: Word) -> Option<u32> {
    let number = opaque(w.wrapping_sub(FIRST_BUILTIN));
    if number < FIRST_SYMBOL - FIRST_BUILTIN { Some(number) } else { None }
}

#[inline(always)]
pub(crate) fn args_at(sp: *mut u32) -> Args {
    Args(((sp.addr() / 4) as u32).wrapping_sub((BASE / 4) as u32))
}

#[inline(always)]
pub(crate) unsafe fn outer_frame(mut frame: *mut u32, mut depth: u32) -> *mut u32 {
    while depth != 0 {
        frame = at(unsafe { *frame.add(1) });
        // Most depths are 1 to 3, and LLVM would unroll a loop with a known count.
        depth = opaque(depth).wrapping_sub(1);
    }
    frame
}
