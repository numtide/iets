//! The rare work of the loop in `run.rs`: unusual calls and returns, set patterns, errors, and selections without a cache.

use crate::builtins::{BUILTINS, Last};
use crate::code::{self, Code, cache, desc};
use crate::details::end_of;
use crate::error::{CALL_SITE, Class, Failed, Msg, Place, Step, TOO_MANY_CALLS, Trace, calling_builtin, similar_names};
use crate::heap::{SLOTS, at, read_pair, state, word_of, write_pair};
use crate::run::{Found, Next, Record, Regs, args_at, outer_frame, record};
use crate::sym;
use crate::table::{NumberMap, pair};
use crate::vm::Vm;
use crate::word::*;

/// `max-call-depth` of Nix.
pub(crate) const MAX_CALLS: usize = 10_000;

/// How Nix prints a position that is not known.
const NO_PLACE: &str = "«none»:0";
const SELECTED_NAME: &str = "while evaluating an attribute name";
const CALLING_FUNCTOR: &str = "while calling a functor (an attribute set with a '__functor' attribute)";
const BAD_CONTEXT: &str =
    "while evaluating the error message passed to builtins.addErrorContext, another error occurred: ";

/// The fields of `Vm` for this module.
pub(crate) struct SlowState {
    /// By form and shape: the number of a plan.
    plan_of: NumberMap,
    /// For each name of the pattern: its slot in the argument, or `NONE` if it takes the default.
    plans: Vec<Box<[u32]>>,
}

impl SlowState {
    pub fn new() -> SlowState {
        SlowState { plan_of: NumberMap::new(1 << 12), plans: Vec::new() }
    }
}

/// The frame of an operation that failed or waits. The records above it are gone, but nothing ran since then.
#[derive(Clone, Copy)]
pub(crate) struct ActiveFrame(*mut u32);

impl ActiveFrame {
    /// The cell of a local, from its descriptor.
    pub fn local(self, code: &Code, descriptor: u32) -> Word {
        unsafe { *place_of_local(code, descriptor, self.0) }
    }
}

unsafe fn place_of_local(code: &Code, descriptor: u32, fp: *mut u32) -> *mut u32 {
    let payload = descriptor >> 3;
    let (slot, depth) = if descriptor & 7 == desc::WIDE_LOCAL {
        (code.descs.get(payload), code.descs.get(payload + 1))
    } else {
        (payload & 0xFFFF, payload >> 16)
    };
    unsafe { outer_frame(fp, depth).add(SLOTS + slot as usize) }
}

impl Vm {
    /// The function of a thunk that is a call and did not run yet.
    pub(crate) fn applied_function(&self, cell: Word) -> Option<BodyId> {
        if !is_thunk(cell) {
            return None;
        }
        let (state, function) = unsafe { read_pair(at(cell)) };
        let function = self.heap.done(function).filter(|_| state & 3 == state::APPLY)?;
        let (inner, _) = self.heap.as_partial(function).unwrap_or((function, &[]));
        self.heap.lambda(inner).map(|(body, _)| body)
    }

    /// Goes on from a state that `run` does not handle, up to the next operation. If the `pc` of the result is null, `run`
    /// must return `acc`.
    #[inline(always)]
    pub(crate) unsafe fn transfer(&mut self, mut regs: Regs, mut next: Next) -> Regs {
        loop {
            crate::count!(self.heap.counts.steps[next as usize]);
            next = match next {
                Next::Run => return regs,
                Next::Force => unsafe { self.start_force(&mut regs) },
                Next::Return => unsafe { self.finish_record(&mut regs) },
                Next::Apply => unsafe { self.apply(&mut regs) },
                Next::Fail => unsafe { self.unwind(&mut regs) },
            };
        }
    }

    #[inline(always)]
    unsafe fn push_record(&self, regs: &mut Regs, kind: u32, pc: u32, fp: Word, sp: *mut u32) {
        unsafe {
            *regs.cs = Record { kind, pc, fp, sp: sp.addr() as u32 };
            regs.cs = regs.cs.add(1);
        }
    }

    /// Lets the next operation be a return. So a cell that `Next::Force` gets then goes to the record on top.
    #[inline(always)]
    fn return_next(&self, regs: &mut Regs) {
        regs.pc = code::at(Code::RETURN);
    }

