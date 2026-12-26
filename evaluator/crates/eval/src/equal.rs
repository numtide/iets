//! `==` and `<` for two values that some code has on its operand stack.
//!
//! The values of the items can need much more memory than the lists and sets. So the loops through them have safe points, on all
//! levels: each level has its two sides on the operand stack, above the operands of the code, where a collection finds them.

use crate::collect::Caller;
use crate::error::Failed;
use crate::run::Args;
use crate::safe_point;
use crate::vm::Vm;
use crate::word::*;

/// The two lists or sets of one level of a comparison.
#[derive(Clone, Copy)]
pub(crate) struct Sides {
    pub a: Word,
    pub b: Word,
    /// Where they lie, if there are safe points.
    place: Option<(Caller, Args)>,
}

/// Shorter lists are not worth the work.
const LONG: usize = 16;

impl Sides {
    #[inline(always)]
    pub fn caller(&self) -> Caller {
        self.place.map_or(Caller::Any, |place| place.0)
    }
}

impl Vm {
    /// `a == b` for the operation at the `pc` of the top record, which also has the frame of the code. `a` is the last operand on the
    /// stack, but behind its end, and both are wrong after the call. So is the frame.
    pub(crate) fn operands_eq(&mut self, a: Word, b: Word) -> Result<bool, Failed> {
        let is_deep = |v: Word| self.heap.is_list(v) || self.is_set(v);
        if self.is_helper() || !is_obj(a) || !is_obj(b) || !is_deep(a) || !is_deep(b) {
            return self.value_eq(a, b);
        }
        self.with_operands(a, b, |vm, operands| {
            vm.nested(|vm| {
                let (a, b, place) =
                    (vm.arg(operands, 0), vm.arg(operands, 1), Some((Caller::Operation(operands), operands)));
                let sides = Sides { a, b, place };
                match (vm.heap.is_list(a), vm.heap.is_list(b)) {
                    (true, true) => vm.lists_eq(sides),
                    (false, false) => vm.sets_eq(sides),
                    _ => Ok(false),
                }
            })
        })
    }

    #[inline(always)]
    pub(crate) fn with_sides<T>(
        &mut self,
        a: Word,
        b: Word,
        caller: Caller,
        compare: impl FnOnce(&mut Vm, Sides) -> T,
    ) -> T {
        if !caller.is_known() {
            return compare(self, Sides { a, b, place: None });
        }
        self.with_operands(a, b, |vm, operands| compare(vm, Sides { a, b, place: Some((caller, operands)) }))
    }

    /// Before the next parts of both sides. This is a safe point.
    #[inline(always)]
    pub(crate) fn next_sides(&mut self, sides: Sides) -> Sides {
        match sides.place {
            // A deeper level can have moved them.
            Some((caller, operands)) => {
                if self.heap.is_past_outer_limit() {
                    self.free_between_parts(caller);
                }
                Sides { a: self.arg(operands, 0), b: self.arg(operands, 1), place: sides.place }
            }
            None => sides,
        }
    }

    #[cold]
    #[inline(never)]
    fn free_between_parts(&mut self, caller: Caller) {
        let mut running = std::mem::take(&mut self.ops.running);
        self.safe_point_now(caller, [], &mut [&mut running]);
        self.ops.running = running;
    }

    /// `a < b` in the same way.
    pub(crate) fn is_operand_less(&mut self, a: Word, b: Word) -> Result<bool, Failed> {
        if !self.are_long_lists(a, b) {
            return self.less(a, b);
        }
        self.with_operands(a, b, |vm, operands| {
            vm.recursive(|vm| {
                let Some(i) = vm.first_difference(operands)? else {
                    return Ok(vm.length(vm.arg(operands, 0)) < vm.length(vm.arg(operands, 1)));
                };
                let [x, y] = [0, 1].map(|side| vm.heap.item(vm.arg(operands, side), i));
                vm.items_less(x, y)
            })
        })
    }

    fn are_long_lists(&self, a: Word, b: Word) -> bool {
        let is_long = |v: Word| self.heap.is_list(v) && self.length(v) >= LONG;
        is_long(a) && is_long(b)
    }

    /// The operands are the last two words on the stack while `compare` runs.
    fn with_operands<T>(&mut self, a: Word, b: Word, compare: impl FnOnce(&mut Vm, Args) -> T) -> T {
        let operands = self.push_operands([a, b]);
        let result = compare(self, operands);
        self.drop_operands(operands);
        result
    }

    /// The first items that are not equal.
    fn first_difference(&mut self, operands: Args) -> Result<Option<usize>, Failed> {
        let count = [0, 1].map(|side| self.length(self.arg(operands, side)));
        for i in 0..count[0].min(count[1]) {
            safe_point!(self, Caller::Operation(operands), [], []);
            let [x, y] = [0, 1].map(|side| self.heap.item(self.arg(operands, side), i));
            if !self.cell_eq_for(x, y, Caller::Operation(operands))? {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn long_lists() {
        let of = |text: &str| {
            eval(&format!(
                "let l = n: f: builtins.genList (i: if i == n then f else [ i ]) 40; same = l 40 0; in {text}"
            ))
        };
        for (text, expected) in [
            ("[ (same == l 40 1) (same != l 40 1) (same < l 40 1) ]", "[ true false false ]"),
            ("[ (l 39 1 == l 39 2) (l 39 1 < l 39 2) (l 39 2 < l 39 1) ]", "[ false true false ]"),
            ("[ (same == same ++ [ 1 ]) (same < same ++ [ 1 ]) (same ++ [ 1 ] < same) ]", "[ false true false ]"),
            ("same == l 7 (throw \"x\")", "error: x"),
            ("l 7 (throw \"x\") < same", "error: x"),
            ("l 3 (x: x) == l 3 (x: x)", "false"),
            ("let f = l 3 (x: x); in f == f", "true"),
        ] {
            assert_eq!(of(text), expected, "{text}");
        }
        assert!(of("l 5 1 < l 5 \"a\"").starts_with("error: cannot compare"));
    }
}
