//! The rare work of the loop in `run.rs`: unusual calls and returns, set patterns, errors, and selections without a cache.

use crate::builtins::{BUILTINS, Last};
use crate::code::desc::Desc;
use crate::code::{self, Code, Together, cache, desc, op};
use crate::ctx::Union;
use crate::details::{Copied, Waiting, end_of, end_of_waiting};
use crate::error::{CALL_SITE, Class, Failed, Msg, Place, Step, Trace, calling_builtin, similar_names};
use crate::heap::{SLOTS, at, both, copy_few_up, read_pair, read_shared, state, word_of, write_pair};
use crate::par;
use crate::run::{Found, IN_BUILTIN, Next, Record, Regs, args_at, outer_frame, record};
use crate::set::NewName;
use crate::source::SELECTING;
use crate::sym;
use crate::sys::opaque;
use crate::table::{NumberMap, pair};
use crate::vm::Vm;
use crate::word::*;

/// In a plan: the name takes its default, which is this constant.
const CONSTANT: u32 = 1 << 31;

/// The words of an open set before its new names. See `Vm::add_dynamic`.
const OPEN_NAMES: usize = 2;

const SELECTED_NAME: &str = "while evaluating an attribute name";
const CALLING_FUNCTOR: &str = "while calling a functor (an attribute set with a '__functor' attribute)";
const BAD_CONTEXT: &str =
    "while evaluating the error message passed to builtins.addErrorContext, another error occurred: ";

/// A failure of the loop without its message. The message can evaluate a part of a value, and the loop has to save its stacks before.
#[derive(Clone, Copy)]
enum Unsaid {
    Condition(Word),
    NoSet(Word),
    NoList(Word),
    Selection(Word),
    Overrides(Word),
    /// The function, the cell of the argument or `HOLE`, and the argument.
    Argument([Word; 3]),
    /// The cell of the set, and the address of its descriptor.
    With(Word, u32),
}

/// The fields of `Vm` for this module.
pub(crate) struct SlowState {
    unsaid: Option<Unsaid>,
    /// By form and shape: the number of a plan.
    plan_of: NumberMap,
    /// For each name of the pattern: its slot in the argument, `CONSTANT | index`, or `NONE` for any other default.
    plans: Vec<Box<[u32]>>,
    pub(crate) copied: Vec<Copied>,
}

impl SlowState {
    /// `plans` is a power of two.
    pub fn new(plans: usize) -> SlowState {
        SlowState { unsaid: None, plan_of: NumberMap::new(plans), plans: Vec::new(), copied: Vec::new() }
    }

    /// About the memory of all plans.
    pub(crate) fn bytes_made(&self) -> usize {
        const EACH: usize = 96;
        self.plans.len() * EACH
    }

    /// Forgets all plans, because many shapes are gone.
    pub(crate) fn forget_plans(&mut self) {
        (self.plan_of, self.plans) = (NumberMap::new(1 << 8), Vec::new());
    }

    pub fn bytes(&self) -> usize {
        let plans = self.plans.iter().map(|plan| plan.len() * 4 + size_of::<Box<[u32]>>());
        self.plan_of.bytes() + plans.sum::<usize>()
    }
}

/// The frame of an operation that failed or waits. The records above it are gone, but nothing ran since then.
#[derive(Clone, Copy)]
pub(crate) struct ActiveFrame(*mut u32);

impl ActiveFrame {
    /// The frame that is `count` frames up.
    pub fn outer(self, count: u32) -> ActiveFrame {
        ActiveFrame(unsafe { outer_frame(self.0, count) })
    }
    /// The cell of a local, from its descriptor.
    pub fn local(self, code: &Code, descriptor: u32) -> Word {
        unsafe { *place_of_local(code, descriptor, self.0) }
    }
}

unsafe fn place_of_local(code: &Code, descriptor: u32, fp: *mut u32) -> *mut u32 {
    let (slot, depth) = match desc::read(descriptor) {
        Desc::Local { slot, depth } => (slot, depth),
        Desc::WideLocal(index) => (code.descs.get(index), code.descs.get(index + 1)),
        _ => unreachable!("a descriptor of a local"),
    };
    unsafe { outer_frame(fp, depth).add(SLOTS + slot as usize) }
}

impl Vm {
    /// `Value::determinePos` of Nix for a cell that is a call and did not run yet.
    pub fn place_of_call(&mut self, cell: Word) -> Place {
        if !is_thunk(cell) {
            return Place::Unknown;
        }
        let (state, function) = unsafe { read_shared::<true>(at(cell)) };
        if state & 3 != state::APPLY {
            return Place::Unknown;
        }
        if self.is_early_at_start(function) {
            return Place::Early;
        }
        let function = self.heap.done(function);
        function.map_or(Place::Unknown, |function| self.place_of_value(function))
    }