    unsafe fn start_force(&mut self, regs: &mut Regs) -> Next {
        unsafe {
            if !is_thunk(regs.acc) {
                return Next::Run;
            }
            let thunk = at(regs.acc);
            let (state, second) = read_pair(thunk);
            match state & 3 {
                state::DONE => {
                    regs.acc = second;
                    return Next::Run;
                }
                state::BUSY => {
                    self.fail_forced(regs, state, second);
                    return Next::Fail;
                }
                _ => {}
            }
            let (pc, fp) = (regs.pc.addr() as u32, word_of(regs.fp));
            self.push_record(regs, regs.acc, pc, fp, regs.sp);
            if state & 3 == state::CODE {
                *thunk = state ^ (state::CODE ^ state::BUSY);
                regs.fp = at(second);
                regs.pc = code::at(self.code.body(state >> 2).pc);
                return Next::Run;
            }
            *thunk = state ^ (state::APPLY ^ state::BUSY) | state::BUSY_APPLY;
            regs.count = state >> 2;
            regs.acc = second;
            std::ptr::copy_nonoverlapping(thunk.add(2), regs.sp, regs.count as usize);
            regs.sp = regs.sp.add(regs.count as usize);
            Next::Apply
        }
    }

    #[cold]
    #[inline(never)]
    fn fail_forced(&mut self, regs: &mut Regs, state: u32, number: u32) {
        if state == state::FAILED {
            self.error.repeat(number);
        } else {
            self.fail_here(Class::Recursion, "infinite recursion encountered");
            self.error.cycle = regs.acc;
        }
        self.add_waiting(regs.cs, regs.pc.addr() as u32, word_of(regs.fp));
        self.return_next(regs);
    }

    /// Adds the step for what goes on at `pc` when it has its value. A return gives the value to the next record, which is
    /// what waits then.
    #[cold]
    #[inline(never)]
    fn add_waiting(&mut self, cs: *mut Record, pc: u32, fp: Word) {
        if pc != Code::RETURN && !self.is_caught(cs) {
            let frame = ActiveFrame(at(fp));
            self.add_details(pc, frame, true);
        }
        self.add_caller(pc);
    }

    /// Adds the step for the call of a builtin.
    fn add_caller(&mut self, pc: u32) {
        if pc != Code::RETURN {
            self.error.add(Step::Before(pc));
        }
    }

    /// Whether a `tryEval` will catch the current error, so that nobody sees it. `cs` is the end of the records.
    fn is_caught(&mut self, cs: *mut Record) -> bool {
        if let Some(is_caught) = self.error.is_caught {
            return is_caught;
        }
        let first = self.machine.first_record;
        let records = unsafe { std::slice::from_raw_parts(first, cs.offset_from_unsigned(first)) };
        let is_caught = self.error.current.class.is_caught() && records.iter().any(|record| record.kind == record::TRY);
        self.error.is_caught = Some(is_caught);
        is_caught
    }

    /// Gives the value in `acc` to the record on top.
    unsafe fn finish_record(&mut self, regs: &mut Regs) -> Next {
        unsafe {
            regs.cs = regs.cs.sub(1);
            let top = *regs.cs;
            crate::count!(
                self.heap.counts.records
                    [if is_thunk(top.kind) { 7 } else { (top.kind & 0xFF).min(record::CONTEXT) as usize }]
            );
            regs.sp = std::ptr::without_provenance_mut(top.sp as usize);
            if is_thunk(top.kind) {
                let done = if self.heap.keeps_cell(regs.acc) { state::DONE_CELL } else { state::DONE };
                write_pair(at(top.kind), done, regs.acc);
            } else if top.kind != record::RETURN {
                return self.finish_unusual(regs, top);
            }
            regs.pc = code::at(top.pc);
            regs.fp = at(top.fp);
            Next::Run
        }
    }

    unsafe fn finish_unusual(&mut self, regs: &mut Regs, top: Record) -> Next {
        unsafe {
            match top.kind & 0xFF {
                record::NATIVE => {
                    regs.pc = std::ptr::null();
                    Next::Run
                }
                record::BUILTIN => {
                    let builtin = &BUILTINS[(top.kind >> 8) as usize];
                    let args = regs.sp;
                    *args.add(builtin.arity as usize - 1) = regs.acc;
                    regs.pc = code::at(top.pc);
                    regs.fp = at(top.fp);
                    let next = self.call_builtin(regs, top.kind >> 8, args);
                    if next == Next::Fail {
                        self.add_caller(top.pc);
                        self.return_next(regs);
                    }
                    next
                }
                record::MORE => {
                    regs.count = top.kind >> 8;
                    regs.sp = regs.sp.add(regs.count as usize);
                    Next::Apply
                }
                record::PATTERN => {
                    let next = self.bind_pattern(regs, top.pc, top.fp);
                    if next == Next::Fail {
                        // `pc` is still in the code of the argument.
                        self.return_next(regs);
                    }
                    next
                }
                record::TRY => {
                    regs.acc = self.try_result(true, top.pc);
                    Next::Return
                }
                _ => Next::Return,
            }
        }
    }

