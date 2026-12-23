//! The text of an error, as Nix prints it: `showErrorInfo` in N/../libutil/error.cc.

use std::collections::HashSet;

use crate::builtins::BUILTINS;
use crate::code::{Code, OPERATIONS, op};
use crate::error::{CALL_SITE, Msg, Place, Step, argument_text, calling_builtin};
use crate::pos::Pos;
use crate::vm::Vm;
use crate::word::{BodyId, Sym};

/// A line of the trace, or the error itself.
struct Line {
    text: Vec<u8>,
    at: Option<Pos>,
    always: bool,
}

/// Without `--show-trace`, Nix stops when it has printed more lines than this. A position counts as a line.
const SHORT_TRACE: usize = 3;
/// So many lines that were printed before are printed again. More of them become one line.
const FEW_LINES: usize = 5;

impl Vm {
    /// The error as Nix prints it. `full` is `--show-trace`.
    pub fn report(&mut self, out: &mut Vec<u8>, full: bool) {
        let mut lines = Lines { full, lines: Vec::new(), waiting: Vec::new() };
        let error = self.error.current.clone();
        lines.add(self, error.msg.as_bytes(), error.at);
        for step in self.error.steps() {
            lines.step(self, step);
        }
        let mut lines = lines.lines.into_iter();
        let error_line = lines.next().expect("the error");
        let traces: Vec<Line> = lines.rev().filter(|line| !line.text.is_empty()).collect();

        let mut text = Vec::new();
        if !traces.is_empty() {
            self.write_traces(&traces, full, &mut text);
            text.extend_from_slice(b"\nerror: ");
        }
        text.extend_from_slice(&error_line.text);
        text.push(b'\n');
        self.write_place(error_line.at, "", &mut text);
        write_similar(&error.similar, &mut text);
        indent("error: ", &text, out);
    }

    /// The first one is the farthest from the error.
    fn write_traces(&self, lines: &[Line], full: bool, out: &mut Vec<u8>) {
        let mut seen = HashSet::new();
        let mut repeated: Vec<&Line> = Vec::new();
        let (mut printed, mut is_cut) = (0, false);
        for line in lines {
            is_cut |= !full && printed > SHORT_TRACE;
            if is_cut && !line.always {
                continue;
            }
            if !seen.insert((&line.text, line.at.map(|at| (at.file, at.byte)))) {
                repeated.push(line);
                continue;
            }
            printed += self.write_repeated(&mut repeated, out) + self.write_line(line, out);
        }
        self.write_repeated(&mut repeated, out);
        if is_cut {
            let text = "\n(stack trace truncated; use '--show-trace' to show the full, detailed trace)\n";
            out.extend_from_slice(text.as_bytes());
        }
    }

    /// The result is what it adds to the number of printed lines.
    fn write_line(&self, line: &Line, out: &mut Vec<u8>) -> usize {
        out.extend_from_slice("\n… ".as_bytes());
        out.extend_from_slice(&line.text);
        out.push(b'\n');
        1 + self.write_place(line.at, "  ", out) as usize
    }

    fn write_repeated(&self, lines: &mut Vec<&Line>, out: &mut Vec<u8>) -> usize {
        let mut positions = 0;
        if lines.len() > FEW_LINES {
            out.extend_from_slice(format!("\n({} duplicate frames omitted)\n", lines.len()).as_bytes());
        } else {
            for line in lines.iter() {
                positions += self.write_line(line, out) - 1;
            }
        }
        lines.clear();
        positions
    }

    /// False if there is no position.
    fn write_place(&self, at: Option<Pos>, indent: &str, out: &mut Vec<u8>) -> bool {
        let Some(at) = at else { return false };
        let (line, column) = self.line_col(at);
        out.extend_from_slice(format!("{indent}at ").as_bytes());
        out.extend_from_slice(&self.place_text(at));
        out.push(b':');
        write_source(self.files.text(at.file), line as usize, column as usize, out);
        out.push(b'\n');
        true
    }

    /// `FILE:LINE:COLUMN`
    pub(crate) fn place_text(&self, at: Pos) -> Vec<u8> {
        let (line, column) = self.line_col(at);
        let mut text = self.files.file(at.file).path.to_vec();
        text.extend_from_slice(format!(":{line}:{column}").as_bytes());
        text
    }

