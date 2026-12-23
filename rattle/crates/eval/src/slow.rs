//! The rare work of the loop in `run.rs`: unusual calls and returns, set patterns, errors, and selections without a cache.

use crate::builtins::{BUILTINS, Last};
use crate::code::{self, Code, cache, desc};
use crate::error::{Class, Failed, Msg, Place};
use crate::heap::{SLOTS, at, read_pair, state, word_of, write_pair};
use crate::run::{Args, Found, Next, Record, Regs, args_at, outer_frame, record};
use crate::sym;
use crate::table::{NumberMap, pair};
use crate::vm::Vm;
use crate::word::*;

/// `max-call-depth` of Nix.
pub(crate) const MAX_CALLS: usize = 10_000;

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

impl Vm {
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
                    self.fail_forced(state, second);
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
    fn fail_forced(&mut self, state: u32, number: u32) {
        if state == state::FAILED {
            self.error.repeat(number);
        } else {
            self.fail(Class::Recursion, "infinite recursion encountered");
        }
    }

    /// Gives the value in `acc` to the record on top.
    unsafe fn finish_record(&mut self, regs: &mut Regs) -> Next {
        unsafe {
            regs.cs = regs.cs.sub(1);
            let top = *regs.cs;
            crate::count!(self.heap.counts.records[if is_thunk(top.kind) { 7 } else { (top.kind & 0xFF) as usize }]);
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
                    self.call_builtin(regs, builtin.f, args, args.add(builtin.arity as usize))
                }
                record::MORE => {
                    regs.count = top.kind >> 8;
                    regs.sp = regs.sp.add(regs.count as usize);
                    Next::Apply
                }
                record::PATTERN => self.bind_pattern(regs, top.pc, top.fp),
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
    unsafe fn call_builtin(
        &mut self,
        regs: &mut Regs,
        f: fn(&mut Vm, Args) -> Word,
        args: *mut u32,
        end: *mut u32,
    ) -> Next {
        self.machine.sp = end;
        self.machine.cs = regs.cs;
        regs.acc = f(self, args_at(args));
        if regs.acc == ERR { Next::Fail } else { Next::Force }
    }

    /// Applies `acc` to the `count` words below `sp`. The record on top gets the result.
    unsafe fn apply(&mut self, regs: &mut Regs) -> Next {
        unsafe {
            if let Some(value) = self.heap.done(regs.acc) {
                regs.acc = value;
            } else {
                let args = regs.sp.sub(regs.count as usize);
                self.push_record(regs, record::MORE | regs.count << 8, 0, 0, args);
                self.return_next(regs);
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
                self.insert_args(regs, &[function]);
                regs.acc = functor;
                return Next::Apply;
            }
            self.fail_call(function);
            Next::Fail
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
                self.return_next(regs);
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
            self.return_next(regs);
            match builtin.last {
                Last::Cell => return self.call_builtin(regs, builtin.f, args, regs.sp),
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
                return Err(self.fail_unexpected(name, function));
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

    fn function_text(&self, function: Word) -> Msg {
        let name = self.heap.lambda(function).and_then(|(body, _)| self.code.name_of(body));
        match name {
            Some(name) => Msg::new("function '").bytes(self.syms.text(name)).text("'"),
            None => Msg::new("function 'anonymous lambda'"),
        }
    }

    #[cold]
    fn fail_argument(&mut self, argument: Word, _function: Word) {
        self.fail_type("a set", argument);
    }

    #[cold]
    fn fail_missing(&mut self, name: Sym, function: Word) -> Failed {
        let msg = self.function_text(function).text(" called without required argument '");
        self.failed(Class::MissingArg, msg.bytes(self.syms.text(name)).text("'"))
    }

    #[cold]
    fn fail_unexpected(&mut self, name: Sym, function: Word) -> Failed {
        let msg = self.function_text(function).text(" called with unexpected argument '");
        self.failed(Class::Type, msg.bytes(self.syms.text(name)).text("'"))
    }

    #[cold]
    fn fail_call(&mut self, value: Word) {
        let msg = Msg::new("attempt to call something which is not a function but ");
        let msg = msg.bytes(&self.describe(value));
        self.fail(Class::Type, msg);
    }

    // Failures.

    /// Removes records until one of them can go on.
    #[cold]
    #[inline(never)]
    unsafe fn unwind(&mut self, regs: &mut Regs) -> Next {
        unsafe {
            self.error.set_place(Place::Code(regs.pc.addr() as u32));
            loop {
                regs.cs = regs.cs.sub(1);
                let top = *regs.cs;
                regs.sp = std::ptr::without_provenance_mut(top.sp as usize);
                if is_thunk(top.kind) {
                    write_pair(at(top.kind), state::FAILED, self.error.keep());
                    continue;
                }
                match top.kind {
                    record::NATIVE => {
                        regs.acc = ERR;
                        regs.pc = std::ptr::null();
                        return Next::Run;
                    }
                    record::TRY if self.error.current.class.is_caught() => {
                        regs.acc = self.try_result(false, FALSE);
                        return Next::Return;
                    }
                    record::CONTEXT => {
                        self.machine.sp = regs.sp;
                        self.machine.cs = regs.cs;
                        self.add_context(top.pc);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Adds the text of `addErrorContext` to the error. If the text itself fails, that error stays.
    fn add_context(&mut self, text: Word) {
        let error = self.error.current.clone();
        let (mut bytes, mut context) = (Vec::new(), 0);
        let value = self.force(text);
        let how = crate::ops::Coerce { more: false, copy: false, canon: true };
        if value != ERR && self.coerce(value, how, &mut bytes, &mut context).is_ok() {
            self.error.current = error;
            self.trace(bytes, None);
        }
    }

    /// Counts the calls that are active. False if there are too many.
    #[cold]
    #[inline(never)]
    pub(crate) fn check_depth(&mut self, cs: *mut Record) -> bool {
        let first = self.machine.first_record;
        let records = unsafe { std::slice::from_raw_parts(first, cs.offset_from_unsigned(first)) };
        let calls = records.iter().filter(|top| matches!(top.kind, record::RETURN | record::NATIVE)).count();
        if calls > MAX_CALLS {
            self.fail(Class::Recursion, "stack overflow; max-call-depth exceeded");
            return false;
        }
        // Each call adds at least one record, so nothing can be missed until then.
        self.machine.limit = unsafe { cs.add(MAX_CALLS + 1 - calls) };
        true
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn fail_assert(&mut self, _number: u32, _fp: *mut u32) {
        // STAND-IN (team D): the message has the text of the condition, and for `a == b` the difference of both.
        self.fail(Class::Assert, "assertion failed");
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
            return self.fail_type("a set", set);
        }
        let found = self.find_in(set, name, cache_index, false);
        if found == ERR {
            let Failed = self.missing_attribute(name);
        }
        found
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
            return self.fail_type("a set", set);
        }
        self.get(set, name).unwrap_or_else(|| {
            let Failed = self.missing_attribute(name);
            ERR
        })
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
        if is_symbol(name) {
            return Ok(word_sym(name));
        }
        self.need_name(name)
    }

    /// For `ADYN`: `NULL` for a null name, or `ERR` if the name cannot be added.
    #[inline(never)]
    pub(crate) fn check_dynamic(&mut self, set: Word, name: Word) -> Word {
        if name == NULL {
            return NULL;
        }
        let Ok(name) = self.dynamic_name(name) else { return ERR };
        if self.get(set, name).is_some() {
            return self.fail_defined(set, name);
        }
        sym_word(name)
    }

    #[cold]
    fn fail_defined(&mut self, set: Word, name: Sym) -> Word {
        let first = self.attr_place(self.origin_of(set), name);
        let msg = Msg::new("dynamic attribute '").bytes(self.syms.text(name)).text("' already defined at ");
        self.fail(Class::Eval, msg.bytes(&self.show_pos(first)))
    }

    /// `name` comes from `check_dynamic`.
    pub(crate) fn add_dynamic(&mut self, set: Word, name: Word, cell: Word, origin: OriginId) -> Word {
        let one = self.single(word_sym(name), cell, origin);
        self.update(set, one)
    }

    /// Runs `WVAR` at `pc`.
    #[inline(never)]
    pub(crate) unsafe fn find_in_withs(&mut self, pc: *const u32, fp: *mut u32) -> (Found, Word) {
        unsafe {
            let (count, name) = (*pc >> 8, *pc.add(1));
            for i in 0..count {
                let place = self.place_of_local(*pc.add(2 + i as usize), fp);
                let Some(set) = self.heap.done(*place) else { return (Found::Unforced, *place) };
                if !self.is_set(set) {
                    self.fail_type("a set", set);
                    return (Found::Nothing, ERR);
                }
                if let Some(cell) = self.get(set, name) {
                    return (Found::Cell, cell);
                }
            }
            let msg = Msg::new("undefined variable '").bytes(self.syms.text(name)).text("'");
            (Found::Nothing, self.fail(Class::Undefined, msg))
        }
    }

    unsafe fn place_of_local(&self, descriptor: u32, fp: *mut u32) -> *mut u32 {
        let payload = descriptor >> 3;
        let (slot, depth) = if descriptor & 7 == desc::WIDE_LOCAL {
            (self.code.descs.get(payload), self.code.descs.get(payload + 1))
        } else {
            (payload & 0xFFFF, payload >> 16)
        };
        unsafe { outer_frame(fp, depth).add(SLOTS + slot as usize) }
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
                _ => return *self.place_of_local(descriptor, fp),
            };
            for i in 0..n {
                let part = self.code.descs.get(first + i);
                *items.add(i as usize) = match part & 7 {
                    desc::LOCAL => *self.place_of_local(part, fp),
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
            return self.fail_type("a set", overrides);
        }
        let lit = self.code.lits.get(literal);
        let mut entries = Vec::with_capacity(lit.n as usize);
        for i in 0..lit.n {
            let name = self.shapes.names(lit.shape)[i as usize];
            let place = unsafe { self.place_of_local(self.code.descs.get(lit.desc + i), fp) };
            if let Some(cell) = self.get(overrides, name) {
                unsafe { *place = cell };
            }
            entries.push((name, unsafe { *place }));
        }
        let set = self.set_from(&entries, lit.origin);
        self.update(set, overrides)
    }
}
