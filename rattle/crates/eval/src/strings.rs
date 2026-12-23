//! The inside of strings, as N/lexer.l cuts it, and the indentation of `''…''`.

use crate::lex::Lexer;
use crate::skip::indented_mark;

pub fn unescape(c: u8) -> u8 {
    match c {
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        c => c,
    }
}

/// The end of the next text token of `"…"`. It is `at` if no text starts there.
pub fn text_end(lexer: &Lexer, mut at: usize) -> usize {
    let size = lexer.text.len();
    while at < size {
        let length = match (lexer.text[at], lexer.byte(at + 1)) {
            (b'"', _) | (b'$', b'{') => return at,
            (b'$', b'"') => return at + 1,
            (b'$', b'\\') => 3,
            (b'$' | b'\\', _) => 2,
            _ => 1,
        };
        if at + length > size {
            return at;
        }
        at += length;
    }
    at
}

/// The meaning of a text token of `"…"`, and whether it has a zero byte. Nix does not see one after a backslash.
pub fn unescaped(raw: &[u8]) -> (Vec<u8>, bool) {
    let mut text = Vec::with_capacity(raw.len());
    let (mut at, mut has_zero) = (0, false);
    while at < raw.len() {
        let (c, next) = (raw[at], raw.get(at + 1).copied());
        at += 1;
        match (c, next) {
            (b'\\', Some(next)) => {
                text.push(unescape(next));
                at += 1;
            }
            (b'\r', _) => {
                text.push(b'\n');
                at += (next == Some(b'\n')) as usize;
            }
            _ => {
                has_zero |= c == 0;
                text.push(c);
            }
        }
    }
    (text, has_zero)
}

/// A token inside of `''…''`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Indented {
    /// A part of the source text. Only its spaces count as indentation.
    Plain,
    Escaped(&'static [u8]),
    Byte(u8),
    /// `${`
    Open,
    /// `''`
    Close,
    /// The text ends, or a zero byte is here.
    End,
}

/// The token of `''…''` that starts here, and its end.
#[inline(always)]
pub fn indented_token(lexer: &Lexer, start: usize) -> (Indented, usize) {
    let text = lexer.text;
    let mut at = start;
    loop {
        at = indented_mark(text, at);
        let (this, second, third) = (lexer.byte(at), lexer.byte(at + 1), lexer.byte(at + 2));
        // Pairs that stay a part of the plain text.
        let is_plain_pair = match this {
            b'$' => !matches!(second, b'{' | b'\''),
            b'\'' => !matches!(second, b'\'' | b'$'),
            _ => false,
        };
        // The second byte can be a zero byte, which the caller has to see.
        if is_plain_pair && at + 1 < text.len() {
            at += if second == 0 { 1 } else { 2 };
            continue;
        }
        if at > start {
            return (Indented::Plain, at);
        }
        return match (this, second, third) {
            (0, ..) => (Indented::End, at),
            (b'$', b'{', _) => (Indented::Open, at + 2),
            (b'$', ..) => (Indented::Escaped(b"$"), at + 1),
            (_, b'\'', b'$') => (Indented::Escaped(b"$"), at + 3),
            (_, b'\'', b'\'') => (Indented::Escaped(b"''"), at + 3),
            (_, b'\'', b'\\') if at + 3 < text.len() => (Indented::Byte(unescape(text[at + 3])), at + 4),
            (_, b'\'', _) => (Indented::Close, at + 2),
            _ => (Indented::Escaped(b"'"), at + 1),
        };
    }
}

/// The start of the first token after `''`: the rest of the first line does not count if it has only spaces.
pub fn indented_start(lexer: &Lexer, quotes_end: usize) -> usize {
    let mut at = quotes_end;
    while lexer.byte(at) == b' ' {
        at += 1;
    }
    if lexer.byte(at) == b'\n' { at + 1 } else { quotes_end }
}

/// A part of `''…''`. The number of a value has a meaning only for the caller.
#[derive(Clone, Copy, Debug)]
pub enum Piece {
    /// From one byte of the source to another one.
    Plain(u32, u32),
    Escaped(&'static [u8]),
    Byte(u8),
    Value(u32),
}

/// `ParserState::stripIndentation`: calls `value` for each value and `string` for each text that is not empty.
///
/// Two texts in a row stay two calls.
pub fn strip_indentation(text: &[u8], pieces: &[Piece], mut part: impl FnMut(Part)) {
    let mut line = Line { is_start: true, dropped: 0, indentation: common_indentation(text, pieces) };
    let mut bytes = Vec::new();
    for (i, piece) in pieces.iter().enumerate() {
        bytes.clear();
        match *piece {
            Piece::Value(value) => {
                (line.is_start, line.dropped) = (false, 0);
                part(Part::Value(value));
                continue;
            }
            Piece::Plain(start, end) => line.trim(&text[start as usize..end as usize], &mut bytes),
            Piece::Escaped(escaped) => line.trim(escaped, &mut bytes),
            Piece::Byte(c) => line.trim(&[c], &mut bytes),
        }
        if i + 1 == pieces.len() {
            drop_last_spaces(&mut bytes);
        }
        if !bytes.is_empty() {
            part(Part::Text(&bytes));
        }
    }
}

pub enum Part<'b> {
    Text(&'b [u8]),
    Value(u32),
}

fn common_indentation(text: &[u8], pieces: &[Piece]) -> usize {
    let (mut lowest, mut current, mut is_start) = (usize::MAX, 0, true);
    for piece in pieces {
        let Piece::Plain(start, end) = *piece else {
            if is_start {
                is_start = false;
                lowest = lowest.min(current);
            }
            continue;
        };
        for &c in &text[start as usize..end as usize] {
            match c {
                b'\n' => (is_start, current) = (true, 0),
                b' ' if is_start => current += 1,
                _ if is_start => {
                    is_start = false;
                    lowest = lowest.min(current);
                }
                _ => {}
            }
        }
    }
    lowest
}

struct Line {
    /// Only spaces came since the last newline.
    is_start: bool,
    dropped: usize,
    indentation: usize,
}

impl Line {
    fn trim(&mut self, text: &[u8], out: &mut Vec<u8>) {
        for &c in text {
            if self.is_start {
                if c == b' ' {
                    self.dropped += 1;
                    if self.dropped <= self.indentation {
                        continue;
                    }
                } else {
                    self.dropped = 0;
                    self.is_start = c == b'\n';
                }
            } else if c == b'\n' {
                self.is_start = true;
            }
            out.push(c);
        }
    }
}

/// Removes the spaces after the last newline, if nothing else is there.
fn drop_last_spaces(bytes: &mut Vec<u8>) {
    if let Some(newline) = bytes.iter().rposition(|&c| c == b'\n')
        && bytes[newline + 1..].iter().all(|&c| c == b' ')
    {
        bytes.truncate(newline + 1);
    }
}