    /// Goes on from a state that `run` does not handle, up to the next operation. If the `pc` of the result is null, `run`
    /// must return `acc`.
    #[inline(always)]
    pub(crate) unsafe fn transfer(&mut self, mut regs: Regs) -> Regs {
        crate::count!(self.heap.counts.steps[regs.next as usize]);
        regs.next = match regs.next {
            Next::Apply => unsafe { self.apply(&mut regs) },
            Next::Fail => unsafe { self.unwind(&mut regs) },
            Next::Collect => unsafe { self.collect_in_code(&mut regs) },
            next => next,
        };
        regs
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

    /// A thunk that has failed, or one that needs its own value. `pc` and `fp` tell what waits for it.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn fail_forced(&mut self, thunk: Word, (sp, cs): (*mut u32, *mut Record), pc: u32, fp: Word) {
        let (state, number) = unsafe { read_shared::<true>(at(thunk)) };
        if state == state::FAILED {
            self.error.repeat(number);
        } else {
            self.fail_here(Class::Recursion, "infinite recursion encountered");
            self.error.cycle = thunk;
            if let Some(used) = self.with_that_waits(thunk, pc, fp) {
                self.error.current.at = Place::Used(used);
            }
            let caller = unsafe { *cs.sub(1) };
            if pc == Code::RETURN && caller.kind == record::PATTERN {
                let (body, _) = self.heap.lambda(caller.pc).expect("a function");
                self.error.current.at = Place::Function(body);
            }
        }
        (self.machine.sp, self.machine.cs) = (sp, cs);
        unsafe { (*cs).pc = Code::RETURN };
        let top = self.records().len() - 1;
        let top = self.kind_at(top);
        if state == state::FAILED && (self.is_second_pass() || !par::is_on()) {
            self.look_for_first_failure(thunk);
        }
        // Nix gives only this error the place where it needs the value again.
        let has_place = self.error.current.class != Class::Recursion;
        if has_place || !is_thunk(top) || !self.is_extra_step(top, pc) {
            self.add_waiting(pc, fp, None);
        }
    }

    /// The address of the descriptor, if a `WVAR` at `pc` waits for this set.
    fn with_that_waits(&self, thunk: Word, pc: u32, fp: Word) -> Option<u32> {
        let word = self.code.word(pc);
        if word & 0xFF != op::WVAR {
            return None;
        }
        let mut sets = (0..word >> 8).map(|i| pc + 8 + 4 * i);
        sets.find(|&set| ActiveFrame(at(fp)).local(&self.code, self.code.word(set)) == thunk)
    }

    /// Adds the step for what goes on at `pc` when it has its value. A return gives the value to the next record, which is
    /// what waits then. `thunk` is the body of what it waited for, if this is known.
    #[cold]
    #[inline(never)]
    pub(crate) fn add_waiting(&mut self, pc: u32, fp: Word, thunk: Option<BodyId>) {
        let pc = pc & !IN_BUILTIN;
        if pc != Code::RETURN && self.needs_details() {
            let end = end_of_waiting(&self.code, pc);
            let frame = ActiveFrame(at(fp));
            let is_caught = self.is_caught();
            self.add_details(end, frame, Waiting::For(thunk), is_caught);
        }
        self.add_caller(pc);
    }

    /// The arguments of the call operation at `pc`.
    pub(crate) fn args_again(&mut self, pc: u32, frame: ActiveFrame) -> Vec<Word> {
        let frame = unsafe { self.in_heap::<true>(frame.0) };
        let count = self.code.word(pc) >> 8;
        (1..=count).map(|i| unsafe { self.build::<true>(self.code.word(pc + 4 * i), frame) }.0).collect()
    }

    /// Adds the step for the call of a builtin.
    fn add_caller(&mut self, pc: u32) {
        if pc != Code::RETURN {
            self.error.add(Step::Before(pc));
        }
    }

    /// Whether nobody sees the current error, because a `tryEval` will catch it.
    pub(crate) fn is_caught(&mut self) -> bool {
        if let Some(is_caught) = self.error.is_caught {
            return is_caught;
        }
        let is_caught = self.error.current.class.is_caught() && self.has_try();
        self.error.is_caught = Some(is_caught);
        is_caught
    }

    /// With several threads, the second pass makes the details of an error. A caught one has no second pass, and its details can
    /// print something.
    fn needs_details(&mut self) -> bool {
        !self.has_second_pass() || self.par.is_caught_context || self.is_caught()
    }

