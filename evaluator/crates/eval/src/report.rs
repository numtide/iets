//! The text of an error, as Nix prints it: `showErrorInfo` in N/../libutil/error.cc.

use std::collections::HashSet;

use crate::builtins::BUILTINS;
use crate::builtins::messages::{self, Kept, Message, filtered};
use crate::details::operation_before;
use crate::error::{CALL_SITE, Msg, Place, Similar, Step, Trace, argument_text, calling_builtin};
use crate::pos::{Around, Pos};
use crate::settings;
use crate::vm::Vm;
use crate::word::BodyId;

/// A line of the trace, or the error itself.
pub(crate) struct Line {
    pub text: Vec<u8>,
    pub at: Option<Pos>,
    /// See `Place::Nowhere`.
    is_nowhere: bool,
    pub always: bool,
}

pub(crate) const SELECTION: &[u8] = b"while evaluating the attribute '";
/// Without `--show-trace`, Nix stops when it has printed more lines than this. A position counts as a line.
const SHORT_TRACE: usize = 3;
/// So many lines that were printed before are printed again. More of them become one line.
const FEW_LINES: usize = 5;

impl Vm {
    /// The error as Nix prints it. `full` is `--show-trace`.
    pub fn report(&mut self, out: &mut Vec<u8>, full: bool) {
        let mut lines = self.error_lines(full).into_iter();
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
        write_similar(&self.error.current.similar, &mut text);
        indent("error: ", &text, out);
    }

    /// The error, then its trace from the inside out.
    pub(crate) fn error_lines(&mut self, full: bool) -> Vec<Line> {
        let mut lines = Lines {
            full,
            lines: vec![],
            waiting: vec![],
            named: vec![],
            definitions: vec![],
            names: vec![],
            function: None,
        };
        let error = self.error.current.clone();
        lines.add(self, error.msg.as_bytes(), error.at);
        for step in self.error.steps() {
            lines.step(self, step);
        }
        lines.lines
    }

    /// The position of the current error.
    pub(crate) fn place_of_error(&mut self) -> Option<Pos> {
        self.error_lines(false).swap_remove(0).at
    }

    /// Prints a message. The caller has asked `may_print`.
    pub(crate) fn say(&mut self, message: Message) {
        self.say_held();
        self.say_now(message);
    }

    /// The main thread uses a value whose evaluation gave this message.
    pub(crate) fn say_kept(&mut self, message: &Kept) {
        if self.may_print() {
            self.say(message.message());
        }
    }

