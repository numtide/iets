//! What Nix does with values: comparison, arithmetic, text of a value, deep evaluation.

use crate::ahead::{Pace, SMALL};
use crate::code::desc::{self, Desc};
use crate::code::{length_of, op, part};
use crate::collect::{Caller, Held, Seen};
use crate::ctx::Union;
use crate::equal::Sides;
use crate::error::{Class, Failed, INTERRUPTED, Msg, Place, Step, TOO_MANY_CALLS};
use crate::escape::write_integer;
use crate::heap::Recipe;
use crate::internal::plain_path;
use crate::lanes_text::append;
use crate::lex::{Lexer, class, is_class};
use crate::par::How;
use crate::parse::canonical_path;
use crate::print::{fixed_float, write_name};
use crate::safe_point;
use crate::sym;
use crate::table::Spare;
use crate::vm::Vm;
use crate::word::*;

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct OpsState {
    /// The literals that `known_eq` has evaluated, and what these cells were before.
    evaluated: Vec<(Word, Recipe)>,
    /// `known_eq` also reads values that Nix perhaps does not have now.
    peeks: bool,
    /// The comparisons that run now, if they left out equal literals.
    pub(crate) running: Vec<Comparison>,
    /// The bytes of a file that `nar_hash` reads.
    pub(crate) buffer: Vec<u8>,
    /// For the words of a new list, and for the names and cells of a new set.
    pub(crate) words: Spare<Word>,
    pub(crate) pairs: Spare<(Sym, Word)>,
}

/// A comparison of two sets with the same names.
pub(crate) struct Comparison {
    a: Word,
    b: Word,
    shape: ShapeId,
    /// The slots with equal literals. Nix evaluates each one before it comes to a later name.
    literals: Vec<u32>,
    /// The slot that is compared now.
    at: u32,
    /// The last slot whose earlier literals are evaluated, so that the next printer need not look for them again.
    settled: u32,
}

impl Held for Comparison {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        add(&raw mut self.a);
        add(&raw mut self.b);
    }
}

/// How deep a comparison looks for values that are there already. It is a limit for the work that is done twice.
const KNOWN_LEVELS: u32 = 3;
/// The same if there is no other way to know the result.
const MOST_LEVELS: u32 = 30;
/// So many parts of a value are looked at to know whether all of it is done.
const MOST_PARTS: u32 = 100_000;

/// The options of `coerceToString` in N/eval.cc.
#[derive(Clone, Copy, Debug)]
pub struct Coerce {
    /// Take numbers, Booleans, null and lists, too.
    pub more: bool,
    /// Copy a path to the store and take the store path.
    pub copy: bool,
    /// Every path value is canonical here, so this changes nothing.
    pub canon: bool,
}

impl Coerce {
    /// A string, a path as it is, or a set that stands for one of them.
    pub const PLAIN: Coerce = Coerce { more: false, copy: false, canon: true };
    pub const COPY: Coerce = Coerce { more: false, copy: true, canon: true };
    /// `toString`
    pub const MORE: Coerce = Coerce { more: true, copy: false, canon: true };
    /// An attribute of a derivation.
    pub const ENV: Coerce = Coerce { more: true, copy: true, canon: true };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arith {
    Add,
    Sub,
    Mul,
    Div,
}

/// What `peeled` found.
#[derive(Clone, Copy)]
pub struct Peeled {
    pub value: Word,
    /// It is the value of an attribute.
    pub is_inner: bool,
    /// `__toString` was called.
    pub called: bool,
    /// The attribute that gave the value.
    pub at: Place,
}

/// The line that Nix adds to the error for a value that has no text.
#[derive(Clone, Copy)]
pub(crate) struct Line {
    pub text: &'static str,
    pub at: Place,
    /// The cell of the value, or 0 for a copy.
    pub cell: Word,
    /// For the outermost list.
    pub caller: Caller,
}

impl Line {
    /// For a value of a caller that has only words that the safe points know.
    pub fn of_value(caller: Caller, text: &'static str) -> Line {
        Line { text, at: Place::Unknown, cell: 0, caller }
    }

    /// The line for what `peeled` found.
    fn of(self, found: Peeled) -> Line {
        let cell = match (found.called, found.is_inner) {
            (true, _) => 0,
            (false, false) => self.cell,
            (false, true) => found.value,
        };
        Line { cell, ..self }
    }
}

/// What `deep` has done.
struct Deep {
    caller: Caller,
    /// The sets and lists that have a part that is not done, from the outermost one.
    open: Vec<Word>,
    seen: Seen,
    /// The helpers have evaluated everything that is left in the current set.
    is_settled: bool,
}

impl Deep {
    fn current(&self) -> Word {
        *self.open.last().expect("a set or a list")
    }

    /// The current set or list, before its next part.
    fn next(&mut self, vm: &mut Vm) -> Result<Word, Failed> {
        safe_point!(vm, self.caller, [], [self.open, self.seen]);
        Ok(self.current())
    }
}

/// What Nix says about an operand that is not a number.
fn operand_text(op: Arith, which: &str, any_float: bool) -> String {
    let (operand, operation) = match op {
        Arith::Add => ("argument ", "addition"),
        Arith::Sub => ("argument ", "subtraction"),
        Arith::Mul if any_float && which == "first" => ("", "multiplication"),
        Arith::Mul => ("argument ", "multiplication"),
        Arith::Div => ("operand ", "division"),
    };
    format!("while evaluating the {which} {operand}of the {operation}")
}

/// Whether a value can be a set, a list or a function: `{`, `[` or `x:`. It may be something else, too.
fn starts_as_literal(text: &[u8]) -> bool {
    let is_function = || {
        let name = Lexer::new(text, 0).word_end(0);
        is_class(text[0], class::START) && text[name..].trim_ascii_start().starts_with(b":")
    };
    matches!(text[0], b'{' | b'[') || is_function()
}

impl OpsState {
    #[cfg(debug_assertions)]
    pub(crate) fn words_before_fence(&self) -> impl Iterator<Item = Word> {
        let of_running = self.running.iter().flat_map(|comparison| [comparison.a, comparison.b]);
        self.evaluated.iter().map(|&(cell, _)| cell).chain(of_running)
    }
}

impl Vm {
    /// Runs a native function that can call itself. Too many levels are an error, as they are for Nix. This does not ask if a helper
    /// has to end, because then each call would cost the main thread more. So a function that goes through a value asks.
    #[inline(always)]
    pub fn nested<T>(&mut self, f: impl FnOnce(&mut Vm) -> Result<T, Failed>) -> Result<T, Failed> {
        self.nested_at(Place::Unknown, f)
    }

    #[inline(always)]
    pub(crate) fn nested_at<T>(
        &mut self,
        at: Place,
        f: impl FnOnce(&mut Vm) -> Result<T, Failed>,
    ) -> Result<T, Failed> {
        self.start_call(at)?;
        let result = f(self);
        self.end_call();
        result
    }

    /// As `nested`, for something that is a part of a call for Nix.
    pub(crate) fn recursive<T>(&mut self, f: impl FnOnce(&mut Vm) -> Result<T, Failed>) -> Result<T, Failed> {
        if self.machine.native_depth >= self.machine.most_native {
            return Err(self.too_deep(Place::Unknown));
        }
        self.machine.native_depth += 1;
        let result = f(self);
        self.machine.native_depth -= 1;
        result
    }

    /// Whether `start_call` is sure to say yes.
    #[inline(always)]
    pub(crate) fn has_room_for_call(&self) -> bool {
        self.machine.cs < self.machine.limit.get() && self.machine.native_depth < self.machine.most_native
    }

