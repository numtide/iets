//! The message of a failed `assert`. For `assert a == b`, Nix evaluates `a` and `b` again and tells where they differ:
//! `ExprAssert::eval` and `assertEqValues` in N/eval.cc.

use crate::ahead::for_others;
use crate::code::{Assert, Late};
use crate::error::{Class, Failed, Msg, Place, Step};
use crate::files::File;
use crate::internal::inner_path;
use crate::lex::Lexer;
use crate::parse::{NodeKind, Rule, Tree, parse_part};
use crate::pos::Pos;
use crate::skip::skip_group;
use crate::sym;
use crate::tree_text::TreeText;
use crate::vm::Vm;
use crate::word::*;

impl Vm {
    /// `frame` is the frame of the assertion. It lies in the heap.
    #[cold]
    #[inline(never)]
    pub(crate) fn explain_assert(&mut self, number: u32, frame: Word) {
        let assert = self.code.asserts.get(number);
        let file = self.files.file(assert.file);
        let place = Place::Source(Pos { file: assert.file, byte: assert.at });
        let start = assert.at + "assert".len() as u32;
        let (tree, _) = self.part_to_show(file, start, Rule::Value).expect("a condition");
        let text = self.tree_text(file, &tree);
        let root = tree.node(tree.root);
        if root.kind == NodeKind::Equal {
            let (left, right) = self.sides(assert, start, root.at);
            let operator = Place::Source(Pos { file: assert.file, byte: root.at });
            if self.compare_again(frame, left, right, operator).is_err() {
                if self.error.current.class == Class::Assert {
                    let msg = Msg::new("while evaluating the condition of the assertion '").bytes(&text).text("'");
                    self.trace_at(msg, place);
                }
                return;
            }
        }
        self.fail(Class::Assert, Msg::new("assertion '").bytes(&text).text("' failed"));
        self.error.set_place(place);
    }

    /// The text of the part that starts at `start`, as Nix writes it.
    pub(crate) fn part_text(&mut self, file: File, start: u32, rule: Rule) -> Option<Vec<u8>> {
        self.part_to_show(file, start, rule).map(|(tree, _)| self.tree_text(file, &tree))
    }

    fn tree_text(&mut self, file: File, tree: &Tree) -> Vec<u8> {
        let mut out = Vec::new();
        TreeText { file: Some(file), syms: &mut self.syms, out: &mut out }.node(tree, tree.root);
        out
    }

    /// The place is that of the next token.
    fn part_to_show(&mut self, file: File, start: u32, rule: Rule) -> Option<(Tree, u32)> {
        let mut tree = Tree::new();
        // The caller needs all of it, also in a helper that has to end.
        let next = for_others(|| parse_part(file.text, (start, rule), &mut self.syms, file.dir, true, &mut tree));
        next.ok().map(|next| (tree, next))
    }

    /// Both sides of an `==` at `operator`. The tree has no parentheses, so this function looks for those around the whole.
    fn sides(&mut self, assert: Assert, mut start: u32, operator: u32) -> (Late, Late) {
        let file = self.files.file(assert.file);
        let mut next_after = |start, rule| self.part_to_show(file, start, rule).expect("a part of a condition").1;
        loop {
            let mut lexer = Lexer::new(file.text, start as usize);
            lexer.skip_space();
            let open = lexer.next as u32;
            // `skip_group` does not know the end if too many strings are inside of each other.
            if lexer.byte(lexer.next) != b'('
                || skip_group(file.text, open).unwrap_or_else(|| next_after(open, Rule::Group)) <= operator
            {
                break;
            }
            start = open + 1;
        }
        let right = operator + "==".len() as u32;
        let end = next_after(right, Rule::Side);
        let Assert { file: number, scope, level, .. } = assert;
        let left = {
            let _lock = self.files.lock();
            self.files.add_left_side(file, operator)
        };
        (
            Late { file: left, start, end: operator, scope, level, body: NONE, name: NONE },
            Late { file: number, start: right, end, scope, level, body: NONE, name: NONE },
        )
    }