    /// The result can be a cell. It is forced, and `pc` runs then.
    #[inline(always)]
    unsafe fn call_builtin(&mut self, regs: &mut Regs, number: u32, args: *mut u32) -> Next {
        unsafe {
            let builtin = &BUILTINS[number as usize];
            self.machine.sp = args.add(builtin.arity as usize);
            self.machine.cs = regs.cs;
            regs.acc = (builtin.f)(self, args_at(args));
            if regs.acc == ERR {
                return Next::Fail;
            }
            Next::Force
        }
    }

    /// Applies `acc` to the `count` words below `sp`. The record on top gets the result.
    unsafe fn apply(&mut self, regs: &mut Regs) -> Next {
        unsafe {
            self.return_next(regs);
            if let Some(value) = self.heap.done(regs.acc) {
                regs.acc = value;
            } else {
                let args = regs.sp.sub(regs.count as usize);
                self.push_record(regs, record::MORE | regs.count << 8, 0, 0, args);
                return Next::Force;
            }
            let function = regs.acc;
            if let Some((number, frame)) = self.heap.lambda(function) {
                return self.apply_lambda(regs, number, frame);
            }
            if is_builtin(function) {
                return self.apply_builtin(regs, function - FIRST_BUILTIN);
            }
            if let Some((inner, held)) = self.heap.as_partial(function) {
                let held = std::slice::from_raw_parts(held.as_ptr(), held.len());
                self.insert_args(regs, held);
                regs.acc = inner;
                return Next::Apply;
            }
            if self.is_set(function)
                && let Some(functor) = self.get(function, sym::FUNCTOR)
            {
                return self.apply_functor(regs, function, functor);
            }
            self.fail_call(function);
            Next::Fail
        }
    }

    /// The result of `functor` for the set and the first argument gets the other arguments.
    unsafe fn apply_functor(&mut self, regs: &mut Regs, set: Word, functor: Word) -> Next {
        unsafe {
            if regs.count > 1 {
                let rest = regs.count - 1;
                self.push_record(regs, record::MORE | rest << 8, 0, 0, regs.sp.sub(rest as usize));
                let first = *regs.sp.sub(regs.count as usize);
                *regs.sp = first;
                regs.sp = regs.sp.add(1);
                regs.count = 1;
            }
            self.push_record(regs, record::FUNCTOR, set, 0, regs.sp);
            if regs.cs >= self.machine.limit && !self.check_depth(regs.cs) {
                return Next::Fail;
            }
            self.insert_args(regs, &[set]);
            regs.acc = functor;
            Next::Apply
        }
    }

    /// Puts words before the arguments.
    unsafe fn insert_args(&mut self, regs: &mut Regs, words: &[Word]) {
        unsafe {
            let args = regs.sp.sub(regs.count as usize);
            std::ptr::copy(args, args.add(words.len()), regs.count as usize);
            std::ptr::copy_nonoverlapping(words.as_ptr(), args, words.len());
            regs.sp = regs.sp.add(words.len());
            regs.count += words.len() as u32;
        }
    }

    /// Compares the number of arguments with the arity. The result has the first argument, if there are enough.
    ///
    /// With too few, it makes a partial application. With too many, it leaves the other ones for later.
    #[inline(always)]
    unsafe fn take_args(&mut self, regs: &mut Regs, arity: u32) -> Option<*mut u32> {
        unsafe {
            let args = regs.sp.sub(regs.count as usize);
            if regs.count < arity {
                let held = std::slice::from_raw_parts(args, regs.count as usize);
                regs.acc = self.heap.partial(regs.acc, held);
                return None;
            }
            if regs.count > arity {
                let rest = regs.count - arity;
                self.push_record(regs, record::MORE | rest << 8, 0, 0, args.add(arity as usize));
            }
            Some(args)
        }
    }

    unsafe fn apply_lambda(&mut self, regs: &mut Regs, number: BodyId, frame: Word) -> Next {
        unsafe {
            let body = self.code.body(number);
            let Some(args) = self.take_args(regs, body.arity as u32) else { return Next::Return };
            if body.form != NONE {
                self.push_record(regs, record::PATTERN, regs.acc, *args, regs.sp);
                regs.acc = *args;
                return Next::Force;
            }
            let (new, sp) = self.new_frame(body.header, body.in_heap != 0, regs.sp);
            write_pair(new, body.header, frame);
            for i in 0..body.arity as usize {
                *new.add(SLOTS + i) = *args.add(i);
            }
            regs.sp = sp;
            regs.fp = new;
            regs.pc = code::at(body.pc);
            Next::Run
        }
    }

