//! Finds the end of a piece of source text without a parse, so its code can be made at the first use.
//!
//! A wrong end would change the meaning of a program, so each case that is not clear goes through `Lexer::scan`. `None`
//! means "not sure"; then the parser reads the text at once.

use crate::lanes::classes;
use crate::lex::{Lexer, Tok, class, comment_end, is_class, line_end};

/// What the scan is inside of. The values are also the byte classes that can end or open something there.
mod inside {
    pub const CODE: u8 = 1 | 2;
    pub const STRING: u8 = 8 | 32;
    pub const INDENTED: u8 = 16;
    /// A line end or a zero byte. Only the parser needs them.
    pub const RARE: u8 = 4 | 64;
}

/// For the low and the high half of a byte: the classes that a byte with this half can have. A byte has a class if both
/// halves have it. All bytes of one class have the same low halves or the same high half, so there are no false hits.
const TABLES: ([u8; 32], [u8; 32]) = {
    const MARKS: [(u8, u8); 17] = [
        (b'\r', 4),
        (0, 64),
        (b'{', 1),
        (b'}', 1),
        (b'[', 1),
        (b']', 1),
        (b'(', 2),
        (b')', 2),
        (b'\'', 2),
        (b'"', 2),
        (b'#', 2),
        (b'/', 2),
        (b'"', 8),
        (b'$', 8),
        (b'\\', 32),
        (b'\'', 16),
        (b'$', 16),
    ];
    let mut low = [0; 32];
    let mut high = [0; 32];
    let mut i = 0;
    while i < MARKS.len() {
        let (byte, class) = MARKS[i];
        let (l, h) = ((byte & 15) as usize, (byte >> 4) as usize);
        // The byte shuffle works on two halves of 16 bytes.
        low[l] |= class;
        low[l + 16] |= class;
        high[h] |= class;
        high[h + 16] |= class;
        i += 1;
    }
    (low, high)
};

const MAX_DEPTH: usize = 512;

/// The next byte that has a meaning in a string.
#[inline(always)]
pub fn plain_end(text: &[u8], at: usize) -> usize {
    next_mark(text, at, inside::STRING | inside::RARE)
}

/// The next byte with one of the classes, or the end of the text.
#[inline(always)]
fn next_mark(text: &[u8], mut at: usize, marks: u8) -> usize {
    while let Some(lane) = text.get(at..).and_then(|rest| rest.first_chunk::<32>()) {
        let found = classes(lane, &TABLES.0, &TABLES.1, marks);
        if found != 0 {
            return at + found.trailing_zeros() as usize;
        }
        at += 32;
    }
    next_mark_at_end(text, at, marks)
}

#[inline(never)]
fn next_mark_at_end(text: &[u8], at: usize, marks: u8) -> usize {
    let rest = &text[at.min(text.len())..];
    let mut lane = [0; 32];
    lane[..rest.len()].copy_from_slice(rest);
    let found = classes(&lane, &TABLES.0, &TABLES.1, marks);
    if found == 0 { text.len() } else { at + found.trailing_zeros() as usize }
}

/// `open` is the index of an opening bracket or quote. The result is the index after its partner.
pub fn skip_group(t: &[u8], open: u32) -> Option<u32> {
    group(&Lexer::new(t, 0), open as usize).map(|end| end as u32)
}

#[inline(never)]
fn group(lexer: &Lexer, open: usize) -> Option<usize> {
    let mut outer = [0u8; MAX_DEPTH];
    let mut depth = 0;
    let mut mode = inside::CODE;
    let mut at = open;
    // The last string ended here. Its closing quotes look like a part of a name.
    let mut floor = open;
    loop {
        at = next_mark(lexer.text, at, mode);
        if at >= lexer.text.len() {
            return None;
        }
        let next = lexer.byte(at + 1);
        // (length, opens this)
        let (length, opens) = match (mode, lexer.text[at]) {
            (inside::CODE, b'{' | b'(' | b'[') => (1, inside::CODE),
            (inside::CODE, b'"') => (1, inside::STRING),
            (inside::CODE, b'}' | b')' | b']') | (inside::STRING, b'"') => {
                at += 1;
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
                mode = outer[depth];
                floor = at;
                continue;
            }
            (inside::CODE, b'\'') => {
                if next != b'\'' || is_in_word(lexer, floor, at) {
                    at = lexer.run(at, class::ID);
                    continue;
                }
                (2, inside::INDENTED)
            }
            (inside::CODE, b'#') => {
                at = line_end(lexer.text, at);
                continue;
            }
            (inside::CODE, _) => {
                at = if next == b'*' && !is_in_word(lexer, floor, at) { comment_end(lexer.text, at)? } else { at + 1 };
                continue;
            }
            (inside::STRING, b'\\') => {
                at += 2;
                continue;
            }
            (inside::INDENTED, b'\'') => {
                if next != b'\'' {
                    at += 1;
                    continue;
                }
                match lexer.byte(at + 2) {
                    b'\'' | b'$' => at += 3,
                    b'\\' => at += 4,
                    _ => {
                        at += 2;
                        depth -= 1;
                        if depth == 0 {
                            return Some(at);
                        }
                        mode = outer[depth];
                        floor = at;
                    }
                }
                continue;
            }
            // `$` in both kinds of string.
            _ => match next {
                b'{' => (2, inside::CODE),
                b'$' => {
                    at += 2;
                    continue;
                }
                _ => {
                    at += 1;
                    continue;
                }
            },
        };
        if depth == MAX_DEPTH {
            return None;
        }
        outer[depth] = mode;
        depth += 1;
        mode = opens;
        at += length;
        floor = at;
    }
}