    fn compare_again(&mut self, frame: Word, left: Late, right: Late, at: Place) -> Result<(), Failed> {
        let left = self.evaluated(frame, left)?;
        let right = self.evaluated(frame, right)?;
        self.assert_equal(left, right, at)
    }

    fn evaluated(&mut self, frame: Word, late: Late) -> Result<Word, Failed> {
        let body = self.add_body(|code| code.push_late(late));
        let thunk = self.heap.thunk(body, frame);
        self.forced(thunk)
    }

    /// Fails if two cells differ. It follows `value_eq`. `at` is the `==`.
    fn assert_equal(&mut self, x: Word, y: Word, at: Place) -> Result<(), Failed> {
        self.go_on_ahead()?;
        self.nested(|vm| vm.assert_equal_here(x, y, at))
    }

    fn assert_equal_here(&mut self, x: Word, y: Word, at: Place) -> Result<(), Failed> {
        let forced = |vm: &mut Vm, cell| vm.forced(cell).inspect_err(|_| vm.error.set_step(Step::Operand));
        let (a, b) = (forced(self, x)?, forced(self, y)?);
        let is_one_cell = x == y || a == b && self.is_one_cell(x, y);
        if is_one_cell && (is_thunk(x) || is_thunk(y)) {
            return Ok(());
        }
        if self.heap.as_number(a).is_some() && self.heap.as_number(b).is_some() {
            return if self.value_eq(a, b)? { Ok(()) } else { Err(self.differ(x, y, " with value '")) };
        }
        let kind = self.type_name(a);
        if kind != self.type_name(b) {
            return Err(self.differ(x, y, " of value '"));
        }
        match kind {
            "a set" => self.assert_equal_sets(a, b, at),
            "a list" => self.assert_equal_lists(x, y, at),
            "a function" => Err(self.failed(Class::Assert, FUNCTIONS)),
            _ if self.value_eq(a, b)? => Ok(()),
            _ => {
                let mut msg = self.unequal_values(a, b, kind.strip_prefix("a ").unwrap_or(kind));
                let is_inner = |vm: &Vm, v| vm.heap.as_path(v).map(|path| inner_path(path).is_some());
                if is_inner(self, a) != is_inner(self, b) {
                    msg = msg.text(" because their accessors are different");
                }
                Err(self.failed(Class::Assert, msg))
            }
        }
    }

    fn assert_equal_lists(&mut self, x: Word, y: Word, at: Place) -> Result<(), Failed> {
        let (a, b) = self.values_of(x, y);
        let (n, m) = (self.length(a), self.length(b));
        if n != m {
            let msg = Msg::new("list of size '").shown(n).text("' is not equal to list of size '").shown(m);
            let msg = msg.text("', left hand side is '").plain(&self.show(x));
            let msg = msg.text("', right hand side is '").plain(&self.show(y));
            return Err(self.failed(Class::Assert, msg.text("'")));
        }
        for i in 0..n {
            let result = self.assert_equal(self.heap.item(a, i), self.heap.item(b, i), at);
            self.explain_at(result, at, || Msg::new("while comparing list element ").shown(i))?;
        }
        Ok(())
    }

    fn assert_equal_sets(&mut self, a: Word, b: Word, at: Place) -> Result<(), Failed> {
        if self.is_derivation(a)?
            && self.is_derivation(b)?
            && let (Some(x), Some(y)) = (self.get(a, sym::OUT_PATH), self.get(b, sym::OUT_PATH))
        {
            let result = self.assert_equal(x, y, at);
            return self.explain_at(result, at, || {
                Msg::new("while comparing a derivation by its '").shown("outPath").text("' attribute")
            });
        }
        if self.set_size(a) != self.set_size(b) {
            let msg = Msg::new("attribute names of attribute set '").plain(&self.show(a));
            let msg = msg.text("' differs from attribute set '").plain(&self.show(b)).text("'");
            return Err(self.failed(Class::Assert, msg));
        }
        let (left, right) = (self.shape_of(a), self.shape_of(b));
        let left_order = self.order_to_assert(left)?;
        let right_order = if left == right { left_order.clone() } else { self.order_to_assert(right)? };
        for (i, j) in left_order.into_iter().zip(right_order) {
            let (name, other) = (self.shapes.names(left)[i as usize], self.shapes.names(right)[j as usize]);
            if name != other {
                return Err(self.differ_in_name(a, b, name, other));
            }
            let (x, y) = (self.slot(a, i), self.slot(b, j));
            let result = self.assert_equal(x, y, at);
            if result.is_err() {
                self.trace_compared(a, b, name, at);
            }
            result?;
        }
        Ok(())
    }