    unsafe fn apply_builtin(&mut self, regs: &mut Regs, number: u32) -> Next {
        unsafe {
            let builtin = &BUILTINS[number as usize];
            let arity = builtin.arity as usize;
            let Some(mut args) = self.take_args(regs, arity as u32) else { return Next::Return };
            if args.add(arity) != regs.sp {
                // The arguments that are left must stay below `sp` when the builtin runs.
                std::ptr::copy_nonoverlapping(args, regs.sp, arity);
                args = regs.sp;
                regs.sp = args.add(arity);
            }
            let last = *args.add(arity - 1);
            match builtin.last {
                Last::Cell => return self.call_builtin(regs, number, args),
                Last::Value => {
                    let kind = record::BUILTIN | number << 8;
                    let fp = word_of(regs.fp);
                    self.push_record(regs, kind, Code::RETURN, fp, args);
                }
                Last::Try => self.push_record(regs, record::TRY, last, 0, regs.sp),
                Last::Context => self.push_record(regs, record::CONTEXT, *args, 0, regs.sp),
            }
            regs.acc = last;
            Next::Force
        }
    }

    // Set patterns.

    /// Starts a function with a set pattern. `acc` is the value of the argument. `cell` is its cell or `HOLE`.
    unsafe fn bind_pattern(&mut self, regs: &mut Regs, function: Word, cell: Word) -> Next {
        unsafe {
            let (argument, first) = (regs.acc, if cell == HOLE { regs.acc } else { cell });
            let (number, frame) = self.heap.lambda(function).expect("a function");
            let body = self.code.body(number);
            if !self.is_set(argument) {
                self.fail_argument(argument, function);
                return Next::Fail;
            }
            let (new, sp) = self.new_frame(body.header, body.in_heap != 0, regs.sp);
            write_pair(new, body.header, frame);
            *new.add(SLOTS) = first;
            regs.sp = sp;
            regs.fp = new;
            let names = new.add(SLOTS + 1);
            let result = if self.is_partial_overlay(argument, body.form) {
                self.bind_each(argument, body.form, function, names)
            } else {
                self.bind_by_plan(argument, body.form, function, names)
            };
            let Ok(has_defaults) = result else { return Next::Fail };
            if has_defaults {
                regs.fp = self.bind_defaults(body.form, new);
            }
            regs.pc = code::at(body.pc);
            Next::Run
        }
    }

    /// Whether it is better to read one name at a time than to merge all names of an overlay.
    fn is_partial_overlay(&self, argument: Word, form: u32) -> bool {
        self.heap.kind(argument) == Some(Kind::Overlay) && self.code.forms[form as usize].ellipsis
    }

    /// Fills the slots. A slot without a value gets `HOLE`. True if there is one.
    unsafe fn bind_each(&mut self, set: Word, form: u32, function: Word, to: *mut u32) -> Result<bool, Failed> {
        let mut has_defaults = false;
        for i in 0..self.code.forms[form as usize].names.len() {
            let pattern = &self.code.forms[form as usize];
            let (name, default) = (pattern.names[i], pattern.defaults[i]);
            let word = match self.get(set, name) {
                Some(word) => word,
                None if default == NONE => return Err(self.fail_missing(name, function)),
                None => HOLE,
            };
            has_defaults |= word == HOLE;
            unsafe { *to.add(i) = word };
        }
        Ok(has_defaults)
    }

    unsafe fn bind_by_plan(&mut self, set: Word, form: u32, function: Word, to: *mut u32) -> Result<bool, Failed> {
        let shape = self.shape_of(set);
        let plan = match self.slow.plan_of.get(pair(form, shape)) {
            Some(plan) => plan,
            None => self.make_pattern_plan(form, shape, function)?,
        };
        if set == EMPTY_SET {
            let n = self.slow.plans[plan as usize].len();
            unsafe { std::slice::from_raw_parts_mut(to, n) }.fill(HOLE);
            return Ok(n != 0);
        }
        unsafe {
            let slots = self.all_slots(set);
            let mut has_defaults = false;
            for (i, &slot) in self.slow.plans[plan as usize].iter().enumerate() {
                *to.add(i) = if slot == NONE {
                    has_defaults = true;
                    HOLE
                } else {
                    *slots.add(slot as usize)
                };
            }
            Ok(has_defaults)
        }
    }

    #[cold]
    #[inline(never)]
    fn make_pattern_plan(&mut self, form: u32, shape: ShapeId, function: Word) -> Result<u32, Failed> {
        let pattern = &self.code.forms[form as usize];
        let mut plan = Vec::with_capacity(pattern.names.len());
        for (&name, &default) in pattern.names.iter().zip(&pattern.defaults) {
            let slot = self.shapes.find(shape, name).unwrap_or(NONE);
            if slot == NONE && default == NONE {
                return Err(self.fail_missing(name, function));
            }
            plan.push(slot);
        }
        if !pattern.ellipsis {
            let unexpected = self.shapes.names(shape).iter().find(|name| pattern.names.binary_search(name).is_err());
            if let Some(&name) = unexpected {
                return Err(self.fail_unexpected(name, form, function));
            }
        }
        self.slow.plans.push(plan.into());
        let plan = self.slow.plans.len() as u32 - 1;
        self.slow.plan_of.insert(pair(form, shape), plan);
        Ok(plan)
    }

