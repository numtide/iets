//! Where code comes from.
//!
//! Code has no positions. If somebody asks for one, the unit that has the code is compiled again. This time the generator
//! has a `Trail`, which gets the source position of each operation, each name of a set and each function. The new code is
//! dropped then, because it is equal to the old one. A debug build compares both after each compile.

use crate::ahead::for_others;
use crate::code::desc::Desc;
use crate::code::*;
use crate::padded::Padded;
use crate::parse::{DYNAMIC, NodeKind, Tree, parse_at};
use crate::pos::Pos;
use crate::print::write_name;
use crate::skip::skip_group;
use crate::sym::Syms;
use crate::vm::Vm;
use crate::word::*;

/// A position in the text of a unit. `NONE` means that Nix has no position there.
pub type Byte = u32;

/// A trace that Nix adds to each error of the operations from `first` to `end`, which are word offsets in the body.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Within {
    pub first: u32,
    pub end: u32,
    pub text: String,
    pub byte: Byte,
    /// What the characters `DYNAMIC_NAME` in the text stand for.
    pub names: Vec<DynamicName>,
}

/// A name such as `${b}` in the path of a selection.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DynamicName {
    /// The word offset of the operation that takes the name.
    pub offset: u32,
    /// The `${` or the quote where it starts.
    pub byte: Byte,
}

pub const WHOLE_SET: Sym = NONE;

pub const DYNAMIC_NAME: char = '\0';

/// The trace for the expression that a selection starts with.
pub(crate) const SELECTING: &str = "while selecting an attribute";

/// The positions of one body.
#[derive(Clone, Default, Debug)]
pub struct BodySource {
    pub body: BodyId,
    /// The word offset of each operation, and its position.
    pub marks: Vec<(u32, Byte)>,
    /// The positions of what operations use: for the word offset of an operation with a dynamic name, the expression of the
    /// name, and for a descriptor of `WVAR` the `with`.
    pub used: Vec<(u32, Byte)>,
    /// The inner ones come first.
    pub within: Vec<Within>,
    /// The word offsets where the function of each call starts and ends.
    pub functions: Vec<(u32, u32)>,
    /// For a function: the start of `a: …` for each argument that this body takes.
    pub arguments: Vec<Byte>,
    /// The names of its set pattern, in the order of `Form::names`.
    pub formals: Vec<Byte>,
}

/// The positions of one unit.
#[derive(Default)]
pub struct UnitSource {
    unit: u32,
    /// By body number.
    bodies: Vec<BodySource>,
    /// The names of all sets, by number of the set and symbol. The name `WHOLE_SET` is the set itself.
    names: Vec<(LitId, Sym, Byte)>,
    /// The names in sets that have a thunk as their value, by its body.
    bindings: Vec<(BodyId, Sym, Byte)>,
}

impl UnitSource {
    fn binding(&self, b: BodyId, name: Sym) -> Option<Byte> {
        let at = self.bindings.binary_search_by_key(&(b, name), |entry| (entry.0, entry.1)).ok()?;
        Some(self.bindings[at].2)
    }

    pub fn body(&self, b: BodyId) -> Option<&BodySource> {
        self.bodies.binary_search_by_key(&b, |source| source.body).ok().map(|at| &self.bodies[at])
    }

    pub fn name(&self, literal: LitId, name: Sym) -> Option<Byte> {
        let at = self.names.binary_search_by_key(&(literal, name), |entry| (entry.0, entry.1)).ok()?;
        Some(self.names[at].2)
    }
}

impl BodySource {
    /// The position of the operation that has the word at `offset`.
    pub fn at(&self, offset: u32) -> Option<Byte> {
        let after = self.marks.partition_point(|mark| mark.0 <= offset);
        self.marks.get(after.checked_sub(1)?).map(|mark| mark.1).filter(|&byte| byte != NONE)
    }
}

/// What the generator notes while it compiles a unit again.
pub(crate) struct Trail {
    found: UnitSource,
    /// The old numbers of the first body and the first set, minus the new ones.
    body_shift: u32,
    lit_shift: u32,
    /// Of the bodies that are not complete. The offsets count from the start of `Gen::words`.
    marks: Vec<(u32, Byte)>,
    used: Vec<(u32, Byte)>,
    within: Vec<Within>,
    functions: Vec<(u32, u32)>,
}