    /// The head of a function.
    ///
    /// STAND-IN (team C): `FunctionName` has no position.
    fn function_pos(&mut self, _body: BodyId) -> Option<Pos> {
        None
    }

    fn function_text(&self, body: BodyId) -> Vec<u8> {
        self.name_text(self.code.name_of(body), "anonymous lambda", "'").as_bytes().to_vec()
    }

    /// The name of a function between two quotes, or what a function without a name is called.
    pub(crate) fn name_text(&self, name: Option<Sym>, unnamed: &str, quote: &str) -> Msg {
        match name {
            Some(name) => Msg::new(quote).bytes(self.syms.text(name)).text(quote),
            None => Msg::new(unnamed),
        }
    }
}

/// The lines of a trace, from the error outward. The error is the first one.
struct Lines {
    full: bool,
    lines: Vec<Line>,
    /// The lines whose place is the next operation.
    waiting: Vec<usize>,
}

impl Lines {
    fn add(&mut self, vm: &mut Vm, text: &[u8], at: Place) {
        let position = match at {
            Place::Unknown | Place::Caller => None,
            Place::Source(position) => Some(position),
            Place::Code(pc) => vm.code_pos(pc),
            Place::Function(body) => vm.function_pos(body),
        };
        if at == Place::Caller {
            self.waiting.push(self.lines.len());
        }
        self.lines.push(Line { text: text.to_vec(), at: position, always: false });
    }

    fn step(&mut self, vm: &mut Vm, step: Step) {
        match step {
            Step::Text(index) => {
                let trace = vm.error.trace(index).clone();
                self.add(vm, trace.msg.as_bytes(), trace.at);
                self.lines.last_mut().expect("a line").always = trace.always;
            }
            Step::At(pc) => self.operation(vm, pc),
            Step::Before(end) => match operation_before(&vm.code, end) {
                Some(pc) => self.operation(vm, pc),
                None => self.place_waiting(None),
            },
            Step::Argument(builtin) => {
                self.add(vm, argument_text(builtin).unwrap_or_default().as_bytes(), Place::Unknown);
                let name = BUILTINS[builtin as usize].name;
                self.add(vm, calling_builtin(name).as_bytes(), Place::Caller);
            }
            Step::Attribute(at) => self.place_waiting(Some(at)),
            Step::Native => self.place_waiting(None),
        }
    }

    fn place_waiting(&mut self, at: Option<Pos>) {
        for line in self.waiting.drain(..) {
            self.lines[line].at = at;
            if at.is_none() && self.lines[line].text == CALL_SITE.as_bytes() {
                self.lines[line].text.clear();
            }
        }
    }

    fn operation(&mut self, vm: &mut Vm, pc: u32) {
        let at = vm.code_pos(pc);
        self.place_waiting(at);
        let Some(body) = vm.code.body_of(pc) else { return };
        if self.full && vm.code.body(body).arity != 0 {
            let text = [b"while calling ", &vm.function_text(body)[..]].concat();
            self.add(vm, &text, Place::Function(body));
            self.add(vm, CALL_SITE.as_bytes(), Place::Caller);
        }
    }
}

/// The operation that ends at this address, or the one that starts there if it runs again after a force.
fn operation_before(code: &Code, end: u32) -> Option<u32> {
    if code.word(end) & 0xFF == op::WVAR {
        return Some(end);
    }
    let mut pc = code.body(code.body_of(end)?).pc;
    while pc < end {
        let next = pc + 4 * length_at(code, pc);
        if next == end {
            return Some(pc);
        }
        pc = next;
    }
    None
}

/// The number of words of an operation.
fn length_at(code: &Code, pc: u32) -> u32 {
    let word = code.word(pc);
    let operation = OPERATIONS[(word & 0xFF) as usize];
    1 + operation.operands.len() as u32 + if operation.list { word >> 8 } else { 0 }
}

/// The line of the position and the ones beside it.
fn write_source(text: &[u8], line: usize, column: usize, out: &mut Vec<u8>) {
    let mut lines = source_lines(text).skip(line.saturating_sub(2));
    let write = |number: usize, text: Option<&[u8]>, out: &mut Vec<u8>| {
        if let Some(text) = text {
            out.extend_from_slice(format!("\n {number:5}| ").as_bytes());
            out.extend_from_slice(text);
        }
        text.is_some()
    };
    if line > 1 {
        write(line - 1, lines.next(), out);
    }
    if write(line, lines.next(), out) && column > 0 {
        out.extend_from_slice(format!("\n      |{}^", " ".repeat(column)).as_bytes());
    }
    write(line + 1, lines.next(), out);
}

