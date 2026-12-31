//! Values as text: the output of `nix-instantiate --eval`, and values in error messages.

use std::collections::HashSet;

use crate::colors::{BLUE, CYAN, Color, FAINT, GREEN, MAGENTA, RED, paint};
use crate::error::{Failed, Place};
use crate::heap::Pending;
use crate::internal::inner_path;
use crate::lex::{class, is_class};
use crate::run::MAX_NATIVE_DEPTH;
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct PrintState {}

/// `%g` of C: 6 digits, without zeros at the end.
pub fn short_float(f: f64) -> String {
    if !f.is_finite() {
        return special_float(f);
    }
    let digits = format!("{f:.5e}");
    let (mantissa, exponent) = digits.split_once('e').expect("an exponent");
    let exponent: i32 = exponent.parse().expect("a number");
    if (-4..6).contains(&exponent) {
        return without_zeros(&format!("{f:.*}", (5 - exponent) as usize)).to_string();
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{}e{sign}{:02}", without_zeros(mantissa), exponent.abs())
}

/// `%f` of C: 6 digits after the point.
pub fn fixed_float(f: f64) -> String {
    if f.is_finite() { format!("{f:.6}") } else { special_float(f) }
}

fn special_float(f: f64) -> String {
    // The C library of macOS shows no sign for `nan`.
    let has_sign = f.is_sign_negative() && !(cfg!(target_os = "macos") && f.is_nan());
    let sign = if has_sign { "-" } else { "" };
    format!("{sign}{}", if f.is_nan() { "nan" } else { "inf" })
}

fn without_zeros(digits: &str) -> &str {
    if digits.contains('.') { digits.trim_end_matches('0').trim_end_matches('.') } else { digits }
}

/// A string literal of the Nix language.
pub fn write_string(text: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    for (i, &c) in text.iter().enumerate() {
        match c {
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', c]),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'$' if text.get(i + 1) == Some(&b'{') => out.extend_from_slice(b"\\$"),
            _ => out.push(c),
        }
    }
    out.push(b'"');
}

/// The name of an attribute, with quotes if it needs them.
pub fn write_name(name: &[u8], out: &mut Vec<u8>) {
    let is_plain = name.first().is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_')
        && name.iter().all(|&c| is_class(c, class::ID));
    let is_keyword =
        matches!(name, b"if" | b"then" | b"else" | b"assert" | b"with" | b"let" | b"in" | b"rec" | b"inherit");
    if is_plain && !is_keyword { out.extend_from_slice(name) } else { write_string(name, out) }
}

/// A path. For one in the program, it is what the user wrote.
pub fn write_path(path: &[u8], out: &mut Vec<u8>) {
    match inner_path(path) {
        Some(inner) => out.extend_from_slice(&[b"<nix", inner, b">"].concat()),
        None => out.extend_from_slice(path),
    }
}

const REPEATED: &str = "«repeated»";
const CYCLE: &str = "«potential infinite recursion»";

impl Vm {
    /// Adds a value or a cell as `nix-instantiate --eval` prints it. It forces nothing: use `deep` before, for `--strict`.
    pub fn print(&mut self, v: Word, out: &mut Vec<u8>) -> Result<(), Failed> {
        self.print_new(v, &mut HashSet::new(), out)
    }

    /// `seen` has the sets by object, and the lists by cell.
    fn print_new(&mut self, cell: Word, seen: &mut HashSet<Word>, out: &mut Vec<u8>) -> Result<(), Failed> {
        let cell = self.shared_cell(cell);
        let Some(v) = self.known_value(cell) else {
            let is_busy = self.runs(cell) && self.heap.pending(cell) == Pending::Busy;
            out.extend_from_slice(if is_busy { CYCLE } else { "<CODE>" }.as_bytes());
            return Ok(());
        };
        let is_set = self.is_set(v);
        if !is_set && !self.heap.is_list(v) {
            self.print_simple(v, out);
            return Ok(());
        }
        let is_empty = v == EMPTY_LIST || is_set && self.set_size(v) == 0;
        if !is_empty && !seen.insert(if is_set { v } else { cell }) {
            out.extend_from_slice(REPEATED.as_bytes());
            return Ok(());
        }
        self.nested(|vm| {
            out.extend_from_slice(if is_set { b"{ " } else { b"[ " });
            if is_set {
                let shape = vm.shape_of(v);
                for k in 0..vm.set_size(v) {
                    let (name, cell) = vm.nth_by_name(v, shape, k);
                    write_name(vm.syms.text(name), out);
                    out.extend_from_slice(b" = ");
                    vm.print_new(cell, seen, out)?;
                    out.extend_from_slice(b"; ");
                }
            } else {
                for i in 0..vm.length(v) {
                    vm.print_new(vm.heap.item(v, i), seen, out)?;
                    out.push(b' ');
                }
            }
            out.push(if is_set { b'}' } else { b']' });
            Ok(())
        })
    }

    fn print_simple(&self, v: Word, out: &mut Vec<u8>) {
        if self.heap.is_string(v) {
            write_string(self.text_of(v), out);
        } else if !self.print_scalar(v, out) {
            let name = match self.heap.kind(v) {
                None => "<PRIMOP>",
                Some(Kind::Pap) if is_builtin(self.innermost(v).0) => "<PRIMOP-APP>",
                Some(_) => "<LAMBDA>",
            };
            out.extend_from_slice(name.as_bytes());
        }
    }

    /// Adds a constant, a number or a path. False for another value.
    pub(crate) fn print_scalar(&self, v: Word, out: &mut Vec<u8>) -> bool {
        let text = match v {
            NULL => "null".to_string(),
            TRUE => "true".to_string(),
            FALSE => "false".to_string(),
            _ => {
                if let Some(path) = self.heap.as_path(v) {
                    write_path(path, out);
                    return true;
                }
                match (self.heap.as_int(v), self.heap.as_float(v)) {
                    (Some(i), _) => i.to_string(),
                    (_, Some(f)) => short_float(f),
                    _ => return false,
                }
            }
        };
        out.extend_from_slice(text.as_bytes());
        true
    }

    /// The function of a partial application, and how many arguments it has.
    pub(crate) fn innermost(&self, mut f: Word) -> (Word, u32) {
        let mut held = 0;
        while let Some((inner, args)) = self.heap.as_partial(f) {
            f = inner;
            held += args.len() as u32;
        }
        (f, held)
    }

    /// A value for `trace`, without limits.
    pub fn show_all(&mut self, cell: Word) -> Vec<u8> {
        self.show_with(cell, usize::MAX, usize::MAX, if is_thunk(cell) { 0 } else { cell })
    }

    /// A value for an error message: `errorPrintOptions` in N/include/nix/expr/print-options.hh.
    pub fn show(&mut self, v: Word) -> Vec<u8> {
        self.show_with(v, 10, 1024, 0)
    }

    /// The same for a value that nobody copied from its cell. A list in itself shows this.
    pub fn show_cell(&mut self, cell: Word) -> Vec<u8> {
        self.show_with(cell, 10, 1024, if is_thunk(cell) { 0 } else { cell })
    }

    /// `Value::determinePos` of Nix for a value.
    pub fn place_of_value(&mut self, v: Word) -> Place {
        if let Some(function) = self.function_of_host(v) {
            return function.at.map_or(Place::Unknown, Place::Source);
        }
        let (inner, held) = self.innermost(v);
        match self.heap.lambda(inner) {
            Some((body, _)) => Place::Argument(body, held),
            None if self.is_set(inner) => Place::Set(self.origin_of(inner), self.shape_of(inner)),
            None => Place::Unknown,
        }
    }

    fn is_scalar(&self, v: Word) -> bool {
        matches!(v, NULL | TRUE | FALSE) || self.heap.as_number(v).is_some()
    }

    fn show_function(&mut self, f: Word, out: &mut Vec<u8>) {
        if self.is_function_of_host(f) {
            return self.show_function_of_host(f, out);
        }
        let (inner, held) = self.innermost(f);
        let Some((body, _)) = self.heap.lambda(inner) else {
            let start = if held == 0 { "" } else { "partially applied " };
            return out.extend_from_slice(format!("«{start}primop {}»", self.builtin_name(inner)).as_bytes());
        };
        out.extend_from_slice("«lambda".as_bytes());
        if let Some(name) = self.function_name(body) {
            out.push(b' ');
            write_name(self.syms.text(name), out);
        }
        if let Some(pos) = self.argument_pos(body, held) {
            out.extend_from_slice(b" @ ");
            out.extend_from_slice(&self.show_pos(Some(pos)));
        }
        out.extend_from_slice("»".as_bytes());
    }

    fn show_with(&mut self, v: Word, items: usize, bytes: usize, own: Word) -> Vec<u8> {
        if self.is_helper() {
            return Vec::new();
        }
        let has_colors = items != usize::MAX;
        let mut show =
            Show { seen: HashSet::new(), own, names: 0, elements: 0, items, bytes, has_colors, out: Vec::new() };
        show.cell(self, v, 0);
        show.out
    }
}

/// `Printer` in N/print.cc, for options without `prettyIndent`: only `nix eval` and the REPL have it.
struct Show {
    seen: HashSet<Word>,
    /// The list at the start, if its cell is not known. It is not a copy, so a cell with this list in it is that cell.
    own: Word,
    /// How many names and elements are printed.
    names: usize,
    elements: usize,
    /// The limit for the depth, the names and the elements.
    items: usize,
    /// The limit for one string.
    bytes: usize,
    has_colors: bool,
    out: Vec<u8>,
}

impl Show {
    fn text(&mut self, text: &str) {
        self.out.extend_from_slice(text.as_bytes());
    }

    fn colored(&mut self, color: Color, write: impl FnOnce(&mut Vec<u8>)) {
        if self.has_colors { paint(color, &mut self.out, write) } else { write(&mut self.out) }
    }

    fn colored_text(&mut self, color: Color, text: &str) {
        self.colored(color, |out| out.extend_from_slice(text.as_bytes()));
    }

    fn elided(&mut self, count: usize, what: &str) {
        let plural = if count == 1 { "" } else { "s" };
        self.colored_text(FAINT, &format!("«{count} {what}{plural} elided»"));
    }

    fn string(&mut self, text: &[u8]) {
        let end = text.len().min(self.bytes);
        self.colored(MAGENTA, |out| write_string(&text[..end], out));
        if end < text.len() {
            self.text(" ");
            self.elided(text.len() - end, "byte");
        }
    }

    fn cell(&mut self, vm: &mut Vm, cell: Word, depth: usize) {
        if depth > MAX_NATIVE_DEPTH as usize {
            vm.fail_calls();
            return;
        }
        let cell = vm.shared_cell(cell);
        // Somebody has used the outer value.
        let used = if depth == 0 { vm.heap.done(cell) } else { None };
        let Some(v) = used.or_else(|| vm.known_value(cell)).or_else(|| vm.value_that_host_has(cell)) else {
            if vm.has_forgotten() {
                vm.note_order("a copy of the process has perhaps evaluated a part of a printed value");
            }
            let is_busy = vm.runs(cell) && vm.heap.pending(cell) == Pending::Busy && !vm.needed_itself(cell);
            let (color, text) = if is_busy { (RED, CYCLE) } else { (MAGENTA, "«thunk»") };
            return self.colored_text(color, text);
        };
        if vm.heap.is_string(v) {
            self.string(vm.text_of(v));
        } else if vm.is_set(v) {
            self.set(vm, v, depth);
        } else if vm.heap.is_list(v) {
            self.list(vm, cell, v, depth);
        } else if vm.heap.as_path(v).is_some() {
            self.colored(GREEN, |out| _ = vm.print_scalar(v, out));
        } else if vm.is_scalar(v) {
            self.colored(CYAN, |out| _ = vm.print_scalar(v, out));
        } else {
            self.function(vm, v);
        }
    }

    fn set(&mut self, vm: &mut Vm, set: Word, depth: usize) {
        if !self.seen.insert(set) {
            return self.colored_text(MAGENTA, REPEATED);
        }
        if depth >= self.items {
            return self.text("{ ... }");
        }
        self.text("{");
        let (shape, n) = (vm.shape_of(set), vm.set_size(set));
        for (done, k) in self.name_order(vm, set, shape).into_iter().enumerate() {
            self.text(" ");
            if self.names >= self.items {
                self.elided(n as usize - done, "attribute");
                break;
            }
            let (name, cell) = vm.nth_by_name(set, shape, k);
            write_name(vm.syms.text(name), &mut self.out);
            self.text(" = ");
            self.cell(vm, cell, depth + 1);
            self.text(";");
            self.names += 1;
        }
        self.text(" }");
    }

    /// With a limit, `type` and `_type` come first.
    fn name_order(&self, vm: &mut Vm, set: Word, shape: ShapeId) -> Vec<u32> {
        let mut order: Vec<u32> = (0..vm.set_size(set)).collect();
        if self.items != usize::MAX {
            let other_type = vm.syms.intern(b"_type");
            vm.shapes.order(shape, &vm.syms);
            order.sort_by_key(|&k| {
                let (name, _) = vm.shapes.nth_by_name(shape, k);
                name != sym::TYPE && name != other_type
            });
        }
        order
    }

    fn list(&mut self, vm: &mut Vm, cell: Word, list: Word, depth: usize) {
        let n = vm.length(list);
        let is_own = list == self.own && is_thunk(cell);
        if n != 0 && (is_own || !self.seen.insert(cell)) {
            return self.colored_text(MAGENTA, REPEATED);
        }
        if depth >= self.items {
            return self.text("[ ... ]");
        }
        self.text("[");
        for i in 0..n {
            self.text(" ");
            if self.elements >= self.items {
                self.elided(n - i, "item");
                break;
            }
            self.cell(vm, vm.heap.item(list, i), depth + 1);
            self.elements += 1;
        }
        self.text(" ]");
    }

    fn function(&mut self, vm: &mut Vm, f: Word) {
        self.colored(BLUE, |out| vm.show_function(f, out));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{eval, vm};

    #[test]
    fn floats() {
        for (f, short, fixed) in [
            (0.0, "0", "0.000000"),
            (1.5, "1.5", "1.500000"),
            (-0.1, "-0.1", "-0.100000"),
            (1e6, "1e+06", "1000000.000000"),
            (123456.7, "123457", "123456.700000"),
            (999999.9, "1e+06", "999999.900000"),
            (0.0001, "0.0001", "0.000100"),
            (0.00001, "1e-05", "0.000010"),
            (f64::INFINITY, "inf", "inf"),
            #[cfg(not(target_os = "macos"))]
            (-f64::NAN, "-nan", "-nan"),
            #[cfg(target_os = "macos")]
            (-f64::NAN, "nan", "nan"),
        ] {
            assert_eq!((&*short_float(f), &*fixed_float(f)), (short, fixed));
        }
    }

    #[test]
    fn values() {
        for (expression, expected) in [
            ("[ 1 [ ] { } null true ]", "[ 1 [ ] { } null true ]"),
            ("{ b = \"x\\n\\${\"; a = /p; }", "{ a = /p; b = \"x\\n\\${\"; }"),
            ("let s = { x = 1; }; in [ s s ]", "[ { x = 1; } «repeated» ]"),
            ("[ (x: x) builtins.add (builtins.add 1) ]", "[ <LAMBDA> <PRIMOP> <PRIMOP-APP> ]"),
        ] {
            assert_eq!(eval(expression), expected);
        }
    }

    #[test]
    fn values_in_errors() {
        let (_lock, mut vm) = vm();
        let value = vm.eval_text(b"{ b = 1 + 1; a = [ \"x\" ]; \"c d\" = f: f; type = 2; }", b"/");
        let value = vm.force(value);
        let shown = String::from_utf8(vm.show(value)).unwrap();
        assert_eq!(shown, "{ type = 2; a = «thunk»; b = «thunk»; \"c d\" = «thunk»; }");
        vm.deep(value).unwrap();
        let shown = String::from_utf8(vm.show(value)).unwrap();
        assert_eq!(shown, "{ type = 2; a = [ \"x\" ]; b = 2; \"c d\" = «lambda \"c d\" @ «string»:1:35»; }");
    }
}