impl Trail {
    pub fn new(number: u32, unit: &Unit, now: &Ends) -> Trail {
        Trail {
            found: UnitSource { unit: number, ..UnitSource::default() },
            body_shift: unit.body.wrapping_sub(now[table::BODIES]),
            lit_shift: unit.lit.wrapping_sub(now[table::LITS]),
            marks: Vec::new(),
            used: Vec::new(),
            within: Vec::new(),
            functions: Vec::new(),
        }
    }

    pub fn mark(&mut self, offset: usize, byte: Byte) {
        self.marks.push((offset as u32, byte));
    }

    pub fn used(&mut self, offset: usize, byte: Byte) {
        self.used.push((offset as u32, byte));
    }

    pub fn within(&mut self, first: usize, end: usize, text: String, byte: Byte, names: Vec<DynamicName>) {
        self.within.push(Within { first: first as u32, end: end as u32, text, byte, names });
    }

    pub fn function(&mut self, first: usize, end: usize) {
        self.functions.push((first as u32, end as u32));
    }

    /// Ends a body that starts at word `start`. `new` is its number in this compile.
    pub fn end_body(&mut self, start: usize, new: BodyId, arguments: Vec<Byte>, formals: Vec<Byte>) {
        self.end_known(start, new.wrapping_add(self.body_shift), arguments, formals);
    }

    /// As `end_body`, with the old number of the body.
    pub fn end_known(&mut self, start: usize, body: BodyId, arguments: Vec<Byte>, formals: Vec<Byte>) {
        let start = start as u32;
        let marks = split_from(&mut self.marks, start);
        let used = split_from(&mut self.used, start);
        let first = self.within.iter().rposition(|within| within.first < start).map_or(0, |last| last + 1);
        let mut within = self.within.split_off(first);
        for within in &mut within {
            (within.first, within.end) = (within.first - start, within.end - start);
            within.names.iter_mut().for_each(|name| name.offset -= start);
        }
        let first = self.functions.iter().rposition(|function| function.0 < start).map_or(0, |last| last + 1);
        let mut functions = self.functions.split_off(first);
        functions.iter_mut().for_each(|function| *function = (function.0 - start, function.1 - start));
        self.found.bodies.push(BodySource { body, marks, used, within, functions, arguments, formals });
    }

    pub fn name(&mut self, literal: LitId, name: Sym, byte: Byte) {
        self.found.names.push((literal.wrapping_add(self.lit_shift), name, byte));
    }

    pub fn binding(&mut self, new: BodyId, name: Sym, byte: Byte) {
        self.found.bindings.push((new.wrapping_add(self.body_shift), name, byte));
    }

    pub fn end(mut self) -> UnitSource {
        self.found.bindings.sort_unstable();
        self.found.bodies.sort_unstable_by_key(|source| source.body);
        self.found.names.sort_unstable();
        self.found
    }
}

/// Removes the entries from offset `start` on. They count from there then.
fn split_from(entries: &mut Vec<(u32, Byte)>, start: u32) -> Vec<(u32, Byte)> {
    let mut rest = entries.split_off(entries.partition_point(|entry| entry.0 < start));
    rest.iter_mut().for_each(|entry| entry.0 -= start);
    rest
}

/// `Expr::getPos` of N/nixexpr.hh. Literals and `let` have no position there.
pub(crate) fn position_of(tree: &Tree, text: Padded, n: u32) -> Byte {
    let node = tree.node(n);
    match node.kind {
        NodeKind::Int | NodeKind::Float | NodeKind::Text | NodeKind::LongText | NodeKind::Path | NodeKind::Let => NONE,
        NodeKind::Not | NodeKind::Has => position_of(tree, text, node.a),
        NodeKind::Late => {
            let mut late = Tree::new();
            // Without a folder, a relative path is an error. Only its position counts here.
            let read = for_others(|| parse_at(text, node.a, node.b, &mut Syms::new(), b"/", &mut late));
            read.map_or(NONE, |()| position_of(&late, text, late.root))
        }
        NodeKind::List if node.b == 0 => NONE,
        NodeKind::List => position_of(tree, text, tree.extra[node.a as usize]),
        // The first part of the string, not the quote. An indented string has the position of its start.
        NodeKind::Interpolation if text[node.at as usize] == b'"' => node.at + 1,
        _ => node.at,
    }
}