    /// Fills the slots with `HOLE`, in the order of the symbols. The result is the frame, which can move.
    unsafe fn bind_defaults(&mut self, form: u32, mut frame: *mut u32) -> *mut u32 {
        unsafe {
            for i in 0..self.code.forms[form as usize].defaults.len() {
                if *frame.add(SLOTS + 1 + i) != HOLE {
                    continue;
                }
                let default = self.code.forms[form as usize].defaults[i];
                let (word, new) = self.build(default, frame);
                frame = new;
                *frame.add(SLOTS + 1 + i) = word;
            }
            frame
        }
    }

    /// An error about the argument of a function with a set pattern.
    fn fail_names(&mut self, class: Class, function: Word, problem: &str, name: Sym) -> Failed {
        let (body, _) = self.heap.lambda(function).expect("a function");
        let called = self.code.name_of(body).map_or(&b"anonymous lambda"[..], |name| self.syms.text(name));
        let msg = Msg::new("function '").bytes(called).text("' called ").text(problem);
        self.fail(class, msg.text(" argument '").bytes(&self.quoted_name(name)).text("'"));
        self.error.set_place(Place::Function(body));
        self.trace_at(CALL_SITE, Place::Caller);
        Failed
    }

    #[cold]
    fn fail_argument(&mut self, argument: Word, function: Word) {
        let (body, _) = self.heap.lambda(function).expect("a function");
        self.fail_type("a set", argument);
        self.trace_at("while evaluating the value passed for the lambda argument", Place::Function(body));
        self.trace_at(CALL_SITE, Place::Caller);
    }

    #[cold]
    fn fail_missing(&mut self, name: Sym, function: Word) -> Failed {
        self.fail_names(Class::MissingArg, function, "without required", name)
    }

    #[cold]
    fn fail_unexpected(&mut self, name: Sym, form: u32, function: Word) -> Failed {
        let failed = self.fail_names(Class::Type, function, "with unexpected", name);
        let names = self.code.forms[form as usize].names.iter().map(|&name| self.syms.text(name));
        self.error.current.similar = similar_names(self.syms.text(name), names);
        failed
    }

    #[cold]
    fn fail_call(&mut self, value: Word) {
        let msg = Msg::new("attempt to call something which is not a function but ");
        let msg = msg.bytes(&self.describe(value));
        self.fail_here(Class::Type, msg);
    }

    /// `value` is a condition but no Boolean.
    #[cold]
    #[inline(never)]
    pub(crate) fn fail_condition(&mut self, value: Word) {
        self.fail_type("a Boolean", value);
        self.error.set_place(Place::Caller);
    }

    // Failures.

    /// Removes records until one of them can go on.
    #[cold]
    #[inline(never)]
    unsafe fn unwind(&mut self, regs: &mut Regs) -> Next {
        unsafe {
            let pc = regs.pc.addr() as u32;
            if pc != Code::RETURN {
                if !self.is_caught(regs.cs) {
                    self.add_details(end_of(&self.code, pc), ActiveFrame(regs.fp), false);
                }
                self.error.add(Step::At(pc));
            }
            loop {
                regs.cs = regs.cs.sub(1);
                let top = *regs.cs;
                regs.sp = std::ptr::without_provenance_mut(top.sp as usize);
                if is_thunk(top.kind) {
                    if self.error.cycle == top.kind {
                        self.add_note("entering the infinite recursion");
                    }
                    write_pair(at(top.kind), state::FAILED, self.error.keep());
                    self.add_waiting(regs.cs, top.pc, top.fp);
                    continue;
                }
                match top.kind & 0xFF {
                    record::NATIVE => {
                        self.error.add(Step::Native);
                        regs.acc = ERR;
                        regs.pc = std::ptr::null();
                        return Next::Run;
                    }
                    record::RETURN => self.add_waiting(regs.cs, top.pc, top.fp),
                    record::BUILTIN => {
                        self.error.add(Step::Argument(top.kind >> 8));
                        self.add_caller(top.pc);
                    }
                    record::PATTERN => self.trace_at(CALL_SITE, Place::Caller),
                    record::TRY if self.error.current.class.is_caught() => {
                        regs.acc = self.try_result(false, FALSE);
                        return Next::Return;
                    }
                    record::TRY => self.trace_at(calling_builtin("tryEval"), Place::Caller),
                    record::CONTEXT => {
                        self.machine.sp = regs.sp;
                        self.machine.cs = regs.cs;
                        self.add_context(top.pc);
                    }
                    record::FUNCTOR => {
                        let at = self.attr_place(self.origin_of(top.pc), sym::FUNCTOR);
                        self.error.add(at.map_or(Step::Native, Step::Attribute));
                        self.trace_at(CALLING_FUNCTOR, Place::Caller);
                    }
                    _ => {}
                }
            }
        }
    }

