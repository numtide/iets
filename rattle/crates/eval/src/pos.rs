//! Positions in source files.

use std::ops::Range;

use crate::error::Msg;
use crate::lex::line_end;
use crate::skip::skip_group;
use crate::source::{BodySource, DYNAMIC_NAME, SELECTING, Within};
use crate::vm::Vm;
use crate::word::{BodyId, FileId, NONE};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Pos {
    pub file: FileId,
    pub byte: u32,
}

/// A trace of an expression that has an operation inside.
pub struct Around {
    pub text: Msg,
    pub at: Option<Pos>,
    /// The addresses of the operations of the expression.
    pub code: Range<u32>,
}

/// The first byte of each line. A line ends with LF, CR LF or CR.
pub struct Lines(Vec<u32>);

impl Lines {
    pub fn new(text: &[u8]) -> Lines {
        let mut starts = Vec::with_capacity(text.len() / 32);
        let mut at = 0;
        loop {
            starts.push(at as u32);
            at = line_end(text, at);
            if at == text.len() {
                return Lines(starts);
            }
            at += if text[at..].starts_with(b"\r\n") { 2 } else { 1 };
        }
    }

    /// Line and column of a byte, both from 1. The column counts bytes, as Nix does.
    pub fn line_col(&self, byte: u32) -> (u32, u32) {
        let line = self.0.partition_point(|&start| start <= byte);
        (line as u32, byte - self.0[line - 1] + 1)
    }
}

/// As `Lines::line_col`, for one position in a text. A byte after the end is the end.
pub fn line_col(text: &[u8], byte: u32) -> (u32, u32) {
    Lines::new(text).line_col(byte.min(text.len() as u32))
}

impl Vm {
    /// The positions of the body that has a code address, and the word offset of the address.
    fn source_at(&mut self, pc: u32) -> Option<(FileId, &BodySource, u32)> {
        let body = self.code.body_of(pc)?;
        let offset = (pc - self.code.body(body).pc) / 4;
        self.body_source(body).map(|(file, source)| (file, source, offset))
    }

    /// The source position of the operation that has the word at a code address. For an error, this is the operation that
    /// failed. `None` if Nix has no position for it.
    pub fn code_pos(&mut self, pc: u32) -> Option<Pos> {
        let (file, source, offset) = self.source_at(pc)?;
        source.at(offset).map(|byte| Pos { file, byte })
    }

    /// The same for the operation before the address. A control record has the address where the code goes on, so this is
    /// the operation that waits for a value.
    pub fn code_pos_before(&mut self, pc: u32) -> Option<Pos> {
        self.code_pos(pc.checked_sub(4)?)
    }

    /// The position of what an operation uses: the expression that gave the name to the selection at an address, such as `x` in
    /// `a.${x}`, or the `with` of the descriptor at an address. An error about it has this position.
    pub fn used_pos(&mut self, pc: u32) -> Option<Pos> {
        let (file, source, offset) = self.source_at(pc)?;
        let at = source.used.binary_search_by_key(&offset, |used| used.0).ok()?;
        Some(source.used[at].1).filter(|&byte| byte != NONE).map(|byte| Pos { file, byte })
    }

    /// Whether an operation is in the part that starts at the address `part`. See `BodySource::parts`.
    pub(crate) fn is_in_part(&mut self, part: u32, pc: u32) -> bool {
        let Some((_, source, offset)) = self.source_at(pc) else { return false };
        source.parts.iter().any(|&(first, end)| (first..end).contains(&offset) && pc - 4 * (offset - first) == part)
    }

    /// The address where the code of the function starts for the call at the address `call`.
    pub(crate) fn start_of_function(&mut self, call: u32) -> Option<u32> {
        let (_, source, offset) = self.source_at(call)?;
        let first = source.parts.iter().filter(|part| part.1 == offset).map(|part| part.0).min()?;
        Some(call - 4 * (offset - first))
    }

    /// The address of the code of the expression that a selection starts with. This code ends before the address `end`.
    pub(crate) fn start_of_selection(&mut self, end: u32) -> Option<u32> {
        let (_, source, offset) = self.source_at(end)?;
        let start = source.within.iter().find(|within| within.end == offset && within.text == SELECTING)?;
        Some(end - 4 * (offset - start.first))
    }