/// The first byte of an expression that ends before `end`, with the parentheses around it. The node of a binary operator
/// has the position of the operator, and parentheses have no node.
pub(crate) fn start_of(tree: &Tree, text: Padded, n: u32, end: u32) -> Byte {
    let node = tree.node(n);
    let is_binary = (NodeKind::Equal as u32..=NodeKind::Concat as u32).contains(&(node.kind as u32));
    let has_left_side = is_binary || node.kind == NodeKind::Has;
    let mut start = if has_left_side { start_of(tree, text, node.a, node.at) } else { node.at };
    loop {
        let before = text[..start as usize].trim_ascii_end();
        let open = before.len() as u32;
        if !before.ends_with(b"(") || skip_group(text, open - 1).is_none_or(|close| close > end) {
            return start;
        }
        start = open - 1;
    }
}

/// The `${` before the expression of an interpolation.
pub(crate) fn interpolation_of(tree: &Tree, text: Padded, n: u32) -> Byte {
    let start = start_of(tree, text, n, NONE) as usize;
    text[..start].windows(2).rposition(|two| two == b"${").map_or(NONE, |at| at as u32)
}

impl Vm {
    /// The positions of the code of a unit. The last answers are kept.
    pub(crate) fn source_of(&mut self, unit: u32) -> &UnitSource {
        const KEPT: usize = 16;
        let known = &self.parser.known_units;
        let at = known.iter().position(|source| source.unit == unit).unwrap_or_else(|| {
            let source = if self.code.units.get(unit).of.file == NONE {
                UnitSource { unit, ..UnitSource::default() }
            } else {
                self.compile_again(unit, |_, _| {})
            };
            let known = &mut self.parser.known_units;
            known.truncate(KEPT - 1);
            known.insert(0, source);
            0
        });
        &self.parser.known_units[at]
    }

    /// The positions of a body, and the unit that has it.
    pub fn body_source(&mut self, b: BodyId) -> Option<(FileId, &BodySource)> {
        let pc = self.code.body(b).pc;
        let unit = self.code.unit_of(pc)?;
        let file = self.code.units.get(unit).of.file;
        self.source_of(unit).body(b).map(|source| (file, source))
    }

    /// The definition of a name in a set, if its value is a thunk with this body.
    pub(crate) fn binding_pos(&mut self, b: BodyId, name: Sym) -> Option<Pos> {
        let unit = self.code.unit_of_body(b)?;
        let file = self.code.units.get(unit).of.file;
        self.source_of(unit).binding(b, name).map(|byte| Pos { file, byte })
    }

    /// Compares the last unit of this thread with the code that a second compile gives.
    pub(crate) fn check_second_compile(&mut self, number: u32) {
        let unit = self.code.units.get(number);
        self.compile_new_again(number, |vm, second| {
            let first = vm.generator.first;
            let starts = (Code::address(first[table::WORDS]), first[table::BODIES], first[table::LITS]);
            let is_here = same("unit", (unit.pc, unit.body, unit.lit), starts);
            if let Err(error) = is_here.and_then(|()| vm.compare_units(&unit, second)) {
                let path = String::from_utf8_lossy(vm.files.file(unit.of.file).path);
                panic!("{path}, late {}: the second compile is different: {error}", unit.of.late as i32);
            }
        });
    }
}

/// Compares the code of a unit with a second compile of it, which starts at `second` in all tables.
struct Compare<'v> {
    vm: &'v Vm,
    unit: &'v Unit,
    second: &'v Ends,
}

type Check = Result<(), String>;

fn same<T: PartialEq + std::fmt::Debug>(what: &str, a: T, b: T) -> Check {
    if a == b { Ok(()) } else { Err(format!("{what}: {a:?} and {b:?}")) }
}

impl Vm {
    pub(crate) fn compare_units(&self, unit: &Unit, second: &Ends) -> Check {
        Compare { vm: self, unit, second }.run()
    }

    fn same_constant(&self, a: Word, b: Word) -> bool {
        if a == b {
            return true;
        }
        let heap = &self.heap;
        let same_text = || heap.text_of_object(a) == heap.text_of_object(b);
        match (heap.kind(a), heap.kind(b)) {
            (Some(Kind::Str), Some(Kind::Str)) | (Some(Kind::Path), Some(Kind::Path)) => same_text(),
            (Some(Kind::Float), Some(Kind::Float)) => {
                heap.as_float(a).map(f64::to_bits) == heap.as_float(b).map(f64::to_bits)
            }
            (Some(Kind::Big), Some(Kind::Big)) => heap.as_int(a) == heap.as_int(b),
            _ => false,
        }
    }
}