    /// The result can be a cell. It is forced, and `pc` runs then.
    #[inline(always)]
    unsafe fn call_builtin(&mut self, regs: &mut Regs, number: u32, args: *mut u32) -> Next {
        unsafe {
            let builtin = &BUILTINS[number as usize];
            self.machine.sp = args.add(builtin.arity as usize);
            self.machine.cs = regs.cs;
            self.note_active(regs.cs);
            (*regs.cs).pc = Code::RETURN;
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
            let function = regs.acc;
            if is_thunk(function) {
                // Another thread can finish it after the check in `run`.
                if let Some(value) = self.heap.settled(function) {
                    regs.acc = value;
                    return Next::Apply;
                }
                let args = regs.sp.sub(regs.count as usize);
                self.push_record(regs, record::MORE | regs.count << 8, 0, 0, args);
                return Next::Force;
            }
            if is_builtin(function) {
                return self.apply_builtin(regs, function - FIRST_BUILTIN);
            }
            if self.is_set(function)
                && let Some(functor) = self.get(function, sym::FUNCTOR)
            {
                return self.apply_functor(regs, function, functor);
            }
            (self.machine.sp, self.machine.cs) = (regs.sp, regs.cs);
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
            if regs.cs >= self.machine.limit.get() && !self.check_depth(regs.cs) {
                return Next::Fail;
            }
            let args = regs.sp.sub(regs.count as usize);
            std::ptr::copy(args, args.add(1), regs.count as usize);
            *args = set;
            regs.sp = regs.sp.add(1);
            regs.count += 1;
            regs.acc = functor;
            Next::Apply
        }
    }