    /// The error of an `assert`. `fp` is its frame, which lies in the heap or below `machine.sp`.
    #[cold]
    pub(crate) unsafe fn fail_assert(&mut self, number: u32, fp: *mut u32) {
        let frame = word_of(unsafe { self.in_heap(fp) });
        self.explain_assert(number, frame);
    }

    /// Adds a line that Nix always prints.
    fn add_note(&mut self, msg: impl Into<Msg>) {
        self.error.add_trace(Trace { msg: msg.into(), at: Place::Unknown, always: true });
    }

    /// Adds the text of `addErrorContext` to the error.
    fn add_context(&mut self, text: Word) {
        let waiting = self.error.set_aside();
        let (mut bytes, mut context) = (Vec::new(), 0);
        let how = crate::ops::Coerce { more: false, copy: false, canon: true };
        let note = match self.coerce(text, how, &mut bytes, &mut context) {
            Ok(()) => Msg::from(bytes),
            Err(Failed) => Msg::new(BAD_CONTEXT).bytes(self.error.current.msg.as_bytes()),
        };
        self.error.resume(waiting);
        self.add_note(note);
    }

    /// Counts the calls that are active as Nix does, or fewer. False if there are too many.
    #[cold]
    #[inline(never)]
    pub(crate) fn check_depth(&mut self, cs: *mut Record) -> bool {
        let first = self.machine.first_record;
        let records = unsafe { std::slice::from_raw_parts(first, cs.offset_from_unsigned(first)) };
        let calls = self.machine.nested + records.iter().filter(|record| self.is_call(record)).count();
        if calls > MAX_CALLS + 1 {
            self.fail_here(Class::Recursion, TOO_MANY_CALLS);
            let last = unsafe { &mut *cs.sub(1) };
            if last.kind == record::RETURN {
                // The call does not start, so its record must give no line.
                last.kind = record::MORE;
            }
            return false;
        }
        // Each call adds at least one record, so nothing can be missed until then.
        self.machine.limit = unsafe { cs.add(MAX_CALLS + 2 - calls) };
        true
    }

    /// Whether Nix has a call for this record. A native force is a part of a call that is counted already, or of an operator.
    fn is_call(&self, record: &Record) -> bool {
        const NATIVE_CALL: u32 = record::NATIVE | (Next::Apply as u32) << 8;
        if is_thunk(record.kind) {
            return unsafe { *at(record.kind) } & state::BUSY_APPLY == state::BUSY_APPLY;
        }
        match record.kind & 0xFF {
            record::BUILTIN => record.pc != Code::RETURN,
            _ => matches!(record.kind, record::RETURN | record::FUNCTOR | NATIVE_CALL),
        }
    }

    /// The address of the code, or 0 for a failure.
    #[inline(never)]
    pub(crate) fn compile_at_first_use(&mut self, late: u32) -> u32 {
        match self.compile_late(late) {
            Ok(pc) => pc,
            Err(error) => {
                let file = self.code.lates.get(late).file;
                self.fail_syntax(file, error);
                0
            }
        }
    }

    // Selections.

    /// The cell of a name for `SEL` and `SELC`, or `ERR`. It fills the cache.
    #[inline(never)]
    pub(crate) fn select(&mut self, set: Word, name: Sym, cache_index: u32) -> Word {
        if !self.is_set(set) {
            return self.fail_selection(set);
        }
        match self.find_in(set, name, cache_index, false) {
            ERR => self.fail_missing_in(set, name),
            cell => cell,
        }
    }

    #[cold]
    #[inline(never)]
    fn fail_selection(&mut self, value: Word) -> Word {
        self.fail_type("a set", value);
        self.trace_at("while selecting an attribute", Place::Caller);
        ERR
    }

    /// The cell of a name for `SELOR` and `JHAS`, or `ERR` if there is none. This is no failure.
    #[inline(never)]
    pub(crate) fn find(&mut self, set: Word, name: Sym, cache_index: u32) -> Word {
        if !self.is_set(set) {
            return ERR;
        }
        self.find_in(set, name, cache_index, true)
    }

    #[inline(always)]
    fn find_in(&mut self, set: Word, name: Sym, cache_index: u32, keep_absent: bool) -> Word {
        crate::count!(self.heap.counts.cache_misses);
        if self.heap.kind(set) == Some(Kind::Overlay) {
            return self.get(set, name).unwrap_or(ERR);
        }
        let shape = self.shape_of(set);
        let slot = self.shapes.find(shape, name);
        if slot.is_some() || keep_absent {
            self.code.caches.set(cache_index, cache(shape, slot.unwrap_or(NONE)));
        }
        slot.map_or(ERR, |slot| self.slot(set, slot))
    }