impl Compare<'_> {
    fn run(&self) -> Check {
        let (code, unit) = (&self.vm.code, self.unit);
        let (first, second) = (unit.pc, Code::address(self.second[table::WORDS]));
        let mut offset = 0;
        while second + offset < code.end() {
            let length = self.operation(first + offset, second + offset);
            offset += length.map_err(|error| format!("word {}: {error}", offset / 4))?;
        }
        let counts = code.ends();
        let count = |table: usize| counts[table] - self.second[table];
        same("bodies", unit.body_end - unit.body, count(table::BODIES))?;
        (0..count(table::BODIES)).try_for_each(|i| self.body(i))?;
        same("late values", unit.late_end - unit.late, count(table::LATES))?;
        (0..count(table::LATES)).try_for_each(|i| self.late(i))?;
        same("scopes", unit.scope_end - unit.scope, count(table::SCOPES))?;
        (0..count(table::SCOPES)).try_for_each(|i| self.scope(i))
    }

    fn first(&self, table: usize) -> u32 {
        match table {
            table::BODIES => self.unit.body,
            table::LITS => self.unit.lit,
            table::LATES => self.unit.late,
            table::SCOPES => self.unit.scope,
            _ => unreachable!("a unit does not say where its entries of table {table} start"),
        }
    }

    /// The numbers of entry `i` in both compiles.
    fn both(&self, table: usize, i: u32) -> (u32, u32) {
        (self.first(table) + i, self.second[table] + i)
    }

    /// Whether two numbers mean the same entry of the unit.
    fn same_entry(&self, what: &str, table: usize, a: u32, b: u32) -> Check {
        same(what, a.wrapping_sub(self.first(table)), b.wrapping_sub(self.second[table]))
    }

    /// The length of the operation in bytes.
    fn operation(&self, a: u32, b: u32) -> Result<u32, String> {
        let code = &self.vm.code;
        same("operation", code.word(a) & 0xFF, code.word(b) & 0xFF)?;
        let ((operation, arg_a, operands_a), (_, arg_b, operands_b)) = (code.decode(a), code.decode(b));
        match operation.arg {
            Arg::Literal => self.literal(arg_a, arg_b)?,
            Arg::Late => self.same_entry("late value", table::LATES, arg_a, arg_b)?,
            Arg::Assert => same("assert", code.asserts.get(arg_a).at, code.asserts.get(arg_b).at)?,
            // A second compile makes no origins.
            Arg::Origin => {}
            _ => same(operation.name, arg_a, arg_b)?,
        }
        for (i, (&a, &b)) in operands_a.iter().zip(&operands_b).enumerate() {
            match operation.operands.get(i).copied().unwrap_or(Operand::Desc) {
                Operand::Desc => self.descriptor(a, b)?,
                // Each operation has its own one.
                Operand::Cache => {}
                Operand::Word if self.vm.same_constant(a, b) => {}
                _ => same(operation.name, a, b)?,
            }
        }
        Ok(4 * (1 + operands_a.len() as u32))
    }

    fn descriptor(&self, a: u32, b: u32) -> Check {
        let code = &self.vm.code;
        match (desc::read(a), desc::read(b)) {
            (Desc::Thunk(a), Desc::Thunk(b)) | (Desc::Function(a), Desc::Function(b)) => {
                self.same_entry("body", table::BODIES, a, b)
            }
            (Desc::Constant(a), Desc::Constant(b)) if self.vm.same_constant(code.consts.get(a), code.consts.get(b)) => {
                Ok(())
            }
            (Desc::WideLocal(a), Desc::WideLocal(b)) => {
                same("slot", (code.descs.get(a), code.descs.get(a + 1)), (code.descs.get(b), code.descs.get(b + 1)))
            }
            (a, b) => same("descriptor", a, b),
        }
    }

    fn literal(&self, a: LitId, b: LitId) -> Check {
        let code = &self.vm.code;
        self.same_entry("set", table::LITS, a, b)?;
        let (a, b) = (code.lits.get(a), code.lits.get(b));
        same("names", (a.shape, a.n), (b.shape, b.n))?;
        (0..a.n).try_for_each(|i| self.descriptor(code.descs.get(a.desc + i), code.descs.get(b.desc + i)))
    }

    fn body(&self, i: u32) -> Check {
        let code = &self.vm.code;
        let (first, second) = self.both(table::BODIES, i);
        let (a, b) = (code.body(first), code.body(second));
        same("body", (a.header, a.arity, a.in_heap), (b.header, b.arity, b.in_heap))?;
        // The code of a late value is in a unit of its own.
        if code.word(b.pc) & 0xFF != op::LATE {
            same("start of a body", a.pc - self.unit.pc, b.pc - Code::address(self.second[table::WORDS]))?;
        }
        let name = code.name_between(self.second[table::NAMES], code.names.len(), second);
        same("name", code.first_name_of(first), name)?;
        if a.form == NONE || b.form == NONE {
            return same("form", a.form, b.form);
        }
        let (a, b) = (code.form(a.form), code.form(b.form));
        same("form", (a.names, a.ellipsis), (b.names, b.ellipsis))?;
        a.defaults
            .iter()
            .zip(b.defaults)
            .try_for_each(|(&a, &b)| if a == NONE || b == NONE { same("default", a, b) } else { self.descriptor(a, b) })
    }

    fn late(&self, i: u32) -> Check {
        let code = &self.vm.code;
        let (a, b) = self.both(table::LATES, i);
        let (a, b) = (code.lates.get(a), code.lates.get(b));
        same("late value", (a.start, a.end, a.level), (b.start, b.end, b.level))?;
        same("name of a late value", a.name, b.name)?;
        self.same_entry("body", table::BODIES, a.body, b.body)?;
        self.scope_number(a.scope, b.scope)
    }

    fn scope_number(&self, a: u32, b: u32) -> Check {
        let (first, second) = self.both(table::SCOPES, 0);
        let is_new = (second..self.vm.code.scopes.len()).contains(&b);
        same("scope", a, if is_new { b - second + first } else { b })
    }

    fn scope(&self, i: u32) -> Check {
        let code = &self.vm.code;
        let (a, b) = self.both(table::SCOPES, i);
        let (a, b) = (code.scopes.get(a), code.scopes.get(b));
        self.scope_number(a.parent, b.parent)?;
        same("level", a.level, b.level)?;
        if a.first == NONE || b.first == NONE {
            return same("with", (a.first, a.end), (b.first, b.end));
        }
        same("number of names", a.end - a.first, b.end - b.first)?;
        (0..a.end - a.first)
            .try_for_each(|i| same("name", code.scope_names.get(a.first + i), code.scope_names.get(b.first + i)))
    }
}