    /// The start of a native call. After it, there must be an `end_call`.
    #[inline(always)]
    pub(crate) fn start_call(&mut self, at: Place) -> Result<(), Failed> {
        let is_near = self.machine.cs >= self.machine.limit.get();
        if is_near && !self.may_nest() || self.machine.native_depth >= self.machine.most_native {
            return Err(self.too_deep(at));
        }
        self.machine.limit.set(self.machine.limit.get().wrapping_sub(1));
        self.machine.native_depth += 1;
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn end_call(&mut self) {
        self.machine.native_depth -= 1;
        self.machine.limit.set(self.machine.limit.get().wrapping_add(1));
    }

    /// Always `ERR`: there is one call too many, or the host wants the end.
    #[cold]
    pub(crate) fn fail_calls(&mut self) -> Word {
        if native::host::was_stopped() {
            return self.fail(Class::Interrupted, INTERRUPTED);
        }
        self.note_deep_error();
        self.fail(Class::Recursion, TOO_MANY_CALLS)
    }

    #[cold]
    fn too_deep(&mut self, at: Place) -> Failed {
        self.fail_calls();
        self.error.current.at = at;
        Failed
    }

    /// There are too many calls for the call of a native function.
    #[cold]
    #[inline(never)]
    pub(crate) fn fail_native_call(&mut self) -> Word {
        self.fail_calls();
        self.error.current.at = Place::Caller;
        self.error.add(Step::Native);
        ERR
    }

    /// `force` for a function that returns a `Result`.
    #[inline(always)]
    pub fn forced(&mut self, cell: Word) -> Result<Word, Failed> {
        let value = self.force(cell);
        if value == ERR { Err(Failed) } else { Ok(value) }
    }

    /// `call` for a function that returns a `Result`.
    #[inline(always)]
    pub fn called(&mut self, f: Word, args: &[Word]) -> Result<Word, Failed> {
        match self.call(f, args) {
            ERR => Err(Failed),
            value => Ok(value),
        }
    }

    /// As `called`. For `caller` and `held`, see `ready`.
    pub(crate) fn called_by(
        &mut self,
        caller: Caller,
        f: Word,
        args: &[Word],
        held: &mut [&mut dyn Held],
    ) -> Result<Word, Failed> {
        self.opened_by(caller, held, |vm| vm.called(f, args))
    }

    /// `called`, with the place of the call.
    pub fn called_at(&mut self, f: Word, args: &[Word], at: Place) -> Result<Word, Failed> {
        self.called(f, args).inspect_err(|_| self.error.set_step(Step::Applied(at)))
    }

    // Comparison.

    /// `a == b` for two values.
    pub fn value_eq(&mut self, a: Word, b: Word) -> Result<bool, Failed> {
        if !is_obj(a) && !is_obj(b) {
            // Symbols, small integers and constants have one word each.
            return Ok(a == b && !is_builtin(a));
        }
        self.nested(|vm| vm.objects_eq(a, b, Caller::Any))
    }

    /// All words of the caller are wrong after this, if it has a safe point. The same is true for the functions below.
    #[inline(never)]
    pub(crate) fn objects_eq(&mut self, a: Word, b: Word, caller: Caller) -> Result<bool, Failed> {
        if self.heap.is_list(a) && self.heap.is_list(b) {
            return self.with_sides(a, b, caller, Vm::lists_eq);
        }
        if self.is_set(a) && self.is_set(b) {
            return self.with_sides(a, b, caller, Vm::sets_eq);
        }
        Ok(self.objects_eq_simply(a, b))
    }

    /// For values that are not both lists or both sets.
    fn objects_eq_simply(&self, a: Word, b: Word) -> bool {
        if self.heap.is_string(a) {
            return self.heap.is_string(b) && self.text_of(a) == self.text_of(b);
        }
        if let (Some(x), Some(y)) = (self.heap.as_int(a), self.heap.as_int(b)) {
            return x == y;
        }
        if let (Some(x), Some(y)) = (self.heap.as_number(a), self.heap.as_number(b)) {
            return x == y;
        }
        self.heap.as_path(a).is_some() && self.heap.as_path(a) == self.heap.as_path(b)
    }

    /// `==` for two elements. Here the same cell is equal to itself, also with a function or a NaN in it.
    pub fn cell_eq(&mut self, x: Word, y: Word) -> Result<bool, Failed> {
        self.cell_eq_for(x, y, Caller::Any)
    }

    pub(crate) fn cell_eq_for(&mut self, x: Word, y: Word, caller: Caller) -> Result<bool, Failed> {
        self.nested(|vm| {
            vm.go_on_ahead()?;
            let mut y = y;
            let mut x = vm.ready(caller, x, &mut [&mut y])?;
            y = vm.ready(caller, y, &mut [&mut x])?;
            let (a, b) = (vm.forced(x)?, vm.forced(y)?);
            if x == y {
                return Ok(true);
            }
            if a == b && vm.heap.keeps_cell(a) {
                return vm.value_eq_itself(a, x, y, caller);
            }
            if is_obj(a) || is_obj(b) { vm.objects_eq(a, b, caller) } else { Ok(a == b && !is_builtin(a)) }
        })
    }

    /// `==` for two cells with the same value.
    #[cold]
    #[inline(never)]
    fn value_eq_itself(&mut self, value: Word, x: Word, y: Word, caller: Caller) -> Result<bool, Failed> {
        if self.knows_order() && self.is_one_cell(x, y) {
            return Ok(true);
        }
        if self.knows_order() || !self.can_be_one_cell(x, y) {
            return self.objects_eq(value, value, caller);
        }
        // If they are one cell for Nix, it does not look at the value.
        let is_equal = match self.is_helper() {
            true => self.guess(|vm| vm.objects_eq(value, value, Caller::Any))?,
            false => self.is_equal_ahead(value),
        };
        self.note_mixed();
        if !is_equal {
            self.need_order()?;
        }
        Ok(is_equal)
    }

    /// Whether a value is equal to itself, as far as the main thread can know this without the order of Nix.
    fn is_equal_ahead(&mut self, value: Word) -> bool {
        self.ops.peeks = true;
        // Not `known_eq`: for that, the same word is the same cell, and then also a function is equal to itself.
        let known = if self.heap.is_list(value) {
            self.known_lists_eq(value, value, MOST_LEVELS)
        } else if self.is_set(value) {
            self.known_sets_eq(value, value, MOST_LEVELS)
        } else {
            Some(self.objects_eq_simply(value, value))
        };
        self.ops.peeks = false;
        if let Some(is_equal) = known {
            return is_equal;
        }
        let equal = self.thunk_ahead("aheadIsLikeItself", &[value]);
        // Nix perhaps does not need it, as if there was a cell that is `false`.
        self.settle(&[equal, FALSE]);
        self.heap.done(equal) == Some(TRUE)
    }

    pub(crate) fn lists_eq(&mut self, mut sides: Sides) -> Result<bool, Failed> {
        let n = self.length(sides.a);
        if n != self.length(sides.b) {
            return Ok(false);
        }
        for i in 0..n {
            sides = self.next_sides(sides);
            if !self.cell_eq_for(self.heap.item(sides.a, i), self.heap.item(sides.b, i), sides.caller())? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn sets_eq(&mut self, mut sides: Sides) -> Result<bool, Failed> {
        let Sides { a, b, .. } = sides;
        if self.is_derivation(a)?
            && self.is_derivation(b)?
            && let (Some(x), Some(y)) = (self.get_known(a, sym::OUT_PATH), self.get_known(b, sym::OUT_PATH))
        {
            return self.cell_eq_for(x, y, sides.caller());
        }
        let (left, right) = (self.shape_of(a), self.shape_of(b));
        if left == right {
            return self.slots_eq(sides, left);
        }
        if self.set_size(a) != self.set_size(b)
            || self.is_known_to_differ(a, b, KNOWN_LEVELS) && self.ops.evaluated.is_empty()
        {
            return Ok(false);
        }
        self.restore_literals();
        if !self.knows_order() {
            let size = self.set_size(a);
            self.ask_names(size)?;
            let mut names = self.shapes.names(left).to_vec();
            names.extend(self.shapes.names(right).iter().filter(|&&name| self.shapes.find(left, name).is_none()));
            let (first, others) = self.sure_order(&names);
            let pair = |vm: &mut Vm, sides: Sides, i: usize| {
                let x = vm.get(sides.a, names[i])?;
                Some([x, vm.get(sides.b, names[i])?])
            };
            for i in first {
                sides = self.next_sides(sides);
                match pair(self, sides, i) {
                    Some([x, y]) if self.cell_eq_for(x, y, sides.caller())? => {}
                    _ => return Ok(false),
                }
            }
            sides = self.next_sides(sides);
            let pairs = others.into_iter().filter_map(|i| pair(self, sides, i)).collect();
            return self.pairs_eq(pairs, false, sides.caller());
        }
        let mut left_order = self.in_order(self.shapes.names(left).to_vec());
        let mut right_order = self.in_order(self.shapes.names(right).to_vec());
        while let (Some(i), Some(j)) = (self.next_made(&mut left_order), self.next_made(&mut right_order)) {
            // Nix forces the values before the first name that is different.
            if self.shapes.names(left)[i as usize] != self.shapes.names(right)[j as usize] {
                return Ok(false);
            }
            sides = self.next_sides(sides);
            let (x, y) = (self.slot(sides.a, i), self.slot(sides.b, j));
            if !self.cell_eq_for(x, y, sides.caller())? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// For two sets with as many names, but not the same ones: whether no value can fail before Nix finds that.
    fn is_known_to_differ(&mut self, a: Word, b: Word, levels: u32) -> bool {
        let shape = self.shape_of(a);
        (0..self.shapes.size(shape)).all(|i| {
            let (name, x) = (self.shapes.names(shape)[i as usize], self.slot(a, i));
            self.get(b, name).is_none_or(|y| self.known_eq(x, y, levels).is_some())
        })
    }

    /// The comparison of two sets with the same names. The order counts only if more than one step can fail or can end it.
    fn slots_eq(&mut self, mut sides: Sides, shape: ShapeId) -> Result<bool, Failed> {
        self.ask_names(self.shapes.size(shape))?;
        let Sides { a, b, .. } = sides;
        // The slots that do not surely have equal values, and those that have equal literals.
        let (mut slots, mut literals, mut are_open) = (Vec::new(), Vec::new(), false);
        let (left, right) = (self.cells(a), self.cells(b));
        for i in 0..self.shapes.size(shape) {
            let (x, y) = (left.at(i), right.at(i));
            if x == y && x >= FIRST_IMMEDIATE {
                continue;
            }
            let before = self.ops.evaluated.len();
            let known = self.known_eq(x, y, KNOWN_LEVELS);
            are_open |= known.is_none();
            if known != Some(true) {
                slots.push(i);
                if !self.ops.evaluated.is_empty() && self.knows_order_of(shape) {
                    self.restore_literals();
                    slots.append(&mut literals);
                    slots.extend(i + 1..self.shapes.size(shape));
                    return self.slots_eq_in_order(sides, shape, &slots, false);
                }
            } else if self.ops.evaluated.len() != before {
                literals.push(i);
            }
        }
        if !are_open && (slots.is_empty() || self.ops.evaluated.is_empty()) {
            self.ops.evaluated.clear();
            return Ok(slots.is_empty());
        }
        self.restore_literals();
        if !self.knows_order() {
            let names: Vec<Sym> = slots.iter().map(|&i| self.shapes.names(shape)[i as usize]).collect();
            let (first, others) = self.sure_order(&names);
            let pair = |vm: &mut Vm, sides: Sides, i: usize| [sides.a, sides.b].map(|set| vm.slot(set, slots[i]));
            for i in first {
                sides = self.next_sides(sides);
                let [x, y] = pair(self, sides, i);
                if !self.cell_eq_for(x, y, sides.caller())? {
                    return Ok(false);
                }
            }
            sides = self.next_sides(sides);
            let pairs = others.into_iter().map(|i| pair(self, sides, i)).collect();
            return self.pairs_eq(pairs, true, sides.caller());
        }
        if literals.is_empty() {
            return self.slots_eq_in_order(sides, shape, &slots, false);
        }
        self.ops.running.push(Comparison { a, b, shape, literals, at: NONE, settled: NONE });
        let result = self.slots_eq_in_order(sides, shape, &slots, true);
        let mut comparison = self.ops.running.pop().expect("this comparison");
        let Comparison { a, b, .. } = comparison;
        if result == Ok(true) {
            for &i in &comparison.literals {
                let (x, y) = (self.slot(a, i), self.slot(b, i));
                self.cell_eq(x, y)?;
            }
            return result;
        }
        let waiting = result.is_err().then(|| self.error.set_aside());
        self.evaluate_literals(&mut comparison);
        if let Some(waiting) = waiting {
            self.error.resume(waiting);
        }
        result
    }

    fn slots_eq_in_order(
        &mut self,
        mut sides: Sides,
        shape: ShapeId,
        slots: &[u32],
        is_noted: bool,
    ) -> Result<bool, Failed> {
        let names: Vec<Sym> = slots.iter().map(|&i| self.shapes.names(shape)[i as usize]).collect();
        let mut order = self.in_order(names);
        while let Some(next) = self.next_made(&mut order) {
            let i = slots[next as usize];
            if is_noted {
                self.ops.running.last_mut().expect("this comparison").at = i;
            }
            sides = self.next_sides(sides);
            let (x, y) = (self.slot(sides.a, i), self.slot(sides.b, i));
            if !self.cell_eq_for(x, y, sides.caller())? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether all these pairs are equal, for two sets of the same names if `equal`. The order of Nix is not known. Nix ends at the
    /// first pair that differs, so `false` is right only if none of the others fails.
    fn pairs_eq(&mut self, pairs: Vec<[Word; 2]>, equal: bool, caller: Caller) -> Result<bool, Failed> {
        if self.is_helper() && pairs.len() + !equal as usize > 1 {
            return self.guess(|vm| {
                let mut all = equal;
                for [x, y] in pairs {
                    all &= vm.cell_eq(x, y)?;
                }
                Ok(all)
            });
        }
        let mut cells = Vec::with_capacity(pairs.len() + 1);
        for &[x, y] in &pairs {
            cells.push(match self.peek_eq(x, y) {
                Some(true) => TRUE,
                Some(false) => FALSE,
                None => self.thunk_ahead("aheadIsEqual", &[x, y]),
            });
        }
        if equal && cells.iter().all(|&cell| cell == TRUE) {
            // Nothing can fail, and the next comparison knows the values.
            for [x, y] in pairs {
                self.cell_eq(x, y)?;
            }
            return Ok(true);
        }
        if !equal {
            cells.push(FALSE);
        }
        let open = self.settle(&cells);
        let differs = cells.iter().any(|&cell| self.is_false(cell));
        match open.places[..] {
            [] if differs => {
                self.note_mixed();
                if cells.iter().all(|&cell| self.fits_here(cell)) {
                    return Ok(false);
                }
            }
            [only] if !differs => {
                let [x, y] = pairs[only];
                return Ok(self.are_forced(&cells)? && self.cell_eq_for(x, y, caller)?);
            }
            [] => return self.are_forced(&cells),
            [first, ..] if open.throw && !differs => {
                let [x, y] = pairs[first];
                // Nobody sees which error it is.
                if self.cell_eq_for(x, y, caller).is_err() && self.is_caught() {
                    return Err(Failed);
                }
            }
            _ => {}
        }
        self.need_order()?;
        Err(Failed)
    }

    /// Forces the cells that are done. So this thread uses all that they needed.
    fn are_forced(&mut self, cells: &[Word]) -> Result<bool, Failed> {
        for &cell in cells {
            if self.heap.done(cell).is_some() {
                self.forced(cell)?;
            }
        }
        Ok(true)
    }

    /// Evaluates the literals that Nix has evaluated when it comes to the slot `at`. They are equal, so nothing can fail.
    #[cold]
    fn evaluate_literals(&mut self, comparison: &mut Comparison) {
        let &mut Comparison { a, b, shape, at, settled, .. } = comparison;
        if at == settled {
            return;
        }
        if !self.knows_order() {
            self.note_mixed();
        }
        let slots: Vec<u32> = comparison.literals.iter().copied().chain([at]).collect();
        let names: Vec<Sym> = slots.iter().map(|&i| self.shapes.names(shape)[i as usize]).collect();
        let mut order = self.in_order(names);
        while let Some(next) = self.next_made(&mut order) {
            let i = slots[next as usize];
            if i == at {
                comparison.settled = at;
                return;
            }
            let (x, y) = (self.slot(a, i), self.slot(b, i));
            let _ = self.cell_eq(x, y);
            comparison.literals.retain(|&slot| slot != i);
        }
    }

    /// A printer is about to show a thunk. In Nix it can have a value, because a comparison that runs came past it.
    #[inline(always)]
    pub(crate) fn evaluate_compared(&mut self) {
        if !self.ops.running.is_empty() {
            self.evaluate_all_compared();
        }
    }

    #[cold]
    fn evaluate_all_compared(&mut self) {
        let mut running = std::mem::take(&mut self.ops.running);
        running.iter_mut().for_each(|comparison| self.evaluate_literals(comparison));
        self.ops.running = running;
    }

    /// The value of a cell, if it is there or if it surely needs no other value: `[ x ]`, `{ a = x; }` or `x: y`.
    fn sure_value(&mut self, cell: Word) -> Option<Word> {
        match self.known_now(cell) {
            None if self.ops.peeks && self.heap.is_early(cell) && self.fits_here(cell) => self.heap.done(cell),
            None => self.value_of_literal(cell),
            value => value,
        }
    }

    /// The caller calls `restore_literals` if Nix perhaps does not come to this cell, because a printer shows that.
    #[inline(never)]
    fn value_of_literal(&mut self, cell: Word) -> Option<Word> {
        let mut pc = self.code.body(self.heap.waiting_body(cell)?).pc;
        if self.code.word(pc) & 0xFF == op::LATE {
            let number = self.code.word(pc) >> 8;
            let late = self.code.lates.get(number);
            if !starts_as_literal(&self.files.text(late.file)[late.start as usize..late.end as usize]) {
                return None;
            }
            pc = self.compile_at_first_use(number);
        }
        if pc == 0 || !self.is_literal(pc) {
            return None;
        }
        if !self.knows_order() {
            let value = self.forced(cell).ok()?;
            self.heap.make_early(cell);
            return Some(value);
        }
        self.ops.evaluated.push((cell, self.heap.recipe(cell)));
        self.forced(cell).ok()
    }

    /// Takes the values away that `known_eq` gave to literals.
    fn restore_literals(&mut self) {
        for (cell, recipe) in self.ops.evaluated.drain(..) {
            self.heap.set_recipe(cell, recipe);
        }
    }

    /// Whether the code of a thunk only makes a set, a list or a function.
    fn is_literal(&self, pc: u32) -> bool {
        let word = self.code.word(pc);
        let is_one = match word & 0xFF {
            op::SET | op::LSET | op::LIST => true,
            op::MK => matches!(desc::read(self.code.word(pc + 4)), Desc::Function(_)),
            _ => false,
        };
        is_one && self.code.word(pc + 4 * length_of(word)) == op::RET
    }

    /// `cell_eq` if all values are there, also those that Nix perhaps does not have now.
    fn peek_eq(&mut self, x: Word, y: Word) -> Option<bool> {
        self.ops.peeks = true;
        let result = self.known_eq(x, y, MOST_LEVELS);
        self.ops.peeks = false;
        result
    }

    /// `cell_eq` if all values are there, so nothing can fail. `levels` ends it for a value that contains itself.
    fn known_eq(&mut self, x: Word, y: Word, levels: u32) -> Option<bool> {
        let a = self.sure_value(x)?;
        if x == y {
            return Some(true);
        }
        let b = self.sure_value(y)?;
        if a == b && self.heap.keeps_cell(a) && self.is_one_cell(x, y) {
            return Some(true);
        }
        if !is_obj(a) && !is_obj(b) {
            return Some(a == b && !is_builtin(a));
        }
        if self.heap.is_list(a) && self.heap.is_list(b) {
            return self.known_lists_eq(a, b, levels.checked_sub(1)?);
        }
        if self.is_set(a) && self.is_set(b) {
            return self.known_sets_eq(a, b, levels.checked_sub(1)?);
        }
        Some(self.objects_eq_simply(a, b))
    }

    #[inline(never)]
    fn known_lists_eq(&mut self, a: Word, b: Word, levels: u32) -> Option<bool> {
        self.go_on_ahead().ok()?;
        let n = self.length(a);
        if n != self.length(b) {
            return Some(false);
        }
        for i in 0..n {
            if !self.known_eq(self.heap.item(a, i), self.heap.item(b, i), levels)? {
                return Some(false);
            }
        }
        Some(true)
    }

    #[inline(never)]
    fn known_sets_eq(&mut self, a: Word, b: Word, levels: u32) -> Option<bool> {
        self.go_on_ahead().ok()?;
        for set in [a, b] {
            if let Some(kind) = self.get_known(set, sym::TYPE)
                && self
                    .heap
                    .done(kind)
                    .is_none_or(|kind| self.heap.is_string(kind) && self.text_of(kind) == b"derivation")
            {
                return None;
            }
        }
        let shape = self.shape_of(a);
        if shape != self.shape_of(b) {
            let differ = self.set_size(a) != self.set_size(b) || self.is_known_to_differ(a, b, levels);
            return differ.then_some(false);
        }
        let mut is_equal = true;
        let (left, right) = (self.cells(a), self.cells(b));
        for i in 0..self.shapes.size(shape) {
            let (x, y) = (left.at(i), right.at(i));
            is_equal &= self.known_eq(x, y, levels)?;
        }
        Some(is_equal)
    }

    /// Whether the `type` of a value is `"derivation"`.
    pub fn is_derivation(&mut self, v: Word) -> Result<bool, Failed> {
        if !self.is_set(v) {
            return Ok(false);
        }
        let Some(kind) = self.get_known(v, sym::TYPE) else { return Ok(false) };
        let kind = self.forced(kind).inspect_err(|_| self.place_call(v, sym::TYPE))?;
        Ok(self.heap.is_string(kind) && self.text_of(kind) == b"derivation")
    }

    /// `==` with a constant that `JEQK` can have. `object` is an object word.
    #[inline(never)]
    pub(crate) fn equals_constant(&self, object: Word, constant: Word) -> bool {
        if is_symbol(constant) {
            return self.heap.is_string(object) && self.text_of(object) == self.syms.text(word_sym(constant));
        }
        is_small_int(constant) && self.heap.as_number(object) == Some(small_int(constant) as f64)
    }

    /// `a < b` for two values.
    #[inline(never)]
    pub fn less(&mut self, a: Word, b: Word) -> Result<bool, Failed> {
        if let (Some(x), Some(y)) = (self.heap.as_int(a), self.heap.as_int(b)) {
            return Ok(x < y);
        }
        if let (Some(x), Some(y)) = (self.heap.as_number(a), self.heap.as_number(b)) {
            return Ok(x < y);
        }
        if self.heap.is_string(a) && self.heap.is_string(b) {
            return Ok(self.text_of(a) < self.text_of(b));
        }
        if let (Some(x), Some(y)) = (self.heap.as_path(a), self.heap.as_path(b)) {
            // Nix does not compare the trees.
            return Ok(plain_path(x) < plain_path(y));
        }
        if self.heap.is_list(a) && self.heap.is_list(b) {
            return self.recursive(|vm| vm.list_less(a, b));
        }
        Err(self.fail_compare(a, b))
    }

    fn list_less(&mut self, a: Word, b: Word) -> Result<bool, Failed> {
        for i in 0.. {
            if i == self.length(b) {
                return Ok(false);
            }
            if i == self.length(a) {
                return Ok(true);
            }
            let (x, y) = (self.heap.item(a, i), self.heap.item(b, i));
            if !self.cell_eq(x, y)? {
                return self.items_less(x, y);
            }
        }
        unreachable!()
    }

    /// For the first two items that are not equal.
    pub(crate) fn items_less(&mut self, x: Word, y: Word) -> Result<bool, Failed> {
        let (x, y) = (self.forced(x)?, self.forced(y)?);
        let less = self.less(x, y);
        self.explain(less, "while comparing two list elements")
    }

    #[cold]
    fn fail_compare(&mut self, a: Word, b: Word) -> Failed {
        let same_type = self.type_name(a) == self.type_name(b);
        let msg = Msg::new("cannot compare ").bytes(&self.type_text(a)).text(" with ").bytes(&self.type_text(b));
        let msg =
            msg.text(if same_type { "; values of that type are incomparable (values are " } else { "; values are " });
        let msg = msg.plain(&self.show_cell(a)).text(" and ").plain(&self.show_cell(b));
        self.failed(Class::Eval, if same_type { msg.text(")") } else { msg })
    }

    // Arithmetic.

    /// An operation on two numbers.
    pub fn arith(&mut self, op: Arith, a: Word, b: Word) -> Word {
        if let (Some(x), Some(y)) = (self.heap.as_int(a), self.heap.as_int(b)) {
            return self.int_arith(op, x, y);
        }
        if op == Arith::Div && self.heap.as_number(b).is_some_and(|y| y == 0.0) {
            return self.fail(Class::Eval, "division by zero");
        }
        let any_float = self.heap.as_float(a).is_some() || self.heap.as_float(b).is_some();
        let (Some(x), Some(y)) = (self.heap.as_number(a), self.heap.as_number(b)) else {
            return self.fail_operand(op, a, b, any_float);
        };
        self.heap.float(match op {
            Arith::Add => x + y,
            Arith::Sub => x - y,
            Arith::Mul => x * y,
            Arith::Div => x / y,
        })
    }

    fn int_arith(&mut self, op: Arith, x: i64, y: i64) -> Word {
        let (result, doing, sign) = match op {
            Arith::Add => (x.checked_add(y), "adding", "+"),
            Arith::Sub => (x.checked_sub(y), "subtracting", "-"),
            Arith::Mul => (x.checked_mul(y), "multiplying", "*"),
            Arith::Div if y == 0 => return self.fail(Class::Eval, "division by zero"),
            Arith::Div => (x.checked_div(y), "dividing", "/"),
        };
        match result {
            Some(result) => self.heap.int(result),
            None => {
                let msg = Msg::new(&format!("integer overflow in {doing} ")).shown(x);
                self.fail(Class::Overflow, msg.text(&format!(" {sign} ")).shown(y))
            }
        }
    }

    /// One of the operands is not a number.
    #[cold]
    fn fail_operand(&mut self, op: Arith, a: Word, b: Word, any_float: bool) -> Word {
        let is_bad = |v: Word| if any_float { self.heap.as_number(v).is_none() } else { self.heap.as_int(v).is_none() };
        let is_divisor = op == Arith::Div && self.heap.as_number(b).is_none();
        let (bad, which) = if !is_divisor && is_bad(a) { (a, "first") } else { (b, "second") };
        self.fail_cell_type(if any_float || is_divisor { "a float" } else { "an integer" }, bad);
        self.trace(operand_text(op, which, any_float), None);
        ERR
    }

    #[inline(never)]
    pub(crate) fn subtract(&mut self, a: Word, b: Word) -> Word {
        self.arith(Arith::Sub, a, b)
    }

    #[inline(never)]
    pub(crate) fn multiply(&mut self, a: Word, b: Word) -> Word {
        self.arith(Arith::Mul, a, b)
    }

    #[inline(never)]
    pub(crate) fn divide(&mut self, a: Word, b: Word) -> Word {
        self.arith(Arith::Div, a, b)
    }

    /// Both operands of `+`, the right one as a string. The left one can have another word after it.
    #[inline(always)]
    fn with_right_part(&mut self, left: Word, right: Word, flags: u32) -> (Word, Word) {
        if self.heap.is_string(right) {
            return (left, right);
        }
        self.with_operands(left, right, |vm, operands| {
            let part = vm.string_part(right, flags, Caller::Operation(operands));
            (vm.arg(operands, 0), part)
        })
    }

    /// `left + right`. `left` comes from `string_part`, so it is a number, a path or a string. The frame is wrong after it, as in
    /// `operands_eq`.
    #[inline(never)]
    pub(crate) fn add(&mut self, left: Word, right: Word) -> Word {
        if self.heap.is_string(left) {
            let copy = if self.heap.is_from_set(left) { 0 } else { part::COPY };
            let (left, right) = self.with_right_part(left, right, copy);
            return if right == ERR { ERR } else { self.join_strings(&[left, right]) };
        }
        if self.heap.as_path(left).is_some() {
            let (left, right) = self.with_right_part(left, right, 0);
            return if right == ERR { ERR } else { self.join_path(&[left, right]) };
        }
        if self.heap.as_number(right).is_none() {
            let msg = Msg::new("cannot add ").bytes(&self.type_text(right));
            let is_int = self.heap.as_int(left).is_some();
            return self.fail_here(Class::Eval, msg.text(if is_int { " to an integer" } else { " to a float" }));
        }
        let sum = self.arith(Arith::Add, left, right);
        if sum == ERR {
            self.error.set_place(Place::Caller);
        }
        // Nix adds both sides to a zero, so the sum of two negative zeros is a positive one.
        if self.heap.as_float(sum) == Some(0.0) { self.heap.float(0.0) } else { sum }
    }

    // Texts.

    /// The bytes of a string or a path.
    #[inline(always)]
    pub fn text_of(&self, v: Word) -> &[u8] {
        self.heap.text_of(&self.syms, v)
    }

    /// For `PUSHS`: a string that is a part of a larger one. `flags` is from `code::part`.
    #[inline(never)]
    pub(crate) fn string_part(&mut self, v: Word, flags: u32, caller: Caller) -> Word {
        if self.heap.is_string(v) {
            return v;
        }
        let first = flags & part::FIRST != 0;
        if first && (self.heap.as_number(v).is_some() || self.heap.as_path(v).is_some()) {
            return v;
        }
        let how = if flags & part::COPY != 0 { Coerce::COPY } else { Coerce::PLAIN };
        let line = Line { text: "while evaluating a path segment", at: Place::Caller, cell: 0, caller };
        match self.coerced_with(v, how, line) {
            Ok(text) if first => {
                let context = self.heap.context(text);
                let bytes = self.text_of(text).to_vec();
                self.heap.string_from_set(&bytes, context)
            }
            Ok(text) => text,
            Err(Failed) => ERR,
        }
    }

    /// The string of some strings.
    pub(crate) fn join_strings(&mut self, parts: &[Word]) -> Word {
        if let &[part] = parts {
            return part;
        }
        if self.ask_to_join(parts).is_err() {
            return ERR;
        }
        let mut contexts = Union::default();
        for &part in parts {
            contexts.add(self.heap.context(part));
        }
        let context = self.ctxs.union(&contexts);
        self.heap.join_texts(&self.syms, parts, context)
    }

    /// See `ahead.rs`.
    #[inline(always)]
    fn ask_to_join(&mut self, parts: &[Word]) -> Result<(), Failed> {
        if !self.is_helper() {
            return Ok(());
        }
        self.ask_room(parts.iter().map(|&part| self.text_of(part).len()).sum())
    }

    /// The path of a path and some strings.
    pub(crate) fn join_path(&mut self, parts: &[Word]) -> Word {
        if self.ask_to_join(parts).is_err() {
            return ERR;
        }
        if parts.iter().any(|&part| self.heap.context(part) != 0) {
            self.fail(Class::Eval, "a string that refers to a store path cannot be appended to a path");
            self.error.set_place(Place::Operand);
            return ERR;
        }
        let mut bytes = plain_path(self.text_of(parts[0])).to_vec();
        parts[1..].iter().for_each(|&part| bytes.extend_from_slice(self.text_of(part)));
        self.heap.path(&canonical_path(&bytes))
    }

    /// Gives what a set stands for where a string is needed to `then`: the result of `__toString`, or `outPath`. An error in
    /// `then` gets a line for each set. `v` is a value, and `at` is where Nix says that it is. It has no words after `then`.
    pub fn peeled<T>(
        &mut self,
        caller: Caller,
        v: Word,
        at: Place,
        then: &mut dyn FnMut(&mut Vm, Peeled) -> Result<T, Failed>,
    ) -> Result<T, Failed> {
        self.peeled_more(caller, Peeled { value: v, is_inner: false, called: false, at }, then)
    }

    fn peeled_more<T>(
        &mut self,
        caller: Caller,
        from: Peeled,
        then: &mut dyn FnMut(&mut Vm, Peeled) -> Result<T, Failed>,
    ) -> Result<T, Failed> {
        let mut v = from.value;
        if !self.is_set(v) {
            return then(self, from);
        }
        let origin = self.origin_of(v);
        if let Some(f) = self.get_known(v, sym::TO_STRING) {
            let set = v;
            let Ok(value) = self.called_by(caller, f, &[set], &mut [&mut v]) else {
                self.place_call(v, sym::TO_STRING);
                return Err(self.trace_part(v, sym::TO_STRING, "while calling the `__toString` attribute"));
            };
            let at = Place::Attribute(origin, sym::TO_STRING);
            let inner = Peeled { value, is_inner: true, called: true, at };
            let result = self.keeping(at, |vm| vm.nested_at(from.at, |vm| vm.peeled_more(caller, inner, then)));
            return result.map_err(|_| {
                self.trace_origin(
                    origin,
                    sym::TO_STRING,
                    while_using("using", "the result of the `__toString` attribute"),
                )
            });
        }
        if let Some(cell) = self.get_known(v, sym::OUT_PATH) {
            let Ok(value) = self.ready(caller, cell, &mut [&mut v]).and_then(|cell| self.forced(cell)) else {
                self.place_call(v, sym::OUT_PATH);
                return Err(self.trace_part(v, sym::OUT_PATH, while_using("evaluating", "the `outPath` attribute")));
            };
            let at = Place::Attribute(origin, sym::OUT_PATH);
            let inner = Peeled { value, is_inner: true, at, ..from };
            let result = self.keeping(at, |vm| vm.nested_at(from.at, |vm| vm.peeled_more(caller, inner, then)));
            return result.map_err(|_| {
                self.trace_origin(origin, sym::OUT_PATH, while_using("using", "the `outPath` attribute"))
            });
        }
        then(self, from)
    }

    /// Says that the attribute of the set made the call that failed.
    #[cold]
    pub(crate) fn place_call(&mut self, set: Word, name: Sym) {
        self.place_call_at(Place::Attribute(self.origin_of(set), name));
    }

    #[cold]
    pub(crate) fn place_call_at(&mut self, at: Place) {
        let step = match at {
            Place::Attribute(origin, name) => Step::Attribute(self.attr_place(origin, name)),
            _ => Step::Applied(at),
        };
        self.error.set_step(step);
    }

    /// The reason for a failure with the value of an attribute. Nix gives its place, also for a wrong type.
    pub(crate) fn explain_attribute<T>(
        &mut self,
        result: Result<T, Failed>,
        why: &str,
        at: Place,
    ) -> Result<T, Failed> {
        if result.is_err() && !self.has_second_pass() {
            self.place_call_at(at);
            self.error.place_wrong_type(at);
            self.trace_at(why, at);
        }
        result
    }

    #[cold]
    pub(crate) fn trace_part(&mut self, set: Word, name: Sym, text: impl Into<Msg>) -> Failed {
        self.trace_origin(self.origin_of(set), name, text)
    }

    #[cold]
    fn trace_origin(&mut self, origin: OriginId, name: Sym, text: impl Into<Msg>) -> Failed {
        if self.has_second_pass() {
            return Failed;
        }
        let at = self.attr_place(origin, name);
        self.trace(text, at);
        Failed
    }

    /// The string for a value. It is the same word for a string.
    pub fn coerced(&mut self, v: Word, how: Coerce) -> Result<Word, Failed> {
        self.coerced_for(v, how, "")
    }

    /// As `coerced`. `what` is the line that Nix adds for a value that has no text.
    pub fn coerced_for(&mut self, v: Word, how: Coerce, what: &'static str) -> Result<Word, Failed> {
        self.coerced_by(Caller::Any, v, how, what)
    }

    pub(crate) fn coerced_by(
        &mut self,
        caller: Caller,
        v: Word,
        how: Coerce,
        what: &'static str,
    ) -> Result<Word, Failed> {
        self.coerced_with(v, how, Line::of_value(caller, what))
    }

    fn coerced_with(&mut self, v: Word, how: Coerce, line: Line) -> Result<Word, Failed> {
        let is_copy = line.at == Place::Caller;
        if let Some(v) = self.heap.settled(v).filter(|&v| self.heap.is_string(v)) {
            return Ok(v);
        }
        self.nested(|vm| {
            let cell = vm.ready(line.caller, v, &mut [])?;
            let v = vm.forced(cell)?;
            if vm.heap.is_string(v) {
                return Ok(v);
            }
            let (cell, is_set) = (if is_copy { 0 } else { cell }, vm.is_set(v));
            vm.peeled(line.caller, v, line.at, &mut |vm, peeled| {
                let inner = peeled.value;
                let line = Line { cell, ..line }.of(peeled);
                let coerced = |vm: &mut Vm| {
                    if vm.heap.is_string(inner) {
                        return Ok(inner);
                    }
                    let (mut text, mut contexts) = (Vec::new(), Union::default());
                    vm.coerce_value(inner, how, line, &mut text, &mut contexts)?;
                    Ok(vm.heap.string(&text, vm.ctxs.union(&contexts)))
                };
                if !is_set || vm.is_set(inner) { coerced(vm) } else { vm.nested_at(line.at, coerced) }
            })
        })
    }

    /// Adds the text of a value or cell to `out`, and its context to `c`.
    pub fn coerce(&mut self, v: Word, how: Coerce, out: &mut Vec<u8>, c: &mut Union) -> Result<(), Failed> {
        self.coerce_for(v, how, "", out, c)
    }

    /// As `coerce`. `what` is the line that Nix adds for a value that has no text.
    pub fn coerce_for(
        &mut self,
        v: Word,
        how: Coerce,
        what: &'static str,
        out: &mut Vec<u8>,
        c: &mut Union,
    ) -> Result<(), Failed> {
        self.coerce_with(v, how, Line::of_value(Caller::Any, what), out, c)
    }

    pub(crate) fn coerce_with(
        &mut self,
        v: Word,
        how: Coerce,
        line: Line,
        out: &mut Vec<u8>,
        c: &mut Union,
    ) -> Result<(), Failed> {
        if let Some((text, context)) = self.heap.settled(v).and_then(|v| self.heap.str(&self.syms, v))
            && text.len() < SMALL
        {
            append(text, out);
            c.add(context);
            return Ok(());
        }
        self.nested(|vm| {
            let cell = vm.ready(line.caller, v, &mut [])?;
            let v = vm.forced(cell)?;
            let (line, is_set) = (Line { cell, ..line }, vm.is_set(v));
            vm.peeled(line.caller, v, line.at, &mut |vm, inner| {
                let line = line.of(inner);
                if !is_set || vm.is_set(inner.value) {
                    return vm.coerce_value(inner.value, how, line, out, c);
                }
                vm.nested_at(line.at, |vm| vm.coerce_value(inner.value, how, line, out, c))
            })
        })
    }

    /// Adds the text of a value that is a path, or of its copy in the store.
    pub(crate) fn path_text(&mut self, v: Word, copy: bool, out: &mut Vec<u8>, c: &mut Union) -> Result<(), Failed> {
        let path = self.heap.as_path(v).expect("a path");
        if !copy {
            append(plain_path(path), out);
            return Ok(());
        }
        let path = path.to_vec();
        let (copy, context) = self.copy_to_store(&path)?;
        append(self.syms.text(copy), out);
        c.add(context);
        Ok(())
    }

    /// `v` is a value. It is no set with a text.
    fn coerce_value(
        &mut self,
        v: Word,
        how: Coerce,
        line: Line,
        out: &mut Vec<u8>,
        c: &mut Union,
    ) -> Result<(), Failed> {
        if let Some((text, context)) = self.heap.str(&self.syms, v) {
            if text.len() >= SMALL {
                return self.add_large_text(v, out, c);
            }
            append(text, out);
            c.add(context);
            return Ok(());
        }
        if self.heap.as_path(v).is_some() {
            return self.path_text(v, how.copy, out, c);
        }
        if how.more && self.heap.is_list(v) {
            return self.coerce_items(v, how, line, out, c);
        }
        match v {
            TRUE if how.more => out.push(b'1'),
            FALSE | NULL if how.more => {}
            _ => {
                if let Some(i) = self.heap.as_int(v).filter(|_| how.more) {
                    write_integer(i, out);
                } else if let Some(f) = self.heap.as_float(v).filter(|_| how.more) {
                    out.extend_from_slice(fixed_float(f).as_bytes());
                } else {
                    return Err(self.fail_coerce(v, line));
                }
            }
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn add_large_text(&mut self, string: Word, out: &mut Vec<u8>, c: &mut Union) -> Result<(), Failed> {
        self.ask_room(out.len() + self.text_of(string).len())?;
        append(self.text_of(string), out);
        c.add(self.heap.context(string));
        Ok(())
    }

    fn coerce_items(
        &mut self,
        list: Word,
        how: Coerce,
        line: Line,
        out: &mut Vec<u8>,
        c: &mut Union,
    ) -> Result<(), Failed> {
        let (n, mut pace) = (self.length(list), Pace::default());
        self.offer_items(list, How::Text);
        let list = self.keep(list);
        let result = (0..n).try_for_each(|i| {
            safe_point!(self, line.caller, [], []);
            self.go_at(&mut pace, 20, out.len())?;
            let of_item = Line { text: "while evaluating one element of the list", ..line };
            let result = self.coerce_with(self.heap.item(self.kept(list), i), how, of_item, out, c);
            if result.is_err() {
                self.trace_at(line.text, line.at);
                return result;
            }
            // Nix puts no space after an empty list.
            if i + 1 < n && self.heap.done(self.heap.item(self.kept(list), i)) != Some(EMPTY_LIST) {
                out.push(b' ');
            }
            Ok(())
        });
        self.forget(list);
        result
    }

    #[cold]
    fn fail_coerce(&mut self, v: Word, line: Line) -> Failed {
        let shown = if line.cell == 0 { self.show(v) } else { self.show_cell(line.cell) };
        let msg = Msg::new("cannot coerce ").bytes(&self.type_text(v)).text(" to a string: ").plain(&shown);
        self.fail(Class::Type, msg);
        self.trace_at(line.text, line.at);
        Failed
    }

    // Lists.

    /// The length of a value that is a list.
    #[inline(always)]
    pub fn length(&self, list: Word) -> usize {
        self.heap.items(list).expect("a list").len()
    }

    /// `left ++ right`
    #[inline(never)]
    pub(crate) fn concat_two_lists(&mut self, left: Word, right: Word) -> Word {
        if !self.heap.is_list(left) || !self.heap.is_list(right) {
            self.fail_list(if self.heap.is_list(left) { right } else { left });
            return ERR;
        }
        match (left, right) {
            (EMPTY_LIST, list) | (list, EMPTY_LIST) => list,
            _ => {
                let count = self.length(left) + self.length(right);
                if self.ask_room(count * size_of::<Word>()).is_err() {
                    return ERR;
                }
                self.heap.join_lists(&[left, right])
            }
        }
    }

    // Deep evaluation.

    /// Forces a cell and all that is in it, as `deepSeq` and `--strict` do.
    pub fn deep(&mut self, cell: Word) -> Result<(), Failed> {
        self.deep_by(Caller::Any, cell)
    }

    pub fn deep_by(&mut self, caller: Caller, cell: Word) -> Result<(), Failed> {
        self.deep_new(cell, &mut Deep { caller, open: Vec::new(), seen: Seen::default(), is_settled: false })
    }

    /// As `forced`, for a cell that the program itself needs. If it is a call, the place of the call is its function:
    /// `forceValue(v, v.determinePos(noPos))` in Nix.
    pub fn forced_call(&mut self, cell: Word) -> Result<Word, Failed> {
        let at = self.place_of_call(cell);
        self.forced_at(cell, at)
    }

    /// As `forced`. If the cell is a call, its place is `at`.
    pub fn forced_at(&mut self, cell: Word, at: Place) -> Result<Word, Failed> {
        self.forced(cell).inspect_err(|_| self.error.set_step(Step::Applied(at)))
    }

    fn deep_new(&mut self, cell: Word, deep: &mut Deep) -> Result<(), Failed> {
        let at = self.place_of_call(cell);
        self.nested_at(at, |vm| {
            let ready = vm.keeping(at, |vm| vm.ready(deep.caller, cell, &mut [&mut deep.open, &mut deep.seen]));
            let v = ready.and_then(|cell| vm.forced(cell)).inspect_err(|_| vm.error.set_step(Step::Applied(at)))?;
            let is_set = vm.is_set(v);
            if !is_set && !vm.heap.is_list(v) || !deep.seen.insert(v) {
                return Ok(());
            }
            deep.open.push(v);
            let result = if is_set { vm.deep_slots(v, deep) } else { vm.deep_items(v, deep) };
            deep.open.pop();
            result
        })
    }

    fn deep_slots(&mut self, set: Word, deep: &mut Deep) -> Result<(), Failed> {
        let size = self.set_size(set);
        self.ask_names(size)?;
        let open: Vec<u32> = (0..size).filter(|&i| !self.is_deep(set, i)).collect();
        self.offer_slots(set, How::Deep);
        let shape = self.shape_of(set);
        if open.len() < 2 || self.knows_order() {
            let order = self.slots_in_order(shape, open);
            return self.deep_each(order, deep);
        }
        if self.is_helper() || deep.is_settled {
            return self.unordered(open.len(), |vm| vm.deep_each(open, deep));
        }
        let names: Vec<Sym> = open.iter().map(|&i| self.shapes.names(shape)[i as usize]).collect();
        let (first, others) = self.sure_order(&names);
        self.deep_each(first.into_iter().map(|i| open[i]).collect(), deep)?;
        let others: Vec<u32> = others.into_iter().map(|i| open[i]).collect();
        self.deep_unordered(others, deep)
    }

    /// Slots of the current set whose order is not known.
    fn deep_unordered(&mut self, slots: Vec<u32>, deep: &mut Deep) -> Result<(), Failed> {
        let set = deep.next(self)?;
        let mut cells = Vec::with_capacity(slots.len());
        for &i in &slots {
            let cell = self.slot(set, i);
            let mut parts = MOST_PARTS;
            cells.push(if self.is_all_done(cell, &mut parts) {
                TRUE
            } else {
                self.thunk_ahead("aheadIsDeep", &[cell])
            });
        }
        let open = self.settle(&cells).places;
        if open.len() > 1 {
            self.need_order()?;
        }
        deep.is_settled = true;
        let done = (0..slots.len()).filter(|i| !open.contains(i)).map(|i| slots[i]).collect();
        let result = self.unordered(slots.len(), |vm| vm.deep_each(done, deep));
        deep.is_settled = false;
        result?;
        self.deep_each(open.into_iter().map(|i| slots[i]).collect(), deep)
    }

    fn deep_each(&mut self, slots: Vec<u32>, deep: &mut Deep) -> Result<(), Failed> {
        slots.into_iter().try_for_each(|i| {
            let set = deep.next(self)?;
            let cell = self.slot(set, i);
            self.deep_new(cell, deep).map_err(|_| self.trace_attribute(deep.current(), i))
        })
    }

    /// Whether everything in a cell has a value, if that is not more than so many parts.
    fn is_all_done(&mut self, cell: Word, parts: &mut u32) -> bool {
        let Some(value) = self.heap.done(cell) else { return false };
        let count = if self.heap.is_list(value) {
            self.length(value)
        } else if self.is_set(value) {
            self.set_size(value) as usize
        } else {
            0
        };
        *parts = parts.saturating_sub(1 + count as u32);
        *parts > 0
            && (0..count).all(|i| {
                let part = if self.is_set(value) { self.slot(value, i as u32) } else { self.heap.item(value, i) };
                self.is_all_done(part, parts)
            })
    }

    fn deep_items(&mut self, list: Word, deep: &mut Deep) -> Result<(), Failed> {
        self.offer_items(list, How::Deep);
        for i in 0..self.length(list) {
            let list = deep.next(self)?;
            let cell = self.heap.item(list, i);
            if self.deep_new(cell, deep).is_err() {
                self.trace_at(Msg::new("while evaluating list element at index ").shown(i), Place::Nowhere);
                return Err(Failed);
            }
        }
        Ok(())
    }

    /// Whether `deep` has surely nothing to do for the cell.
    fn is_deep(&mut self, set: Word, i: u32) -> bool {
        let cell = self.slot(set, i);
        self.heap.settled(cell).is_some_and(|v| !self.is_set(v) && !self.heap.is_list(v))
    }

    #[cold]
    fn trace_attribute(&mut self, set: Word, i: u32) -> Failed {
        if self.has_second_pass() {
            return Failed;
        }
        let shape = self.shape_of(set);
        let name = self.shapes.names(shape)[i as usize];
        let at = self.attr_place(self.origin_of(set), name);
        self.trace(Msg::new("while evaluating the attribute '").bytes(&self.quoted_name(name)).text("'"), at);
        Failed
    }

    /// A name as Nix writes it in a message. It has quotes if it is no identifier.
    pub(crate) fn quoted_name(&self, name: Sym) -> Vec<u8> {
        let mut text = Vec::new();
        write_name(self.syms.text(name), &mut text);
        text
    }

    // Texts of types for messages.

    /// The name of a type as Nix writes it in a sentence.
    pub fn type_name(&self, v: Word) -> &'static str {
        match v {
            NULL => "null",
            TRUE | FALSE => "a Boolean",
            _ if self.heap.is_string(v) => "a string",
            _ if self.heap.as_int(v).is_some() => "an integer",
            _ if self.heap.as_float(v).is_some() => "a float",
            _ if self.heap.as_path(v).is_some() => "a path",
            _ if self.heap.is_list(v) => "a list",
            _ if self.is_set(v) => "a set",
            _ => "a function",
        }
    }

    /// `showType(const Value &)` in N/eval.cc.
    pub fn type_text(&self, v: Word) -> Vec<u8> {
        if self.heap.context(v) != 0 {
            return b"a string with context".to_vec();
        }
        if self.is_function_of_host(v) {
            return self.type_of_host_function(v);
        }
        if is_builtin(v) {
            return format!("the built-in function '{}'", self.builtin_name(v)).into_bytes();
        }
        if let Some((f, _)) = self.heap.as_partial(v)
            && is_builtin(f)
        {
            return format!("the partially applied built-in function '{}'", self.builtin_name(f)).into_bytes();
        }
        self.type_name(v).as_bytes().to_vec()
    }

    /// Adds the type, a colon and the value.
    pub fn describe(&mut self, msg: Msg, v: Word) -> Msg {
        msg.bytes(&self.type_text(v)).text(": ").plain(&self.show(v))
    }

    /// Always `ERR`. `expected` has its article.
    #[cold]
    #[inline(never)]
    pub fn fail_type(&mut self, expected: &str, v: Word) -> Word {
        let msg = self.describe(expectation(expected), v);
        self.fail(Class::Type, msg)
    }

    /// As `fail_type`, for a value that is not a copy. See `show_cell`.
    #[cold]
    #[inline(never)]
    pub fn fail_cell_type(&mut self, expected: &str, cell: Word) -> Word {
        let v = self.heap.done(cell).expect("a value");
        let msg = expectation(expected).bytes(&self.type_text(v)).text(": ").plain(&self.show_cell(cell));
        self.fail(Class::Type, msg)
    }
}

/// Nix gives `doing` a color and takes it away.
fn while_using(doing: &str, part: &str) -> Msg {
    let doing = if crate::colors::are_on() { format!("\x1b[0m{doing}") } else { doing.to_string() };
    Msg::new("while ").shown(doing).text(" ").text(part)
}

fn expectation(expected: &str) -> Msg {
    Msg::new("expected ").text(expected).text(" but found ")
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn equality() {
        for (expression, expected) in [
            ("1 == 1.0", "true"),
            ("[ 1 [ 2 ] ] == [ 1 [ 2 ] ]", "true"),
            ("{ a = 1; } == { b = 1; }", "false"),
            ("\"a${\"b\"}\" == \"ab\"", "true"),
            ("let f = x: x; in f == f", "false"),
            ("let f = x: x; in [ f ] == [ f ]", "true"),
            ("let s = { f = x: x; }; in s == s", "true"),
            ("4611686018427387904 == 4611686018427387904", "true"),
            ("/a == /a", "true"),
            ("null == false", "false"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }

    #[test]
    fn arithmetic() {
        for (expression, expected) in [
            ("1 + 2 * 3", "7"),
            ("7 / 2", "3"),
            ("7 / 2.0", "3.5"),
            ("-3 - 4", "-7"),
            ("1 / 0", "error: division by zero"),
            ("9223372036854775807 + 1", "error: integer overflow in adding 9223372036854775807 + 1"),
            ("1 + \"a\"", "error: cannot add a string to an integer"),
            ("[ 1 2 ] < [ 1 3 ]", "true"),
            ("[ 1 ] < [ 1 3 ]", "true"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }

    #[test]
    fn texts() {
        for (expression, expected) in [
            ("\"a\" + \"b\"", "\"ab\""),
            ("/a + \"/b/../c\"", "/a/c"),
            ("\"${{ outPath = \"x\"; }}y\"", "\"xy\""),
            ("{ __toString = s: s.v; v = \"x\"; } + \"y\"", "\"xy\""),
            ("toString [ 1 [ ] true null \"a\" ]", "\"1 1  a\""),
            ("toString 1.5", "\"1.500000\""),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }
}