    /// For `SELD`: the cell of the name in `set`, which is a cell.
    #[inline(never)]
    pub(crate) fn select_dynamic(&mut self, set: Word, name: Word) -> Word {
        let Ok(name) = self.dynamic_name(name) else { return ERR };
        let set = self.force(set);
        if set == ERR {
            return ERR;
        }
        if !self.is_set(set) {
            return self.fail_selection(set);
        }
        self.get(set, name).unwrap_or_else(|| self.fail_missing_in(set, name))
    }

    /// For `SELDOR` and `JHASD`: as `select_dynamic`, but `HOLE` if there is no such name.
    #[inline(never)]
    pub(crate) fn find_dynamic(&mut self, set: Word, name: Word) -> Word {
        let Ok(name) = self.dynamic_name(name) else { return ERR };
        let set = self.force(set);
        if set == ERR || !self.is_set(set) {
            return if set == ERR { ERR } else { HOLE };
        }
        self.get(set, name).unwrap_or(HOLE)
    }

    /// The symbol of a value that is used as a name.
    pub(crate) fn dynamic_name(&mut self, name: Word) -> Result<Sym, Failed> {
        self.used_name(name, SELECTED_NAME, Place::Operand)
    }

    /// `dynamic_name` with the line for a value that is no name.
    fn used_name(&mut self, name: Word, what: &str, at: Place) -> Result<Sym, Failed> {
        if is_symbol(name) {
            return Ok(word_sym(name));
        }
        let result = self.need_name(name);
        if result.is_err() {
            if !self.heap.is_string(name) {
                self.error.set_place(at);
            }
            self.trace_at(what, at);
        }
        result
    }

    /// For `ADYN`: `NULL` for a null name, or `ERR` if the name cannot be added.
    #[inline(never)]
    pub(crate) fn check_dynamic(&mut self, set: Word, name: Word) -> Word {
        if name == NULL {
            return NULL;
        }
        let Ok(name) = self.used_name(name, "while evaluating the name of a dynamic attribute", Place::Caller) else {
            return ERR;
        };
        if self.get(set, name).is_some() {
            return self.fail_defined(set, name);
        }
        sym_word(name)
    }

    #[cold]
    fn fail_defined(&mut self, set: Word, name: Sym) -> Word {
        let msg = Msg::new("dynamic attribute '").bytes(&self.quoted_name(name)).text("' already defined at ");
        let place = match self.attr_place(self.origin_of(set), name) {
            Some(at) => self.place_text(at),
            None => NO_PLACE.into(),
        };
        self.fail_here(Class::Eval, msg.bytes(&place))
    }

    /// `name` comes from `check_dynamic`.
    pub(crate) fn add_dynamic(&mut self, set: Word, name: Word, cell: Word) -> Word {
        let one = self.single(word_sym(name), cell, 0);
        self.update(set, one)
    }

    /// Runs `WVAR` at `pc`.
    #[inline(never)]
    pub(crate) unsafe fn find_in_withs(&mut self, pc: *const u32, fp: *mut u32) -> (Found, Word) {
        unsafe {
            let (count, name) = (*pc >> 8, *pc.add(1));
            for i in 0..count {
                let place = place_of_local(&self.code, *pc.add(2 + i as usize), fp);
                let Some(set) = self.heap.done(*place) else { return (Found::Unforced, *place) };
                if !self.is_set(set) {
                    self.fail_type("a set", set);
                    self.trace("while evaluating the first subexpression of a with expression", None);
                    return (Found::Nothing, ERR);
                }
                if let Some(cell) = self.get(set, name) {
                    return (Found::Cell, cell);
                }
            }
            let msg = Msg::new("undefined variable '").bytes(self.syms.text(name)).text("'");
            (Found::Nothing, self.fail_here(Class::Undefined, msg))
        }
    }

    // Values.

    /// The descriptors that need no thunk but are not in `build`.
    #[inline(never)]
    pub(crate) unsafe fn build_ready(&mut self, descriptor: u32, fp: *mut u32) -> Word {
        unsafe {
            let payload = descriptor >> 3;
            let (word, items, first, n) = match descriptor & 7 {
                desc::READY_SET => {
                    let lit = self.code.lits.get(payload);
                    let object = self.alloc_set(lit.shape, lit.n as usize, lit.origin);
                    (word_of(object), object.add(SLOTS), lit.desc, lit.n)
                }
                desc::READY_LIST => {
                    let n = self.code.descs.get(payload);
                    let (word, items) = self.heap.new_list(n as usize);
                    (word, items, payload + 1, n)
                }
                _ => return *place_of_local(&self.code, descriptor, fp),
            };
            for i in 0..n {
                let part = self.code.descs.get(first + i);
                *items.add(i as usize) = match part & 7 {
                    desc::LOCAL => *place_of_local(&self.code, part, fp),
                    desc::CONST => self.code.consts.get(part >> 3),
                    _ => self.build_ready(part, fp),
                };
            }
            word
        }
    }