    /// As `say`, before the warnings that wait.
    pub(crate) fn say_now(&mut self, message: Message) {
        if self.is_helper() {
            return self.keep_message(message.keep());
        }
        if native::host::is_there() {
            return self.tell_host(message);
        }
        let (start, msg, at) = match message {
            Message::Trace(text) => return messages::log(&[b"trace: ", text].concat()),
            Message::Evaluation(text) => return messages::warn(text),
            Message::Plain(text) => return settings::warn(text),
            Message::Warning(msg, at) => (Vec::new(), msg, at),
            Message::WarningWhile(doing, msg, at) => (["\n… ".as_bytes(), doing, b"\n\nwarning: "].concat(), msg, at),
        };
        let mut text = [&start[..], msg, b"\n"].concat();
        self.write_place(at, "", &mut text);
        let mut out = Vec::new();
        indent("warning: ", &text, &mut out);
        messages::log_warning(chomp(&out));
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
            if !seen.insert((&line.text, line.at.map(|at| (at.file, at.byte)), line.is_nowhere)) {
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
        if !self.origins.is_below_link(self.files.file(at.file).path) {
            write_source(self.files.text(at.file), line as usize, column as usize, out);
            out.push(b'\n');
        }
        true
    }

    /// `FILE:LINE:COLUMN`
    pub(crate) fn place_text(&self, at: Pos) -> Vec<u8> {
        let (line, column) = self.line_col(at);
        let mut text = self.files.file(at.file).shown.to_vec();
        text.extend_from_slice(format!(":{line}:{column}").as_bytes());
        text
    }

    fn function_text(&mut self, body: BodyId) -> Vec<u8> {
        match self.function_name(body) {
            Some(name) => [b"'", self.syms.text(name), b"'"].concat(),
            None => b"anonymous lambda".to_vec(),
        }
    }
}

/// The texts of `gen.rs` with the colors of Nix.
fn colored(text: &[u8]) -> Msg {
    for start in [SELECTION, b"while calling the '"] {
        if let Some(rest) = text.strip_prefix(start)
            && let Some(end) = rest.iter().rposition(|&c| c == b'\'')
        {
            return Msg::default().plain(start).bytes(&rest[..end]).plain(&rest[end..]);
        }
    }
    Msg::default().plain(text)
}

/// The place of the last attribute that a selection had when an error came.
struct Definition {
    path: Vec<u8>,
    at: Pos,
    /// It is the last one of the whole path, so the selection only waited for its value.
    is_whole: bool,
    /// Nix has no line for a definition in `derivation-internal.nix`.
    is_silent: bool,
}

impl Around {
    /// The whole path, if it is a selection.
    fn path(&self) -> Option<&[u8]> {
        self.text.as_bytes().strip_prefix(SELECTION)?.strip_suffix(b"'")
    }
}

/// The definition that `Step::Defined` tells about, for the selection with this path.
fn find_definition(vm: &mut Vm, index: u32, path: &[u8]) -> Option<Definition> {
    let Trace { msg, at, .. } = vm.error.trace(index).clone();
    // In `(a.b).c` there are two selections, but the walk through the sets has seen one.
    let mut found = msg.as_bytes();
    while !path.starts_with(found) {
        found = &found[found.iter().position(|&c| c == b'.')? + 1..];
    }
    let at = vm.place_of_definition(at)?;
    let is_silent = vm.files.is_derivation_file(at.file);
    Some(Definition { path: found.to_vec(), at, is_whole: found.len() == path.len(), is_silent })
}

/// The lines of a trace, from the error outward. The error is the first one.
struct Lines {
    full: bool,
    lines: Vec<Line>,
    /// The lines whose place is the next operation, and whether a line vanishes if this has no position.
    waiting: Vec<(usize, bool)>,
    /// The lines whose place is the dynamic name that the operation takes.
    named: Vec<usize>,
    /// From `Step::Defined`, for the next operation: of the inner selections first.
    definitions: Vec<(u32, u32)>,
    /// From `Step::Name`, for the next operation.
    names: Vec<(u32, Msg)>,
    /// The first line of the last `add_function`.
    function: Option<usize>,
}

fn position_of(vm: &mut Vm, at: Place) -> Option<Pos> {
    match at {
        Place::Early => {
            vm.note_order("the place of a function that has a value now");
            None
        }
        Place::Unknown | Place::Nowhere | Place::Caller | Place::PlacedCaller | Place::Operand => None,
        Place::Source(position) => Some(position),
        Place::Code(pc) => vm.code_pos(pc),
        Place::Used(pc) => vm.used_pos(pc),
        Place::Function(body) => vm.function_pos(body),
        Place::Argument(body, i) => vm.argument_pos(body, i),
        Place::Set(origin, shape) => vm.set_place(origin, shape),
        Place::Attribute(origin, name) => vm.attr_place(origin, name),
        Place::Binding(body, name) => vm.binding_pos(body, name),
    }
}

impl Lines {
    fn add(&mut self, vm: &mut Vm, text: &[u8], at: Place) {
        let position = position_of(vm, at);
        match at {
            Place::Caller => self.waiting.push((self.lines.len(), false)),
            Place::PlacedCaller => self.waiting.push((self.lines.len(), true)),
            Place::Operand => self.named.push(self.lines.len()),
            _ => {}
        }
        self.lines.push(Line { text: text.to_vec(), at: position, is_nowhere: at == Place::Nowhere, always: false });
    }