/// The text of a trace about `a.b.c`.
pub(crate) fn selection_text(syms: &Syms, names: &[u32]) -> String {
    let show = |&name: &u32| {
        if name & DYNAMIC != 0 {
            return DYNAMIC_NAME.to_string();
        }
        let mut text = Vec::new();
        write_name(syms.text(name), &mut text);
        String::from_utf8_lossy(&text).into_owned()
    };
    format!("while evaluating the attribute '{}'", names.iter().map(show).collect::<Vec<_>>().join("."))
}

#[cfg(test)]
mod tests {
    use crate::testing::vm;
    use crate::vm::Vm;

    /// The address of the first operation with this name.
    fn compile(vm: &mut Vm, text: &str, operation: &str) -> u32 {
        vm.options.late = false;
        vm.eval_text(text.as_bytes(), b"/");
        let unit = vm.code.units.len() - 1;
        for body in vm.code.bodies_of(unit) {
            let shown = vm.show_body(body);
            let mut lines = shown.lines().map(|line| line.split_whitespace());
            if let Some(mut line) = lines.find(|line| line.clone().nth(1) == Some(operation)) {
                let offset: u32 = line.next().and_then(|offset| offset.parse().ok()).expect("an offset");
                return vm.code.body(body).pc + 4 * offset;
            }
        }
        panic!("no {operation} in {text}");
    }

    /// The source from the position of an operation, and the traces around it.
    fn found(text: &str, operation: &str) -> (String, Vec<String>) {
        let (_lock, mut vm) = vm();
        let pc = compile(&mut vm, text, operation);
        let source = vm.code_pos(pc).map_or("", |at| &text[at.byte as usize..]).to_string();
        let texts = vm.code_traces(pc, &[]).into_iter();
        (source, texts.map(|around| String::from_utf8_lossy(around.text.as_bytes()).into_owned()).collect())
    }