    /// The traces that Nix adds to an error of the operation at an address, the inner ones first. They tell about the
    /// expressions of its body that have it inside, such as "in the left operand of '=='".
    ///
    /// `known` has the values of dynamic names, by the address of the operation that takes the name.
    pub fn code_traces(&mut self, pc: u32, known: &[(u32, Msg)]) -> Vec<Around> {
        let Some((file, source, offset)) = self.source_at(pc) else { return Vec::new() };
        let around = source.within.iter().filter(|within| (within.first..within.end).contains(&offset));
        let around: Vec<Within> = around.cloned().collect();
        let start = pc - 4 * offset;
        around
            .into_iter()
            .map(|within| {
                let at = if within.byte == NONE { None } else { Some(Pos { file, byte: within.byte }) };
                let code = start + 4 * within.first..start + 4 * within.end;
                Around { text: self.trace_text(file, &within, start, known), at, code }
            })
            .collect()
    }

    /// `start` is the address of the body.
    fn trace_text(&mut self, file: FileId, within: &Within, start: u32, known: &[(u32, Msg)]) -> Msg {
        let mut parts = within.text.split(DYNAMIC_NAME);
        let mut msg = Msg::new(parts.next().unwrap_or_default());
        for (name, part) in within.names.iter().zip(parts) {
            let value = known.iter().find(|entry| entry.0 == start + 4 * name.offset);
            msg = match value {
                Some((_, value)) => msg.bytes(value.as_bytes()),
                None => msg.text("\"${").bytes(&self.name_expression(file, name.byte)).text("}\""),
            };
            msg = msg.text(part);
        }
        msg
    }

    /// The expression of a dynamic name that starts at `byte`, as Nix writes it.
    fn name_expression(&mut self, file: FileId, byte: u32) -> Vec<u8> {
        let file = self.files.file(file);
        let is_string = file.text[byte as usize] == b'"';
        let open = if is_string { byte } else { byte + 1 };
        let end = skip_group(file.text, open).unwrap_or(file.text.len() as u32);
        let span = if is_string { (open, end) } else { (open + 1, end - 1) };
        self.expression_text(file, span).unwrap_or_default()
    }

    /// The position of the function whose body runs. For `a: b: c: …`, one body takes all arguments, and Nix is in the last
    /// function then.
    pub fn function_pos(&mut self, b: BodyId) -> Option<Pos> {
        let last = (self.code.body(b).arity as u32).checked_sub(1)?;
        self.argument_pos(b, last)
    }

    /// The position of the function that takes argument `i`. A value that has `i` arguments already is this function.
    pub fn argument_pos(&mut self, b: BodyId, i: u32) -> Option<Pos> {
        let (file, source) = self.body_source(b)?;
        source.arguments.get(i as usize).map(|&byte| Pos { file, byte })
    }

    pub fn line_col(&self, p: Pos) -> (u32, u32) {
        let mut known = self.origins.lines.borrow_mut();
        known.entry(p.file).or_insert_with(|| Lines::new(self.files.text(p.file))).line_col(p.byte)
    }

    /// `FILE:LINE:COLUMN` as messages have it.
    pub fn show_pos(&self, p: Option<Pos>) -> Vec<u8> {
        let Some(p) = p else { return "«none»:0".as_bytes().to_vec() };
        let (line, column) = self.line_col(p);
        [self.files.file(p.file).shown, format!(":{line}:{column}").as_bytes()].concat()
    }

    /// Whether the text has a path. The text of `-E` has none.
    pub(crate) fn is_in_file(&self, f: FileId) -> bool {
        self.files.file(f).path.starts_with(b"/")
    }
}

#[cfg(test)]
mod tests {
    use super::line_col;

    fn all(text: &[u8]) -> Vec<(u32, u32)> {
        (0..=text.len() as u32).map(|byte| line_col(text, byte)).collect()
    }

    #[test]
    fn lines_and_columns_start_at_one() {
        assert_eq!(all(b"ab\n\ncd"), [(1, 1), (1, 2), (1, 3), (2, 1), (3, 1), (3, 2), (3, 3)]);
        assert_eq!(all(b""), [(1, 1)]);
    }

    #[test]
    fn a_carriage_return_ends_a_line() {
        assert_eq!(all(b"a\r\nb\rc"), [(1, 1), (1, 2), (1, 3), (2, 1), (2, 2), (3, 1), (3, 2)]);
    }
}