    /// Runs `OVERRIDE`.
    pub(crate) unsafe fn override_names(&mut self, literal: LitId, overrides: Word, fp: *mut u32) -> Word {
        if !self.is_set(overrides) {
            self.fail_type("a set", overrides);
            self.trace("while evaluating the `__overrides` attribute", None);
            return ERR;
        }
        let lit = self.code.lits.get(literal);
        let mut entries = Vec::with_capacity(lit.n as usize);
        for i in 0..lit.n {
            let name = self.shapes.names(lit.shape)[i as usize];
            let place = unsafe { place_of_local(&self.code, self.code.descs.get(lit.desc + i), fp) };
            if let Some(cell) = self.get(overrides, name) {
                unsafe { *place = cell };
            }
            entries.push((name, unsafe { *place }));
        }
        let set = self.set_from(&entries, lit.origin);
        self.update(set, overrides)
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::{eval, eval_deep};

    const TOO_MANY: &str = "error: stack overflow; max-call-depth exceeded";

    #[test]
    fn calls() {
        for (expression, expected) in [
            (
                "let f = a: b: c: [ a b c ]; g = f 1; h = g 2; in [ (h 3) (h 4) (f 5 6 7) ]",
                "[ [ 1 2 3 ] [ 1 2 4 ] [ 5 6 7 ] ]",
            ),
            ("(a: { b, c ? a + b }: d: [ a b c d ]) 1 { b = 2; } 4", "[ 1 2 3 4 ]"),
            ("let s = { __functor = self: x: y: self.n + x * y; n = 1; }; in [ (s 2 3) (s 2 4) ]", "[ 7 9 ]"),
            ("{ __functor = self: x: { __functor = s: y: [ x y ]; }; } 1 2", "[ 1 2 ]"),
            ("{ __functor = { __functor = a: b: c: [ (b ? k) c ]; }; k = 1; } 2", "[ true 2 ]"),
            ("map (builtins.sub 10) [ 1 2 ]", "[ 9 8 ]"),
            ("builtins.foldl' (a: b: c: a (b + c)) (x: x) [ 1 2 ] 3", "6"),
            ("1 2", "error: attempt to call something which is not a function but an integer: 1"),
            ("{ __functor = 1; } 2", "error: attempt to call something which is not a function but an integer: 1"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }

    #[test]
    fn failures_that_are_caught() {
        for (expression, expected) in [
            (
                "let x = throw \"a\"; r = builtins.tryEval x; in [ r.success r.value (builtins.tryEval x).success ]",
                "[ false false false ]",
            ),
            ("let x = throw \"a\"; in if (builtins.tryEval x).success then 1 else x", "error: a"),
            ("(builtins.tryEval (assert false; 1)).success", "false"),
            ("builtins.tryEval (1 + \"a\")", "error: cannot add a string to an integer"),
            ("builtins.tryEval (abort \"a\")", "error: evaluation aborted with the following error message: 'a'"),
            ("(builtins.tryEval (builtins.addErrorContext (abort \"text\") (throw \"a\"))).success", "false"),
            ("let x = x; in builtins.tryEval x", "error: infinite recursion encountered"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }

    /// The numbers are those of Nix, or at most two more.
    #[test]
    fn depth_of_calls() {
        for (expression, expected) in [
            ("let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 9999", "9999"),
            ("let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 10001", TOO_MANY),
            ("let f = n: x: f n x; in f 1 2", TOO_MANY),
            ("{ __functor = x: x; } 2", TOO_MANY),
            ("{ __functor = self: x: self x; } 2", TOO_MANY),
            ("let f = n: builtins.head [ (f (n + 1)) ]; in f 0", TOO_MANY),
            ("let f = n: builtins.foldl' (a: b: f b) 0 [ n ]; in f 0", TOO_MANY),
            ("let f = n: \"${{ __toString = _: f n; }}\"; in f 0", TOO_MANY),
            ("let f = n: [ (f n) ]; in f 0 == f 0", TOO_MANY),
        ] {
            assert_eq!(eval_deep(expression), expected, "{expression}");
        }
    }

    /// A chain of thunks has no limit but the memory of the control stack.
    #[test]
    fn a_long_chain_of_thunks() {
        let chain = |end: &str| {
            format!("builtins.foldl' (a: i: {{ v = a.v + 1; }}) {{ v = {end}; }} (builtins.genList (i: i) 200000)")
        };
        assert_eq!(eval_deep(&format!("({}).v", chain("0"))), "200000");
        assert_eq!(eval_deep(&format!("({}).v", chain("throw \"a\""))), "error: a");
        assert_eq!(eval_deep(&format!("(builtins.tryEval ({}).v).success", chain("throw \"a\""))), "false");
    }
}