    fn step(&mut self, vm: &mut Vm, step: Step) {
        match step {
            Step::Text(index) => {
                let trace = vm.error.trace(index).clone();
                self.add(vm, trace.msg.as_bytes(), trace.at);
                self.lines.last_mut().expect("a line").always = trace.always;
            }
            Step::Result(builtin) => {
                self.place_waiting(None);
                self.add(vm, calling_builtin(BUILTINS[builtin as usize].name).as_bytes(), Place::Caller);
            }
            Step::Defined(index, pc) => self.definitions.push((index, pc)),
            Step::Name(index) => {
                if let Trace { msg, at: Place::Code(pc), .. } = vm.error.trace(index).clone() {
                    self.names.push((pc, msg));
                }
            }
            Step::At(pc) => self.operation(vm, pc, 0),
            // The first line around an operator is that of its call.
            Step::Call(pc) => self.operation(vm, pc, 1),
            Step::Before(end) => match operation_before(&vm.code, end) {
                Some(pc) => self.operation(vm, pc, 0),
                None => self.place_waiting(None),
            },
            Step::Argument(builtin) => {
                self.place_waiting(None);
                self.add(vm, argument_text(builtin).unwrap_or_default().as_bytes(), Place::Unknown);
                let name = BUILTINS[builtin as usize].name;
                self.add(vm, calling_builtin(name).as_bytes(), Place::Caller);
            }
            Step::Attribute(at) => self.place_waiting(at),
            Step::Applied(at) => self.place_waiting(position_of(vm, at)),
            Step::Called(at) => {
                self.drop_call();
                self.place_waiting(position_of(vm, at));
            }
            Step::Operand => {}
            Step::Native => self.place_waiting(None),
        }
    }

    /// The attribute that a selection had, if its place is known.
    fn definition(&mut self, vm: &mut Vm, selection: &Around) -> Option<Definition> {
        let path = selection.path()?;
        let i = self.definitions.iter().position(|(_, pc)| selection.code.contains(pc))?;
        let (index, _) = self.definitions.remove(i);
        find_definition(vm, index, path)
    }

    /// Removes the two lines of `add_function` if they are the last ones.
    fn drop_call(&mut self) {
        if let Some(first) = self.function.filter(|first| first + 2 == self.lines.len()) {
            self.lines.truncate(first);
            self.waiting.pop();
        }
    }

    fn place_waiting(&mut self, at: Option<Pos>) {
        for (line, needs_place) in self.waiting.drain(..) {
            self.lines[line].at = at;
            if at.is_none() && needs_place {
                self.lines[line].text.clear();
            }
        }
    }

    fn operation(&mut self, vm: &mut Vm, pc: u32, not_started: usize) {
        let mut around = vm.code_traces(pc, &std::mem::take(&mut self.names));
        around.drain(..not_started);
        let definitions: Vec<_> = around.iter().map(|around| self.definition(vm, around)).collect();
        self.definitions.clear();

        // Nix forces the last value of a selection with the position of its definition.
        let of_value = definitions
            .iter()
            .flatten()
            .next()
            .filter(|definition| definition.is_whole)
            .map(|definition| definition.at);
        let at = of_value.or_else(|| vm.code_pos(pc));
        self.place_waiting(at);
        self.place_named(vm, pc);
        self.add_around(vm, &around, definitions);
        self.add_function(vm, pc);
    }

    fn place_named(&mut self, vm: &mut Vm, pc: u32) {
        if !self.named.is_empty() {
            let at = vm.used_pos(pc);
            self.named.drain(..).for_each(|line| self.lines[line].at = at);
        }
    }

    /// Adds the lines about the expressions that have the operation inside.
    fn add_around(&mut self, vm: &mut Vm, around: &[Around], definitions: Vec<Option<Definition>>) {
        for (Around { text, at, .. }, definition) in around.iter().zip(definitions) {
            if let Some(Definition { path, at, is_silent: false, .. }) = definition {
                let text = Msg::new("from the definition of '").bytes(&path).text("'");
                self.add(vm, text.as_bytes(), Place::Source(at));
            }
            self.add(vm, colored(text.as_bytes()).as_bytes(), at.map_or(Place::Unknown, Place::Source));
        }
    }

