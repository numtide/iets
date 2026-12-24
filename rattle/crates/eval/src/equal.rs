//! `==` and `<` for two values that some code has on its operand stack.
//!
//! The values of the items can need much more memory than the lists. So the loop through the outermost lists or sets has a safe
//! point, and the operands stay on the operand stack, where a collection finds them.

use crate::collect::Caller;
use crate::error::Failed;
use crate::run::Args;
use crate::safe_point;
use crate::vm::Vm;
use crate::word::*;

/// Shorter lists are not worth the work.
const LONG: usize = 16;

impl Vm {
    /// `a == b` for the operation at the `pc` of the top record, which also has the frame of the code. `a` is the last operand on the
    /// stack, but behind its end, and both are wrong after the call. So is the frame.
    pub(crate) fn operands_eq(&mut self, a: Word, b: Word) -> Result<bool, Failed> {
        if !is_obj(a) && !is_obj(b) {
            return self.value_eq(a, b);
        }
        if !self.are_long_lists(a, b) {
            return self.value_eq(a, b);
        }
        self.with_operands(a, b, |vm, operands| {
            vm.nested(|vm| {
                if vm.length(vm.arg(operands, 0)) != vm.length(vm.arg(operands, 1)) {
                    return Ok(false);
                }
                Ok(vm.first_difference(operands)?.is_none())
            })
        })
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
            if !self.cell_eq(x, y)? {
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