    /// The slots in the order of Nix. In another order, this would evaluate what Nix does not.
    fn order_to_assert(&mut self, shape: ShapeId) -> Result<Vec<u32>, Failed> {
        if self.knows_order() {
            return Ok(self.slot_order(shape));
        }
        let names = self.shapes.names(shape).to_vec();
        let (first, others) = self.sure_order(&names);
        if !others.is_empty() {
            self.need_order()?;
        }
        Ok(first.into_iter().map(|slot| slot as u32).collect())
    }

    fn trace_compared(&mut self, a: Word, b: Word, name: Sym, operator: Place) {
        for (set, side) in [(b, "right"), (a, "left")] {
            if let Some(at) = self.attr_place(self.origin_of(set), name) {
                self.trace(format!("where {side} hand side is"), Some(at));
            }
        }
        let name = self.quoted_name(name);
        self.trace_at(Msg::new("while comparing attribute '").bytes(&name).text("'"), operator);
    }

    fn explain_at<T>(&mut self, result: Result<T, Failed>, at: Place, text: impl FnOnce() -> Msg) -> Result<T, Failed> {
        if result.is_err() {
            self.trace_at(text(), at);
        }
        result
    }

    /// Two sets of the same size have different names.
    fn differ_in_name(&mut self, a: Word, b: Word, name: Sym, other: Sym) -> Failed {
        let is_left = self.get(b, name).is_none();
        let (name, there, here) = if is_left {
            (name, "' is contained in '", "', but not in '")
        } else {
            (other, "' is missing in '", "', but is contained in '")
        };
        let msg = Msg::new("attribute name '").bytes(&self.quoted_name(name)).text(there).plain(&self.show(a));
        let msg = msg.text(here).plain(&self.show(b)).text("'");
        self.failed(Class::Assert, msg)
    }

    fn values_of(&self, x: Word, y: Word) -> (Word, Word) {
        let value = |cell| self.heap.done(cell).expect("a value");
        (value(x), value(y))
    }

    /// `before` stands between a type and its value.
    fn differ(&mut self, x: Word, y: Word, before: &str) -> Failed {
        let (a, b) = self.values_of(x, y);
        let msg = Msg::default().bytes(&self.type_text(a)).text(before).plain(&self.show(x)).text("' is not equal to ");
        let msg = msg.bytes(&self.type_text(b)).text(before).plain(&self.show(y)).text("'");
        self.failed(Class::Assert, msg)
    }

    fn unequal_values(&mut self, a: Word, b: Word, kind: &str) -> Msg {
        let kind = if kind == "Boolean" { "boolean" } else { kind };
        let msg = Msg::new(kind).text(" '").plain(&self.show(a)).text("' is not equal to ");
        msg.text(kind).text(" '").plain(&self.show(b)).text("'")
    }
}

