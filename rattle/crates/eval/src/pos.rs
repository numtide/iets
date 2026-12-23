//! Positions in source files.

use crate::vm::Vm;
use crate::word::FileId;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Pos {
    pub file: FileId,
    pub byte: u32,
}

/// Line and column of a byte, both from 1. The column counts bytes, as Nix does. A line ends with LF, CR LF or CR.
pub fn line_col(text: &[u8], byte: u32) -> (u32, u32) {
    let byte = (byte as usize).min(text.len());
    let is_line_end = |&at: &usize| text[at] == b'\n' || text[at] == b'\r' && text.get(at + 1) != Some(&b'\n');
    let line = (0..byte).filter(is_line_end).count() as u32 + 1;
    let start = (0..byte).rev().find(is_line_end).map_or(0, |end| end + 1);
    (line, (byte - start) as u32 + 1)
}

impl Vm {
    /// The source position of a code address.
    ///
    /// STAND-IN (team C): it needs `recompile`. `Code::unit_of` already finds the text that an address comes from.
    pub fn code_pos(&mut self, _pc: u32) -> Option<Pos> {
        None
    }

    pub fn line_col(&self, p: Pos) -> (u32, u32) {
        line_col(self.files.text(p.file), p.byte)
    }
}

#[cfg(test)]
mod tests {
    use super::line_col;

    #[test]
    fn lines_and_columns_start_at_one() {
        let text = b"ab\n\ncd";
        let all: Vec<(u32, u32)> = (0..7).map(|byte| line_col(text, byte)).collect();
        assert_eq!(all, [(1, 1), (1, 2), (1, 3), (2, 1), (3, 1), (3, 2), (3, 3)]);
    }

    #[test]
    fn a_carriage_return_ends_a_line() {
        let text = b"a\r\nb\rc";
        let all: Vec<(u32, u32)> = (0..7).map(|byte| line_col(text, byte)).collect();
        assert_eq!(all, [(1, 1), (1, 2), (1, 3), (2, 1), (2, 2), (3, 1), (3, 2)]);
    }
}