    /// Puts the arguments of a partial application before the `count` words at `args`. The result is its function.
    #[inline(never)]
    pub(crate) unsafe fn insert_held(&self, partial: Word, args: *mut u32, count: u32) -> Word {
        let (function, held) = self.heap.as_partial(partial).expect("a partial application");
        unsafe {
            copy_few_up(args, args.add(held.len()), count);
            copy_few_up(held.as_ptr(), args, held.len() as u32);
        }
        function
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
                self.push_record(regs, record::MORE | rest << 8, regs.acc, 0, args.add(arity as usize));
            }
            Some(args)
        }
    }

    unsafe fn apply_builtin(&mut self, regs: &mut Regs, number: u32) -> Next {
        unsafe {
            let builtin = &BUILTINS[number as usize];
            let arity = builtin.arity as usize;
            let Some(mut args) = self.take_args(regs, arity as u32) else { return Next::Run };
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
                Last::Try => {
                    let given = self.par.team.given();
                    self.push_record(regs, record::TRY, last, given, regs.sp);
                }
                Last::Context => self.push_record(regs, record::CONTEXT, *args, 0, regs.sp),
            }
            regs.acc = last;
            Next::Force
        }
    }

    // Set patterns.

    /// The frame of a function with a set pattern, or null. `cell` is the cell of the argument or `HOLE`.
    #[inline(never)]
    pub(crate) unsafe fn bind_pattern(&mut self, function: Word, cell: Word, argument: Word, sp: *mut u32) -> *mut u32 {
        unsafe {
            let (header, outer) = read_pair(at(function));
            let body = self.code.body(header >> 8);
            if !self.is_set(argument) {
                self.slow.unsaid = Some(Unsaid::Argument([function, cell, argument]));
                return std::ptr::null_mut();
            }
            let (frame, _) = self.new_frame::<true>(body.header, body.in_heap != 0, sp);
            write_pair(frame, body.header, outer);
            *frame.add(SLOTS) = if cell == HOLE { argument } else { cell };
            let names = frame.add(SLOTS + 1);
            let result = if self.is_partial_overlay(argument, body.form) {
                self.bind_each(argument, body.form, function, names)
            } else {
                self.bind_by_plan(argument, body.form, function, names)
            };
            match result {
                Ok(false) => frame,
                Ok(true) => self.bind_defaults(body.form, frame),
                Err(_) => std::ptr::null_mut(),
            }
        }
    }

    /// Whether it is better to read one name at a time than to merge all names of an overlay.
    fn is_partial_overlay(&self, argument: Word, form: u32) -> bool {
        self.heap.kind(argument) == Some(Kind::Overlay) && self.code.form(form).ellipsis
    }

    /// Fills the slots. A slot without a value gets `HOLE`. True if there is one.
    unsafe fn bind_each(&mut self, set: Word, form: u32, function: Word, to: *mut u32) -> Result<bool, Failed> {
        let mut has_defaults = false;
        let pattern = self.code.form(form);
        for (i, (&name, &default)) in pattern.names.iter().zip(pattern.defaults).enumerate() {
            let word = match self.get(set, name) {
                Some(word) => word,
                None if default == NONE => {
                    let shape = self.shape_of(set);
                    return Err(self.fail_missing(form, shape, function));
                }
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
            let plan = &self.slow.plans[plan as usize];
            let mut left = plan.len() as u32;
            while left != 0 {
                // LLVM would unroll this loop, but most functions have few names.
                left = opaque(left).wrapping_sub(1);
                let i = left as usize;
                let slot = *plan.get_unchecked(i);
                *to.add(i) = if slot < CONSTANT {
                    *slots.add(slot as usize)
                } else if slot == NONE {
                    has_defaults = true;
                    HOLE
                } else {
                    *self.code.consts.entry_at((slot - CONSTANT) as usize)
                };
            }
            Ok(has_defaults)
        }
    }

    #[cold]
    #[inline(never)]
    fn make_pattern_plan(&mut self, form: u32, shape: ShapeId, function: Word) -> Result<u32, Failed> {
        let pattern = self.code.form(form);
        let mut plan = Vec::with_capacity(pattern.names.len());
        for (&name, &default) in pattern.names.iter().zip(pattern.defaults) {
            let slot = self.shapes.find(shape, name).unwrap_or(NONE);
            if slot == NONE && default == NONE {
                return Err(self.fail_missing(form, shape, function));
            }
            plan.push(match desc::read(default) {
                Desc::Constant(index) if slot == NONE => CONSTANT | index,
                _ => slot,
            });
        }
        if !pattern.ellipsis {
            let unexpected = self.shapes.names(shape).iter().any(|name| pattern.names.binary_search(name).is_err());
            if unexpected {
                return Err(self.fail_unexpected(form, shape, function));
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
            for (i, &default) in self.code.form(form).defaults.iter().enumerate() {
                if *frame.add(SLOTS + 1 + i) != HOLE {
                    continue;
                }
                let (word, new) = self.build::<true>(default, frame);
                frame = new;
                *frame.add(SLOTS + 1 + i) = word;
            }
            frame
        }
    }

    /// An error about the argument of a function with a set pattern.
    fn fail_names(&mut self, class: Class, function: Word, problem: &str, name: Sym) -> Failed {
        let (body, _) = self.heap.lambda(function).expect("a function");
        let called = self.function_name(body).map_or(&b"anonymous lambda"[..], |name| self.syms.text(name));
        let msg = Msg::new("function '").bytes(called).text("' called ").text(problem);
        self.fail(class, msg.text(" argument '").bytes(&self.quoted_name(name)).text("'"));
        self.error.set_place(Place::Function(body));
        self.trace_at(CALL_SITE, Place::Caller);
        Failed
    }

    #[cold]
    fn fail_argument(&mut self, argument: Word, is_copy: bool, function: Word) {
        let (body, _) = self.heap.lambda(function).expect("a function");
        if is_copy {
            self.fail_type("a set", argument);
        } else {
            self.fail_cell_type("a set", argument);
        }
        self.trace_at("while evaluating the value passed for the lambda argument", Place::Function(body));
        self.trace_at(CALL_SITE, Place::PlacedCaller);
    }

    #[cold]
    fn fail_missing(&mut self, form: u32, shape: ShapeId, function: Word) -> Failed {
        let pattern = self.code.form(form);
        let needed = pattern.names.iter().zip(pattern.defaults).filter(|entry| *entry.1 == NONE);
        let missing = needed.map(|entry| *entry.0).filter(|&name| self.shapes.find(shape, name).is_none());
        let missing: Vec<Sym> = missing.collect();
        let name = self.first_made(&missing).expect("a name");
        self.fail_names(Class::Type, function, "without required", name)
    }

    #[cold]
    fn fail_unexpected(&mut self, form: u32, shape: ShapeId, function: Word) -> Failed {
        let known = self.code.form(form).names;
        let names = self.shapes.names(shape).iter().copied();
        let unexpected: Vec<Sym> = names.filter(|name| known.binary_search(name).is_err()).collect();
        let name = self.first_made(&unexpected).expect("a name");
        let failed = self.fail_names(Class::Type, function, "with unexpected", name);
        let names = known.iter().map(|&name| self.syms.text(name));
        self.error.current.similar = similar_names(self.syms.text(name), names);
        failed
    }

    #[cold]
    fn fail_call(&mut self, value: Word) {
        let msg = Msg::new("attempt to call something which is not a function but ");
        let msg = self.describe(msg, value);
        self.fail_here(Class::Type, msg);
    }

    /// `value` is a condition but no Boolean.
    #[cold]
    #[inline(never)]
    pub(crate) fn fail_condition(&mut self, value: Word) {
        self.slow.unsaid = Some(Unsaid::Condition(value));
    }

    /// The operand of an operation is no set.
    #[cold]
    #[inline(never)]
    pub(crate) fn fail_set(&mut self, value: Word) {
        self.slow.unsaid = Some(Unsaid::NoSet(value));
    }

    /// The operand of `++` is no list.
    #[cold]
    #[inline(never)]
    pub(crate) fn fail_list(&mut self, value: Word) {
        self.slow.unsaid = Some(Unsaid::NoList(value));
    }

    /// Makes the message of the failure, if it has none.
    fn complete_failure(&mut self) {
        match self.slow.unsaid.take() {
            None => {}
            Some(Unsaid::Condition(value)) => {
                self.fail_type("a Boolean", value);
                self.error.set_place(Place::Caller);
            }
            Some(Unsaid::NoSet(value)) => _ = self.fail_type("a set", value),
            Some(Unsaid::NoList(value)) => {
                self.fail_type("a list", value);
                self.trace_at("while evaluating one of the elements to concatenate", Place::Caller);
            }
            Some(Unsaid::Overrides(value)) => {
                self.fail_type("a set", value);
                self.trace("while evaluating the `__overrides` attribute", None);
            }
            Some(Unsaid::Selection(value)) => {
                self.fail_type("a set", value);
                self.trace_at(SELECTING, Place::Caller);
            }
            Some(Unsaid::Argument([function, cell, argument])) => {
                self.fail_argument(if cell == HOLE { argument } else { cell }, cell == HOLE, function);
            }
            Some(Unsaid::With(cell, used)) => {
                self.fail_cell_type("a set", cell);
                let text = "while evaluating the first subexpression of a with expression";
                self.trace_at(text, Place::Used(used));
            }
        }
    }

    // Failures.

    /// Removes records until one of them can go on.
    #[cold]
    #[inline(never)]
    unsafe fn unwind(&mut self, regs: &mut Regs) -> Next {
        unsafe {
            (self.machine.sp, self.machine.cs) = (regs.sp, regs.cs);
            self.note_active(regs.cs);
            (*regs.cs).pc = Code::RETURN;
            self.complete_failure();
            let operator = self.depth.failed.take();
            let pc = operator.unwrap_or(regs.pc.addr() as u32);
            if pc != Code::RETURN && self.needs_details() {
                let is_caught = self.is_caught();
                self.add_details(end_of(&self.code, pc), ActiveFrame(regs.fp), Waiting::Not, is_caught);
                self.error.add(operator.map_or(Step::At(pc), Step::Call));
            }
            loop {
                regs.cs = regs.cs.sub(1);
                if (*regs.cs).kind == record::MARK {
                    (*regs.cs).kind = self.remove_mark();
                }
                let top = *regs.cs;
                if matches!(top.kind & 0xFF, record::TRY | record::CONTEXT) && !is_thunk(top.kind) {
                    self.error.forget_caller();
                }
                regs.sp = top.stack();
                (self.machine.sp, self.machine.cs) = (regs.sp, regs.cs);
                self.note_active(regs.cs);
                if top.kind & 0xFF != record::NATIVE {
                    (*regs.cs).pc = Code::RETURN;
                }
                if is_thunk(top.kind) {
                    if self.is_helper() {
                        self.close_height(regs.cs);
                    }
                    if !self.has_second_pass() {
                        self.explain_thunk(top.kind);
                    }
                    let has_passed = self.error.current.class.is_passing() && !self.has_second_pass();
                    let body = if par::is_on() && !has_passed {
                        self.fail_shared(top.kind, top.pc)
                    } else {
                        self.fail_thunk(top.kind, top.pc)
                    };
                    self.add_waiting(top.pc, top.fp, body);
                    continue;
                }
                match top.kind & 0xFF {
                    record::NATIVE => {
                        self.error.add(Step::Native);
                        regs.acc = ERR;
                        regs.pc = std::ptr::null();
                        return Next::Run;
                    }
                    record::RETURN => self.add_waiting(top.pc, top.fp, None),
                    record::BUILTIN => {
                        if let Some(text) = self.error.library_text()
                            && BUILTINS[(top.kind >> 8) as usize].name == "__toJSON"
                        {
                            self.fail_json_library(&text);
                        }
                        self.error.add(Step::Argument(top.kind >> 8));
                        self.add_waiting(top.pc, top.fp, None);
                    }
                    record::MORE if top.pc != 0 => self.add_builtin_result(top.pc - FIRST_BUILTIN),
                    record::PATTERN => self.trace_at(CALL_SITE, Place::PlacedCaller),
                    record::TRY if self.error.current.class.is_caught() && self.may_catch() => {
                        self.par.team.drop_tasks(top.fp);
                        regs.acc = self.try_result(false, FALSE);
                        self.return_next(regs);
                        return Next::Run;
                    }
                    record::TRY => self.trace_at(calling_builtin("tryEval"), Place::Caller),
                    record::CONTEXT if self.is_helper() => self.par.has_skipped = true,
                    record::CONTEXT => {
                        self.add_context(top.pc);
                    }
                    record::FUNCTOR => {
                        let at = self.attr_place(self.origin_of(top.pc), sym::FUNCTOR);
                        self.error.add(Step::Attribute(at));
                        self.trace_at(CALLING_FUNCTOR, Place::Caller);
                    }
                    _ => {}
                }
            }
        }
    }

    /// A number for the code that waits for a thunk inside of the nearest `tryEval`: it makes the lines around the error.
    fn place_in_try(&mut self, waits: u32) -> u64 {
        const MOST: usize = 16;
        let outer = self.records().iter().rev().take_while(|record| record.kind != record::TRY).take(MOST);
        std::iter::once(waits)
            .chain(outer.map(|record| record.pc))
            .fold(1, |sum, pc| (sum ^ pc as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    /// A `tryEval` that the first pass has finished does not run in the second one. So an error that it caught has other steps
    /// now, or none.
    fn look_for_first_failure(&mut self, thunk: Word) {
        if !self.is_caught() && self.par.team.was_caught(thunk) {
            self.note_order();
        }
    }

    /// Adds what Nix says about a thunk that fails now.
    fn explain_thunk(&mut self, thunk: Word) {
        self.look_for_first_failure(thunk);
        if self.error.cycle == thunk {
            self.add_note(Msg::default().shown("entering the infinite recursion"), Place::Unknown);
        }
        // See `add_details`.
        if self.is_caught() && !self.options.show_trace {
            return;
        }
        if let Some((function, args)) = self.heap.busy_call(thunk)
            && let Some(function) = self.heap.done(function)
        {
            self.add_result(function, &args);
        }
        if let Some(body) = self.heap.busy_body(thunk)
            && let Some(file) = self.file_of(thunk, self.code.body(body).pc)
        {
            self.trace(Msg::new("while evaluating the file '").bytes(file).text("':"), None);
        }
    }

    /// Writes the current error to a thunk that runs. The result is the body that failed. `waits` = the `pc` that waits for it.
    unsafe fn fail_thunk(&mut self, thunk: Word, waits: u32) -> Option<BodyId> {
        if self.is_second_pass() && self.is_caught() {
            let place = self.place_in_try(waits);
            self.par.team.catch_again(thunk, place);
        }
        let body = self.heap.busy_body(thunk);
        let state = unsafe { *at(thunk) };
        if self.error.current.class.is_passing() && par::is_busy(state) {
            unsafe { *at(thunk) = par::unclaimed(state) };
        } else {
            unsafe { write_pair(at(thunk), state::FAILED, self.error.keep()) };
        }
        body
    }

    /// Writes the current error to a thunk that this thread runs, or gives the thunk back. The result is the body that failed.
    /// `waits` = the `pc` that waits for it.
    unsafe fn fail_shared(&mut self, thunk: Word, waits: u32) -> Option<BodyId> {
        let state = unsafe { par::read(at(thunk)) };
        let waiting = if par::is_busy(state) { par::unclaimed(state) } else { state };
        if self.is_caught() {
            let place = self.place_in_try(waits);
            self.par.team.note_caught(thunk, place);
        }
        if self.is_helper() {
            self.release_own(thunk);
        } else {
            let failed = both(state::FAILED, self.error.keep());
            let before = unsafe { par::swap_both(at(thunk), failed) };
            self.note_failure(thunk, before);
        }
        (waiting & 3 == state::CODE).then_some(waiting >> 2)
    }

    /// The value of the code of a thunk. The frame lies in the heap or below `machine.sp`.
    pub(crate) fn evaluated_in(&mut self, body: BodyId, frame: ActiveFrame) -> Result<Word, Failed> {
        let frame = word_of(unsafe { self.in_heap::<true>(frame.0) });
        let thunk = self.heap.thunk(body, frame);
        self.forced(thunk)
    }

    /// The error of an `assert`. `fp` is its frame, which lies in the heap or below `machine.sp`.
    #[cold]
    pub(crate) unsafe fn fail_assert(&mut self, number: u32, fp: *mut u32) {
        let frame = word_of(unsafe { self.in_heap::<true>(fp) });
        self.explain_assert(number, frame);
    }

    /// Adds a line that Nix always prints.
    fn add_note(&mut self, msg: impl Into<Msg>, at: Place) {
        self.error.add_trace(Trace { msg: msg.into(), at, always: true });
    }

    /// Adds the text of `addErrorContext` to the error.
    fn add_context(&mut self, text: Word) {
        // The first pass leaves out the texts of the names before this context. See `needs_details`.
        let is_caught = self.is_caught();
        let are_new = self.has_second_pass() && !is_caught;
        let was_caught = self.par.is_caught_context;
        self.par.is_caught_context |= is_caught;
        let waiting = self.error.set_aside();
        let (mut bytes, mut contexts) = (Vec::new(), Union::default());
        let how = crate::ops::Coerce { more: false, copy: false, canon: true };
        // Nix goes on after an error in a file that this text imports. A helper finds the error too late for that: then the
        // evaluation starts again and checks each file at its import.
        let result = self.with_new_texts(are_new, |vm| vm.coerce(text, how, &mut bytes, &mut contexts));
        let (note, at) = match result {
            Ok(()) => (Msg::from(bytes), Place::Unknown),
            Err(Failed) => {
                let at = self.place_of_error().map_or(Place::Unknown, Place::Source);
                (Msg::new(BAD_CONTEXT).plain(&self.text_of_error()), at)
            }
        };
        self.par.is_caught_context = was_caught;
        self.error.resume(waiting);
        self.add_note(note, at);
    }

    /// Whether one more level of a native function is possible.
    #[cold]
    #[inline(never)]
    pub(crate) fn may_nest(&mut self) -> bool {
        let active = self.calls_of_native();
        self.excess(active + 1) == 0
    }

    /// False if there are too many calls.
    #[cold]
    #[inline(never)]
    pub(crate) fn check_depth(&mut self, cs: *mut Record) -> bool {
        self.machine.cs = cs;
        let excess = self.excess(0);
        if excess == 0 {
            if self.is_helper() {
                self.note_top(cs);
            }
            if self.machine.is_pulled {
                let top = self.records().len() - 1;
                self.mark(top);
            }
            return true;
        }
        self.fail_calls();
        self.error.current.at = Place::Caller;
        let last = unsafe { &mut *cs.sub(1) };
        if last.kind == record::RETURN {
            // The call does not start, so its record must give no line.
            let pc = std::mem::replace(&mut last.pc, 0);
            last.kind = record::MORE;
            self.note_failed(pc, excess - 1);
        }
        false
    }

    /// As `check_depth`, for the operator at `pc`.
    #[cold]
    #[inline(never)]
    pub(crate) fn check_operator(&mut self, cs: *mut Record, pc: u32) -> bool {
        self.machine.cs = cs;
        let operators = self.operators_around(pc);
        let excess = self.excess(operators);
        if excess > 0 {
            self.fail_calls();
            self.note_failed(pc, excess);
        }
        excess == 0
    }

    /// Where native code runs. See `IN_BUILTIN`.
    pub(crate) fn native_place(&self) -> u32 {
        unsafe { (*self.machine.cs).pc }
    }

    /// The control stack up to `machine.cs`.
    pub(crate) fn records(&mut self) -> &mut [Record] {
        let first = self.machine.first_record;
        unsafe { std::slice::from_raw_parts_mut(first, self.machine.cs.offset_from_unsigned(first)) }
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
        self.slow.unsaid = Some(Unsaid::Selection(value));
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
        let slot = self.shapes.find_again(shape, name);
        if slot.is_some() || keep_absent {
            unsafe { self.set_cache::<true>(cache_index, cache(shape, slot.unwrap_or(NONE))) };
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
            self.ranks.note(word_sym(name));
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

    /// For `ADYN`: `NULL` for a null name, or `ERR` if the name cannot be added. `set` is what the `ADYN` before gave.
    #[inline(never)]
    pub(crate) fn check_dynamic(&mut self, set: Word, name: Word) -> Word {
        if name == NULL {
            return NULL;
        }
        let Ok(name) = self.used_name(name, "while evaluating the name of a dynamic attribute", Place::Caller) else {
            return ERR;
        };
        let is_open = self.heap.is_kind(set, Kind::List);
        let first = if is_open { self.heap.item(set, 0) } else { set };
        if self.get(first, name).is_some() {
            return self.fail_defined(self.origin_of(first), name);
        }
        let other = if is_open { self.new_names(set).find(|other| other.name == name) } else { None };
        if let Some(other) = other {
            return self.fail_defined(other.origin, name);
        }
        sym_word(name)
    }

    #[cold]
    fn fail_defined(&mut self, origin: OriginId, name: Sym) -> Word {
        let first = self.attr_place(origin, name);
        let msg = Msg::new("dynamic attribute '").bytes(&self.quoted_name(name)).text("' already defined at ");
        self.fail_here(Class::Eval, msg.bytes(&self.show_pos(first)))
    }

    /// `name` comes from `check_dynamic`. In a program with many names, each part of the names of a set would need more memory than
    /// Nix needs for the whole set. So before the last name, the result can be an open set, which only the next `ADYN` sees. It is a
    /// list of the set, the number of the new names, and three words for each of them.
    pub(crate) fn add_dynamic(
        &mut self,
        set: Word,
        name: Word,
        cell: Word,
        origin: OriginId,
        together: Together,
    ) -> Word {
        let name = word_sym(name);
        if self.origins.may_be_function(origin) {
            self.name_dynamic_function(cell, name);
        }
        let is_open = self.heap.is_kind(set, Kind::List);
        if !is_open && self.has_few_plans() {
            let one = self.single(name, cell, origin);
            return self.update(set, one);
        }
        if !is_open && together.is_last() {
            return self.with_names(set, &mut [NewName { name, cell, origin }]);
        }
        let open = if is_open {
            set
        } else {
            let places = OPEN_NAMES + 3 * (together.count - together.index);
            self.heap.list_of(places, |_, i| if i == 0 { set } else { FIRST_INT })
        };
        let used = small_int(self.heap.item(open, 1)) as usize;
        let [origin, count] = [origin as usize, used + 1].map(|n| small_int_word(n as i64).expect("24 bits"));
        for (i, word) in [sym_word(name), cell, origin].into_iter().enumerate() {
            self.heap.set_item(open, OPEN_NAMES + 3 * used + i, word);
        }
        self.heap.set_item(open, 1, count);
        if together.is_last() { self.close_set(open) } else { open }
    }

    /// The same for a null name.
    pub(crate) fn add_no_name(&mut self, set: Word, together: Together) -> Word {
        match self.heap.is_kind(set, Kind::List) {
            true if together.is_last() => self.close_set(set),
            // Nix makes it for the names of the literal.
            false if set == EMPTY_SET => self.new_empty_set(),
            _ => set,
        }
    }

    fn close_set(&mut self, open: Word) -> Word {
        let mut names: Vec<NewName> = self.new_names(open).collect();
        self.with_names(self.heap.item(open, 0), &mut names)
    }

    fn new_names(&self, open: Word) -> impl Iterator<Item = NewName> {
        let items = self.heap.items(open).expect("an open set");
        let (names, _) = items[OPEN_NAMES..].as_chunks::<3>();
        let new = |&[name, cell, origin]: &[Word; 3]| NewName {
            name: word_sym(name),
            cell,
            origin: small_int(origin) as OriginId,
        };
        names[..small_int(items[1]) as usize].iter().map(new)
    }

    /// Runs `WVAR` at `pc`.
    #[inline(never)]
    pub(crate) unsafe fn find_in_withs(&mut self, pc: *const u32, fp: *mut u32) -> (Found, Word) {
        unsafe {
            let (count, name) = (*pc >> 8, *pc.add(1));
            for i in 0..count {
                let place = place_of_local(&self.code, *pc.add(2 + i as usize), fp);
                let set = match self.heap.settled(*place) {
                    Some(set) => set,
                    // The loop of one thread has not saved its stacks, so `force` would start at an old place.
                    None if !par::is_on() || self.heap.done(*place).is_none() => return (Found::Unforced, *place),
                    None => self.force(*place),
                };
                if set == ERR {
                    return (Found::Nothing, ERR);
                }
                if !self.is_set(set) {
                    self.slow.unsaid = Some(Unsaid::With(*place, pc.addr() as u32 + 8 + 4 * i));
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

    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn wide_local(&self, descriptor: u32, fp: *mut u32) -> Word {
        unsafe { *place_of_local(&self.code, descriptor, fp) }
    }

    /// Runs `OVERRIDE`.
    pub(crate) unsafe fn override_names(&mut self, literal: LitId, overrides: Word, fp: *mut u32) -> Word {
        if !self.is_set(overrides) {
            self.slow.unsaid = Some(Unsaid::Overrides(overrides));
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
    use crate::testing::{eval, eval_deep, vm};
    use crate::word::small_int_word;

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

    /// The numbers are those of Nix.
    #[test]
    fn depth_of_calls() {
        for (expression, expected) in [
            ("let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 9999", "9999"),
            ("let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 10000", TOO_MANY),
            ("let f = n: if n == 0 then 0 else 1 - f (n - 1); in f 4999", "1"),
            ("let f = n: if n == 0 then 0 else 1 - f (n - 1); in f 5000", TOO_MANY),
            ("let f = n: if n == 0 then 0 else builtins.head [ (f (n - 1)) ]; in f 4999", "0"),
            ("let f = n: if n == 0 then 0 else builtins.head [ (f (n - 1)) ]; in f 5000", TOO_MANY),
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

    #[test]
    fn a_small_limit_of_calls() {
        let (_lock, mut vm) = vm();
        vm.set_max_calls(50);
        for (depth, is_fine) in [(49, true), (50, false), (49, true), (5000, false), (1, true)] {
            for body in ["if n < 1 then 0 else 1 + f (n - 1)", "if n < 1 then 0 else f (n - 1)"] {
                let value = vm.eval_text(format!("let f = n: {body}; in f {}", depth - 1).as_bytes(), b"/");
                assert_eq!(vm.forced(value).is_ok(), is_fine, "{depth} {body}");
            }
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

    /// In a loop, each literal can have names that no other one has. If each name made its own shape and its own plan, such a program
    /// would need more memory than in Nix.
    #[test]
    fn new_names_of_a_literal_make_one_shape() {
        const COUNT: usize = if cfg!(miri) { 20 } else { 20_000 };
        const LITERALS: [(&str, usize); 3] = [
            (r#"{ "a${toString i}" = i; "b${toString i}" = i; "c${toString i}" = i; "d${toString i}" = i; }"#, 1),
            (r#"{ x = i; "a${toString i}" = i; ${null} = i; "b${toString i}" = i; "c${toString i}" = i; }"#, 1),
            // The right side has a shape, too.
            (r#"{ y = 1; z = 2; } // { "a${toString i}" = i; "b${toString i}" = i; }"#, 2),
        ];
        for (literal, shapes) in LITERALS {
            let (_lock, mut vm) = vm();
            let sum = "builtins.foldl' (n: i: n + builtins.length (builtins.attrNames";
            let text = format!("{sum} ({literal}))) 0 (builtins.genList (i: i) {COUNT})");
            let value = vm.eval_text(text.as_bytes(), b"/");
            assert_eq!(vm.forced(value).ok(), small_int_word(4 * COUNT as i64), "{literal}");
            // The first ones have a plan at once, because it is quick if they come again. It needs up to three shapes.
            let few = if cfg!(miri) { 4 * COUNT } else { COUNT / 2 };
            let made = (vm.shapes.len(), vm.shapes.plan_count());
            assert!(made.0 <= shapes * COUNT + 3 * few && made.1 <= few, "{literal}: {made:?}");
        }
    }
}