const FUNCTIONS: &str = "distinct functions and immediate comparisons of identical functions compare as unequal";

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn a_condition_in_the_message() {
        for (expression, text) in [
            ("assert false; 1", "false"),
            ("assert 1 < 2 && !(2 >= 1); 1", "((__lessThan 1 2) && (! (! (__lessThan 2 1))))"),
            ("assert 1 != 1; 1", "(1 != 1)"),
            ("assert (builtins.sub 2) 1 != 1; 1", "(((builtins).sub 2 1) != 1)"),
            ("assert (-1) == 1 && (2 - 1) 3; 1", "(((__sub 0 1) == 1) && (__sub 2 1 3))"),
            ("let s = { a = 1; }; in assert s ? b.\"b c\"; 1", "((s) ? b.\"b c\")"),
            (
                "assert ({ b ? [ 2.5 ], a, ... }@s: s.a or (!b)) { a = with { }; false; }; 1",
                "(({ a, b ? [ (2.5) ], ... } @ s: (s).a or ((! b))) { a = (with { }; false); })",
            ),
            (
                "assert let inherit ({ a = false; }) a; in if true then a else \"x${\"y\"}\" + 1 - 2; 1",
                "(let inherit ({ a = false; }) a; in (if true then a else (__sub ((\"x\" + \"y\") + 1) 2)))",
            ),
        ] {
            assert_eq!(eval(expression), format!("error: assertion '{text}' failed"), "{expression}");
        }
    }

    /// `skip.rs` does not look into a string that is so deep.
    #[test]
    fn strings_inside_of_strings() {
        for count in [16, 17, 40] {
            let deep = format!("{}{}", "\"${".repeat(count) + "\"a\"", "}\"".repeat(count));
            for condition in
                [format!("{deep} == \"b\""), format!("(({deep}) == \"b\")"), format!("(({deep} == (\"b\")))")]
            {
                let expected = "error: string '\"a\"' is not equal to string '\"b\"'";
                assert_eq!(eval(&format!("assert {condition}; 1")), expected, "{condition}");
            }
            assert_eq!(
                eval(&format!("assert \"b\" == ({deep}); 1")),
                "error: string '\"b\"' is not equal to string '\"a\"'"
            );
        }
    }

    #[test]
    fn the_difference_of_both_sides() {
        for (expression, expected) in [
            ("assert 1 == 2; 1", "an integer with value '1' is not equal to an integer with value '2'"),
            ("assert 1 == 1.5; 1", "an integer with value '1' is not equal to a float with value '1.5'"),
            ("assert 1 == \"a\"; 1", "an integer of value '1' is not equal to a string of value '\"a\"'"),
            ("assert \"a\" == \"b\"; 1", "string '\"a\"' is not equal to string '\"b\"'"),
            ("assert false == true; 1", "boolean 'false' is not equal to boolean 'true'"),
            ("assert /a == /b; 1", "path '/a' is not equal to path '/b'"),
            (
                "assert [ 1 ] == [ ]; 1",
                "list of size '1' is not equal to list of size '0', left hand side is '[ 1 ]', right hand side is '[ ]'",
            ),
            (
                "assert { a = 1; } == { b = 1; }; 1",
                "attribute name 'a' is contained in '{ a = 1; }', but not in '{ b = 1; }'",
            ),
            (
                "assert { a = 1; } == { }; 1",
                "attribute names of attribute set '{ a = 1; }' differs from attribute set '{ }'",
            ),
            (
                "assert (x: x) == (x: x); 1",
                "distinct functions and immediate comparisons of identical functions compare as unequal",
            ),
            ("assert (((1)) == (2)); 1", "an integer with value '1' is not equal to an integer with value '2'"),
            (
                "assert ( (1) + 1 /* ) */ == 3 ); 1",
                "an integer with value '2' is not equal to an integer with value '3'",
            ),
            ("assert ((x: x) (1) == (2)); 1", "an integer with value '1' is not equal to an integer with value '2'"),
            ("assert (!(true) == true); 1", "boolean 'false' is not equal to boolean 'true'"),
            ("assert ({ a = 1; } ? b == true); 1", "boolean 'false' is not equal to boolean 'true'"),
            (
                "assert { }.\"${\"b\"}\" or 1 == 2; 1",
                "an integer with value '1' is not equal to an integer with value '2'",
            ),
            (
                "let f = x: assert ( ( x.a == [ 3 ] ) ); x; in f { a = [ 4 ]; }",
                "an integer with value '4' is not equal to an integer with value '3'",
            ),
        ] {
            assert_eq!(eval(expression), format!("error: {expected}"), "{expression}");
        }
    }
}