    /// The check after each compile must accept the origins of dynamic names.
    #[cfg(debug_assertions)]
    #[test]
    fn late_values_with_dynamic_names() {
        let (_lock, mut vm) = vm();
        let value = format!("{{ a = [ {} ]; }}", "x ".repeat(2000));
        vm.eval_text(format!("x: {{ ${{x}} = {value}; b.${{x}} = {value}; }}").as_bytes(), b"/");
        assert!(vm.code.lates.len() >= 2);
    }

    /// The positions and the traces of `nix-instantiate --show-trace`.
    #[test]
    fn positions_and_traces() {
        let cases: [(&str, &str, &str, &[&str]); 19] = [
            ("f: f 1 2", "CALL", "f 1 2", &[]),
            ("f: (f) 1", "CALL", "(f) 1", &[]),
            ("x: (x.a.b) + 1", "SEL", "x.a.b) + 1", &["while evaluating the attribute 'a.b'", "in an operand of '+'"]),
            ("x: 1 - x.a.b * 2", "SUB", "- x.a.b * 2", &["while calling the 'sub' builtin"]),
            ("x: -x", "SUB", "-x", &["while calling the 'sub' builtin"]),
            ("x: 1 - x", "LOC", "", &["while calling the 'sub' builtin"]),
            ("x: 1 == x", "LOC", "x", &["in the right operand of '=='"]),
            ("x: x + 1", "ADD", "1", &[]),
            ("x: x // (x ++ [ ])", "LCAT", "++ [ ])", &["in the right operand of '//'"]),
            ("x: { } // x // x", "LOC", "x", &["in the right operand of '//'"]),
            ("x: if x then 1 else 2", "JF", "x then 1 else 2", &["while evaluating a branch condition"]),
            ("x: assert x; 1", "JT", "x; 1", &["in the condition of the assert statement"]),
            ("x: 2 >= x", "JLT", ">= x", &["while calling the 'lessThan' builtin", "in the argument of '!'"]),
            ("x: x > 2", "JNLT", "> 2", &["while calling the 'lessThan' builtin"]),
            ("x: x && 1 == 2", "JF", "x && 1 == 2", &["in the left operand of '&&'"]),
            ("x: \"a${x}\"", "PUSHS", "${x}\"", &[]),
            ("x: ''a${x}''", "LOC", "x}''", &["in an operand of '+'"]),
            ("x: /a/${x}", "CATP", "/a/${x}", &[]),
            ("x: { ${x} = 1; }", "ADYN", "${x} = 1; }", &[]),
        ];
        for (text, operation, source, traces) in cases {
            let (at, around) = found(text, operation);
            assert_eq!((&at[..], around), (source, traces.iter().map(|text| text.to_string()).collect()), "{text}");
        }
    }

    #[test]
    fn functions_and_their_arguments() {
        let (_lock, mut vm) = vm();
        let text = b"let f = a: { b, c ? 1 }: d: a; in f";
        let function = vm.eval_text(text, b"/");
        let function = vm.force(function);
        let (body, _) = vm.heap.lambda(function).expect("a function");
        let mut starts = Vec::new();
        for i in 0..vm.code.body(body).arity as u32 {
            starts.push(vm.argument_pos(body, i).expect("a position").byte);
        }
        assert_eq!(starts, [8]);
        assert_eq!(vm.function_pos(body).map(|at| at.byte), Some(8));
        let plain = vm.eval_text(b"let g = a: b: c: a; in g", b"/");
        let plain = vm.force(plain);
        let (body, _) = vm.heap.lambda(plain).expect("a function");
        assert_eq!(vm.function_pos(body).map(|at| at.byte), Some(14));
        assert_eq!(vm.argument_pos(body, 1).map(|at| at.byte), Some(11));
    }

    #[test]
    fn names_of_selections() {
        let cases = [
            ("x: y: { }.a.${x}", "SELD", Some("x}")),
            ("x: y: { }.${x + y} or 1", "SELDOR", Some("+ y} or 1")),
            ("x: y: y ? a.${x.b}", "JHASD", Some("x.b}")),
            ("x: y: y ? a.${1}", "JHASD", None),
        ];
        for (text, operation, expected) in cases {
            let (_lock, mut vm) = vm();
            let pc = compile(&mut vm, text, operation);
            assert_eq!(vm.used_pos(pc).map(|at| &text[at.byte as usize..]), expected, "{text}");
        }
    }
}
