//! The inside of strings, as N/lexer.l cuts it, and the indentation of `''…''`.

use crate::lex::Lexer;
use crate::padded::Text;
use crate::scan::next_of;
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
pub fn text_end<T: Text>(lexer: &Lexer<T>, mut at: usize) -> usize {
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
pub fn indented_token<T: Text>(lexer: &Lexer<T>, start: usize) -> (Indented, usize) {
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
pub fn indented_start<T: Text>(lexer: &Lexer<T>, quotes_end: usize) -> usize {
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

/// `ParserState::stripIndentation`: adds the text of each piece to `out`, and then calls `part`, which can take it.
///
/// Two texts in a row stay two calls. There is no call for a text that is empty.
#[inline(always)]
pub fn strip_indentation<T: Text>(
    text: T,
    pieces: &[Piece],
    out: &mut Vec<u8>,
    mut part: impl FnMut(Part, &mut Vec<u8>),
) {
    let mut line = Line { is_start: true, dropped: 0, indentation: common_indentation(text, pieces) };
    for (i, piece) in pieces.iter().enumerate() {
        let start = out.len();
        match *piece {
            Piece::Value(value) => {
                (line.is_start, line.dropped) = (false, 0);
                part(Part::Value(value), out);
                continue;
            }
            Piece::Plain(from, to) => line.trim(text, from as usize, to as usize, out),
            Piece::Escaped(escaped) => line.trim(escaped, 0, escaped.len(), out),
            Piece::Byte(c) => line.trim(&[c][..], 0, 1, out),
        }
        if i + 1 == pieces.len() {
            drop_last_spaces(out, start);
        }
        if out.len() > start {
            part(Part::Text(start), out);
        }
    }
}

pub enum Part {
    /// The text from this place of the buffer on.
    Text(usize),
    Value(u32),
}

static NEWLINE: [[u8; 32]; 3] = [[b'\n'; 32]; 3];

/// The end of the run of spaces, but not other white space.
#[inline(always)]
fn spaces_end<T: Text>(text: T, mut at: usize, end: usize) -> usize {
    while at < end && text[at] == b' ' {
        at += 1;
    }
    at
}

fn common_indentation<T: Text>(text: T, pieces: &[Piece]) -> usize {
    let (mut lowest, mut current, mut is_start) = (usize::MAX, 0, true);
    for piece in pieces {
        let Piece::Plain(start, end) = *piece else {
            if is_start {
                is_start = false;
                lowest = lowest.min(current);
            }
            continue;
        };
        let (mut at, end) = (start as usize, end as usize);
        while at < end {
            if is_start {
                let after = spaces_end(text, at, end);
                (current, at) = (current + after - at, after);
                if at == end {
                    break;
                }
                if text[at] != b'\n' {
                    lowest = lowest.min(current);
                }
            }
            at = next_of(text, at, &NEWLINE);
            is_start = at < end;
            (current, at) = (0, at + 1);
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
    fn trim<T: Text>(&mut self, text: T, mut at: usize, end: usize, out: &mut Vec<u8>) {
        while at < end {
            let mut from = at;
            if self.is_start {
                at = spaces_end(text, at, end);
                let spaces = at - from;
                from += spaces.min(self.indentation.saturating_sub(self.dropped));
                self.dropped += spaces;
            }
            if at < end {
                at = next_of(text, at, &NEWLINE);
                (self.is_start, self.dropped) = (at < end, 0);
                at = (at + 1).min(end);
            }
            out.extend_from_slice(&text[from..at]);
        }
    }
}

/// Removes the spaces after the last newline, if nothing else is there. The text begins at `start`.
fn drop_last_spaces(bytes: &mut Vec<u8>, start: usize) {
    let spaces = bytes[start..].iter().rev().take_while(|&&c| c == b' ').count();
    let end = bytes.len() - spaces;
    if end > start && bytes[end - 1] == b'\n' {
        bytes.truncate(end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `stripIndentation` byte by byte, as Nix has it.
    fn stripped_slowly(text: &[u8], pieces: &[Piece]) -> Vec<(Vec<u8>, u32)> {
        let bytes_of = |piece: &Piece| match *piece {
            Piece::Plain(start, end) => text[start as usize..end as usize].to_vec(),
            Piece::Escaped(text) => text.to_vec(),
            Piece::Byte(c) => vec![c],
            Piece::Value(_) => Vec::new(),
        };
        let (mut lowest, mut current, mut is_start) = (usize::MAX, 0, true);
        for piece in pieces {
            let bytes = if matches!(piece, Piece::Plain(..)) { bytes_of(piece) } else { vec![b'x'] };
            for c in bytes {
                match c {
                    b'\n' => (is_start, current) = (true, 0),
                    b' ' if is_start => current += 1,
                    _ if is_start => (is_start, lowest) = (false, lowest.min(current)),
                    _ => {}
                }
            }
        }
        let (mut out, mut dropped, mut is_start) = (Vec::new(), 0, true);
        for (i, piece) in pieces.iter().enumerate() {
            if let Piece::Value(value) = *piece {
                (is_start, dropped) = (false, 0);
                out.push((Vec::new(), value));
                continue;
            }
            let mut kept = Vec::new();
            for c in bytes_of(piece) {
                if is_start && c == b' ' {
                    dropped += 1;
                    if dropped <= lowest {
                        continue;
                    }
                } else if is_start {
                    (is_start, dropped) = (c == b'\n', 0);
                } else {
                    is_start = c == b'\n';
                }
                kept.push(c);
            }
            if i + 1 == pieces.len() {
                drop_last_spaces(&mut kept, 0);
            }
            if !kept.is_empty() {
                out.push((kept, 0));
            }
        }
        out
    }

    #[test]
    fn indentation_line_by_line_and_byte_by_byte() {
        let mut state = 1u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (state >> 16) % below
        };
        for _ in 0..5000 {
            let text: Vec<u8> = (0..random(90)).map(|_| b" \n  a \n\t"[random(8) as usize]).collect();
            let (mut pieces, mut at) = (Vec::new(), 0);
            while at < text.len() as u32 {
                let end = at + 1 + random(text.len() as u32 - at);
                pieces.push(Piece::Plain(at, end));
                at = end;
                match random(6) {
                    0 => pieces.push(Piece::Value(7)),
                    1 => pieces.push(Piece::Byte(b"\n x"[random(3) as usize])),
                    2 => pieces.push(Piece::Escaped(b"$")),
                    _ => {}
                }
            }
            let mut found = Vec::new();
            let mut out = b"before".to_vec();
            strip_indentation(&text[..], &pieces, &mut out, |part, out| match part {
                Part::Text(start) => found.push((out.split_off(start), 0)),
                Part::Value(value) => found.push((Vec::new(), value)),
            });
            assert_eq!(out, b"before");
            assert_eq!(found, stripped_slowly(&text, &pieces), "{} {pieces:?}", text.escape_ascii());
        }
    }
}