    /// Adds the lines about the call of the function that has the operation.
    fn add_function(&mut self, vm: &mut Vm, pc: u32) {
        let Some(body) = vm.code.body_of(pc) else { return };
        if self.full && vm.code.body(body).arity != 0 {
            let text = Msg::new("while calling ").bytes(&vm.function_text(body));
            self.function = Some(self.lines.len());
            self.add(vm, text.as_bytes(), Place::Function(body));
            self.add(vm, CALL_SITE.as_bytes(), Place::PlacedCaller);
        }
    }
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
    let mut rest = Some(text).filter(|text| !text.is_empty());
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

/// The names have a color, as in Nix. So spaces at the end of a name are not at the end of a line, until `log` removes the
/// color.
fn write_similar(names: &[Similar], out: &mut Vec<u8>) {
    let shown: Vec<Vec<u8>> =
        names.iter().map(|(_, name)| [b"\x1b[35;1m", &filtered(name)[..], b"\x1b[0m"].concat()).collect();
    let Some((last, others)) = shown.split_last() else { return };
    out.extend_from_slice(b"Did you mean ");
    if !others.is_empty() {
        out.extend_from_slice(b"one of ");
        out.extend_from_slice(&others.join(&b", "[..]));
        out.extend_from_slice(b" or ");
    }
    out.extend_from_slice(last);
    out.extend_from_slice(b"?\n");
}

/// `trim_ascii_end` would also take a form feed, which Nix keeps.
fn chomp(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|c| !matches!(c, b' ' | b'\n' | b'\r' | b'\t'));
    &text[..end.map_or(0, |last| last + 1)]
}

/// Puts `first` before the first line and as many spaces before the other ones. No line keeps spaces at its end.
fn indent(first: &str, text: &[u8], out: &mut Vec<u8>) {
    let spaces = " ".repeat(first.len());
    for (i, line) in chomp(text).split(|&c| c == b'\n').enumerate() {
        let line = [if i == 0 { first } else { &spaces }.as_bytes(), line].concat();
        out.extend_from_slice(chomp(&line));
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
        vm.forced(value).and_then(|value| vm.deep(value)).expect_err("an error");
        let mut out = Vec::new();
        vm.report(&mut out, full);
        String::from_utf8(filtered(&out)).expect("a text")
    }

    /// The lines without those that `gen.rs` gives: the positions, and what the code around an operation is. Lines that differ
    /// only in their position are one line.
    fn outline(text: &str) -> Vec<&str> {
        const PLACES: [&str; 4] = ["at «string»:", "… from call site", "… from the definition of ", "… where "];
        const AROUND: [&str; 5] = [
            "… in the ",
            "… in an operand of ",
            "… while selecting an attribute",
            "… while evaluating the attribute ",
            "… while evaluating a branch condition",
        ];
        let is_source = |line: &str| line.trim_start_matches(|c: char| c.is_ascii_digit()).starts_with('|');
        let is_generated = |line: &str| PLACES.iter().chain(&AROUND).any(|start| line.starts_with(start));
        let lines = text.lines().map(str::trim_start).filter(|line| !line.is_empty() && *line != "error:");
        let mut found: Vec<&str> = lines
            .filter(|line| !is_source(line) && !is_generated(line) && !line.contains(" duplicate frames omitted)"))
            .collect();
        found.dedup();
        found
    }

    /// `traces.sh` made the file. Without the positions of `gen.rs`, only the outline can be compared, and only if the
    /// text is not cut after a number of lines.
    #[test]
    fn each_error_has_the_text_of_nix() {
        let has_positions = report("1 ++ [ ]", false).contains("at «string»");
        let cases = ["\n", include_str!("cases/traces.txt")].concat();
        for case in cases.split("\n>").skip(1) {
            let (head, expected) = case.split_once('\n').expect("a case");
            let (full, expression) = (head.starts_with('>'), head.trim_start_matches(['>', ' ']));
            let text = report(expression, full);
            if has_positions {
                assert_eq!(text.trim_end(), expected.trim_end(), "{expression}");
            } else if !expected.contains("(stack trace truncated;") {
                assert_eq!(outline(&text), outline(expected), "{expression}");
            }
        }
    }

    #[test]
    fn many_equal_lines() {
        let text = report("let f = n: if n == 0 then throw \"a\" else f (n - 1); in f 9", true);
        assert!(text.contains(" duplicate frames omitted)\n"), "{text}");
        assert_eq!(outline(&text), ["… while calling 'f'", "… while calling the 'throw' builtin", "error: a"]);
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