/// A line ends with a line feed, a carriage return, or both.
fn source_lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest?;
        let end = text.iter().position(|&c| matches!(c, b'\r' | b'\n')).unwrap_or(text.len());
        let after = &text[end..];
        let after = after.strip_prefix(b"\r").unwrap_or(after);
        let after = after.strip_prefix(b"\n").unwrap_or(after);
        rest = if end == text.len() { None } else { Some(after) };
        Some(&text[..end])
    })
}

fn write_similar(names: &[Vec<u8>], out: &mut Vec<u8>) {
    let Some((last, others)) = names.split_last() else { return };
    out.extend_from_slice(b"Did you mean ");
    if !others.is_empty() {
        out.extend_from_slice(b"one of ");
        out.extend_from_slice(&others.join(&b", "[..]));
        out.extend_from_slice(b" or ");
    }
    out.extend_from_slice(last);
    out.extend_from_slice(b"?\n");
}

/// Puts `first` before the first line and as many spaces before the other ones. No line keeps spaces at its end.
fn indent(first: &str, text: &[u8], out: &mut Vec<u8>) {
    let spaces = " ".repeat(first.len());
    for (i, line) in text.trim_ascii_end().split(|&c| c == b'\n').enumerate() {
        let line = [if i == 0 { first } else { &spaces }.as_bytes(), line].concat();
        out.extend_from_slice(line.trim_ascii_end());
        out.push(b'\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::vm;

    fn report(expression: &str, full: bool) -> String {
        let (_lock, mut vm) = vm();
        let value = vm.eval_text(expression.as_bytes(), b"/");
        vm.deep(value).expect_err("an error");
        let mut out = Vec::new();
        vm.report(&mut out, full);
        String::from_utf8(out).expect("a text")
    }

    /// Without the lines that Nix has for the positions.
    #[test]
    fn traces() {
        for (expression, full, expected) in [
            (
                "1 ++ [ ]",
                false,
                "error:\n       … while evaluating one of the elements to concatenate\n\n       error: expected a list but found an integer: 1\n",
            ),
            (
                "let x = x; in x",
                false,
                "error:\n       … entering the infinite recursion\n\n       error: infinite recursion encountered\n",
            ),
            (
                "builtins.addErrorContext \"a\\nb\" (throw \"c\\nd\")",
                false,
                "error:\n       … a\n       b\n\n       … while calling the 'throw' builtin\n\n       error: c\n       d\n",
            ),
            (
                "{ __functor = self: x: throw \"a\"; } 1",
                true,
                "error:\n       … while calling a functor (an attribute set with a '__functor' attribute)\n\n       … while calling '__functor'\n\n       … while calling the 'throw' builtin\n\n       error: a\n",
            ),
            (
                "({ abc }: 1) { abd = 2; abc = 1; }",
                false,
                "error: function 'anonymous lambda' called with unexpected argument 'abd'\n       Did you mean abc?\n",
            ),
            (
                "{ abc = 1; abd = 1; }.abe",
                false,
                "error: attribute 'abe' missing\n       Did you mean one of abc or abd?\n",
            ),
        ] {
            assert_eq!(report(expression, full), expected, "{expression}");
        }
    }

    #[test]
    fn many_equal_lines() {
        let text = report("let f = n: if n == 0 then throw \"a\" else f (n - 1); in f 9", true);
        let expected = "error:\n       … while calling 'f'\n\n       (9 duplicate frames omitted)\n\n       … while calling the 'throw' builtin\n\n       error: a\n";
        assert_eq!(text, expected);
    }

    #[test]
    fn lines_of_a_source() {
        let mut out = Vec::new();
        write_source(b"ab\r\ncd\re\n", 2, 2, &mut out);
        assert_eq!(out, b"\n     1| ab\n     2| cd\n      |  ^\n     3| e");
        out.clear();
        write_source(b"ab", 1, 3, &mut out);
        assert_eq!(out, b"\n     1| ab\n      |   ^");
    }
}