/// Whether `at` is inside a token that starts before it: a name (`a''`), a URI (`x:/*`), but not a number or a path.
#[inline(always)]
fn is_in_word(lexer: &Lexer, floor: usize, at: usize) -> bool {
    at > floor && is_class(lexer.text[at - 1], class::URI | class::ID) && token_covers(lexer, floor, at)
}

#[cold]
#[inline(never)]
fn token_covers(lexer: &Lexer, floor: usize, at: usize) -> bool {
    let mut start = at;
    while start > floor && is_class(lexer.text[start - 1], class::URI | class::ID) {
        start -= 1;
    }
    let mut lexer = Lexer::new(lexer.text, start);
    while start < at {
        let (_, end) = lexer.scan(start);
        if end > at {
            return true;
        }
        start = end.max(start + 1);
    }
    false
}

/// The index of the `;` that ends the value of a binding. The value starts at `from`.
///
/// `let` works as a bracket that `in` closes, and `with` and `assert` have one `;` each.
pub fn skip_value(t: &[u8], from: u32) -> Option<u32> {
    const LONGEST_KEYWORD: usize = "assert".len();
    let mut lexer = Lexer::new(t, from as usize);
    let (mut open_lets, mut own_semicolons) = (0u32, 0u32);
    loop {
        lexer.skip_space();
        let at = lexer.next;
        let (token, end) = lexer.scan(at);
        lexer.next = end;
        match token {
            Tok::BraceOpen | Tok::ParenOpen | Tok::BracketOpen | Tok::Str | Tok::IndStr => {
                lexer.next = group(&lexer, at)?;
            }
            Tok::DollarCurly => lexer.next = group(&lexer, at + 1)?,
            Tok::Path => lexer.next = path_end(&lexer, end)?,
            Tok::Semicolon if open_lets == 0 => {
                if own_semicolons == 0 {
                    return Some(at as u32);
                }
                own_semicolons -= 1;
            }
            Tok::Id if end - at <= LONGEST_KEYWORD => match &t[at..end] {
                b"let" if !lexer.opens_old_let() => open_lets += 1,
                b"in" => open_lets = open_lets.checked_sub(1)?,
                b"with" | b"assert" if open_lets == 0 => own_semicolons += 1,
                _ => {}
            },
            Tok::Eof | Tok::BraceClose | Tok::ParenClose | Tok::BracketClose => return None,
            _ => {}
        }
    }
}

/// The end of a path with interpolations. `at` is the end of its first token.
fn path_end(lexer: &Lexer, at: usize) -> Option<usize> {
    let mut at = lexer.path_rest(at);
    while lexer.starts_interpolation(at) {
        at = lexer.path_rest(group(lexer, at + 1)?);
    }
    Some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `value` is what comes before the last `;` of the text.
    fn check_value(value: &str) {
        for after in ["", " b = 1; }"] {
            let text = format!("{value};{after}");
            assert_eq!(skip_value(text.as_bytes(), 0), Some(value.len() as u32), "{text}");
        }
    }

    #[test]
    fn values() {
        check_value("1");
        check_value("{ a = 1; b = [ 2 ]; }");
        check_value("let a = 1; in a");
        check_value("let a = with b; c; in with d; assert e; f");
        check_value("\"a;${\"b;\"};\\\"\"");
        check_value("''a;'''${b};''${c;''");
        check_value("a # b ; c\n + 1");
        check_value("a /* b ; */");
        check_value("let { body = 1; }.a or 2");
        check_value("let /* x */ { body = 1; }");
    }

    #[test]
    fn keywords_inside_other_tokens() {
        check_value("./x+let");
        check_value("./0001-let.patch");
        check_value("http://h/?let=1");
        check_value("<let/x>");
        check_value("./a${x}let");
        check_value("a.let-x");
    }

    fn check_group(group: &str) {
        for after in ["", " ''x''", "a''"] {
            let text = format!("{group}{after}");
            assert_eq!(skip_group(text.as_bytes(), 0), Some(group.len() as u32), "{text}");
        }
    }

    #[test]
    fn quotes_after_a_name() {
        check_group("[ 1''(''2''(''3 ]");
        check_group("[ a'' b''' ]");
        check_group("[ ./a''(''b ]");
        check_group("[ ''a''b''[ ] ]");
        check_group("[ x//a'' ]");
        check_group("[ -''(''x ]");
    }

    #[test]
    fn strings_and_comments() {
        check_group("( \"$${\" )");
        check_group("( \"$\\\"\" )");
        check_group("( ''$'' ''${''(''}'' )");
        check_group("( http://*/a )");
        check_group("( a/* ) */ )");
        check_group("( # )\n )");
        check_group("''''\\''(''");
        assert_eq!(skip_group(b"( a", 0), None);
        assert_eq!(skip_group(&b"(".repeat(600), 0), None);
    }
}
