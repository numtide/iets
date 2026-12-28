//! Finds the end of a piece of source text without a parse, so its code can be made at the first use.
//!
//! A wrong end would change the meaning of a program, so each case that is not clear goes through `Lexer::scan`. `None`
//! means "not sure"; then the parser reads the text at once.

use crate::lex::{Lexer, Tok, class, comment_end, is_class, line_end};
use crate::padded::Text;
use crate::scan::{CodeTables, Tables, code_classes, next_in, next_of, tables};
use crate::table::Table;

/// What the scan is inside of. The values are also the byte classes that can end or open something there.
mod inside {
    pub const CODE: u8 = 1 | 2;
    pub const STRING: u8 = 8 | 32;
    pub const INDENTED: u8 = 16;
    /// Only the parser needs these two.
    pub const RETURN: u8 = 4;
    pub const ZERO: u8 = 64;
}

static MARKS: Tables =
    tables([(b"{}[]", 1), (b"()'\"#/", 2), (b"\r", 4), (b"\"$", 8), (b"'$", 16), (b"\\", 32), (b"\0", 64)]);

/// For `group`: 1 and 2 are classes of brackets that open, 4 and 8 of those that close.
static CODE: CodeTables = {
    let Tables(low, high) = tables([(b"{[", 1), (b"(", 2), (b"}]", 4), (b")", 8), (b"\"#'/", 128)]);
    let mut kinds = [0; 32];
    let mut half = 0;
    while half < 32 {
        (kinds[half + 1], kinds[half + 2], kinds[half + 4], kinds[half + 8]) = (128, 128, 64, 64);
        half += 16;
    }
    CodeTables { low, high, kinds }
};

/// The next byte that has a meaning in a string.
#[inline(always)]
pub fn plain_end<T: Text>(text: T, at: usize) -> usize {
    next_in(text, at, &MARKS, inside::STRING | inside::RETURN | inside::ZERO)
}

/// The next byte that has a meaning for the end of a string.
#[inline(always)]
pub fn string_mark<T: Text>(text: T, at: usize) -> usize {
    next_in(text, at, &MARKS, inside::STRING | inside::ZERO)
}

/// The next byte that has a meaning in an indented string.
#[inline(always)]
pub fn indented_mark<T: Text>(text: T, at: usize) -> usize {
    next_in(text, at, &MARKS, inside::INDENTED | inside::ZERO)
}

/// Finds each bracket and quote that opens or closes something, up to a zero byte. For `${` it is the place of the `{`.
///
/// If these are the places that the lexer of Nix finds, then `skip_group` is right in this text: it takes the same steps
/// from an opening bracket. And `skip_value` reads all other tokens with the lexer.
pub fn find_marks(text: &[u8], places: &mut Table<u32>) {
    places.clear();
    each_mark(text, |place, _| _ = places.push(place as u32));
}

/// A piece of a text, as `each_piece` finds it.
#[derive(Clone, Copy)]
pub(crate) enum Piece {
    /// What is between two marks or comments, outside of strings.
    Code { from: usize, to: usize },
    /// What is between two marks inside of a string.
    String { from: usize, to: usize },
    /// The place of a bracket or a quote, and its end if it closes something.
    Mark { place: usize, end: Option<usize> },
}

/// `see` gets the place of each mark, and its end if it closes something.
fn each_mark(text: &[u8], mut see: impl FnMut(usize, Option<usize>)) {
    each_piece(text, |piece| {
        if let Piece::Mark { place, end } = piece {
            see(place, end);
        }
    });
}

/// `see` gets the pieces in their order, up to a zero byte.
#[inline(always)]
pub(crate) fn each_piece(text: &[u8], mut see: impl FnMut(Piece)) {
    let lexer = Lexer::new(text, 0);
    let (mut mode, mut outer) = (inside::CODE, Vec::new());
    let mut at = 0;
    // The last string or comment ended here. Its end looks like a part of a name or of a path.
    let mut floor = 0;
    let mut from = 0;
    loop {
        at = next_in(text, at, &MARKS, mode | inside::ZERO);
        if lexer.byte(at) == 0 {
            return see(if mode == inside::CODE {
                Piece::Code { from, to: at }
            } else {
                Piece::String { from, to: at }
            });
        }
        let next = lexer.byte(at + 1);
        // (the end of the mark, what is inside of it)
        let (end, opens) = match (mode, text[at]) {
            (inside::CODE, b'{' | b'(' | b'[') => (at + 1, Some(inside::CODE)),
            (inside::CODE, b'"') => (at + 1, Some(inside::STRING)),
            (inside::CODE, b'}' | b')' | b']') | (inside::STRING, b'"') => (at + 1, None),
            (inside::CODE, b'\'') if next == b'\'' && !is_in_word(text, floor, at) => (at + 2, Some(inside::INDENTED)),
            (inside::CODE, b'\'') => {
                at = lexer.word_end(at);
                continue;
            }
            (inside::CODE, b'#') => {
                see(Piece::Code { from, to: at });
                at = line_end(text, at);
                from = at;
                continue;
            }
            (inside::CODE, _) if next == b'*' && !is_in_word(text, floor, at) => {
                see(Piece::Code { from, to: at });
                let Some(end) = comment_end(text, at) else { return };
                (at, floor, from) = (end, end, end);
                continue;
            }
            (inside::STRING, b'\\') | (_, b'$') if next != b'{' || text[at] == b'\\' => {
                at += if next == b'$' || text[at] == b'\\' { 2 } else { 1 };
                continue;
            }
            (inside::INDENTED, b'\'') => match (next, lexer.byte(at + 2)) {
                (b'\'', b'\'' | b'$') => {
                    at += 3;
                    continue;
                }
                (b'\'', b'\\') => {
                    at += 4;
                    continue;
                }
                (b'\'', _) => (at + 2, None),
                _ => {
                    at += 1;
                    continue;
                }
            },
            (inside::CODE, _) => {
                at += 1;
                continue;
            }
            // `${`
            _ => (at + 2, Some(inside::CODE)),
        };
        see(if mode == inside::CODE { Piece::Code { from, to: at } } else { Piece::String { from, to: at } });
        see(Piece::Mark { place: if text[at] == b'$' { at + 1 } else { at }, end: opens.is_none().then_some(end) });
        mode = match opens {
            Some(inner) => {
                outer.push(mode);
                inner
            }
            None => match outer.pop() {
                Some(outer) => outer,
                None => return,
            },
        };
        (at, floor, from) = (end, end, end);
    }
}

/// Compares `skip_group` with `find_marks` at each opening bracket and quote, up to a zero byte. It is for tests.
pub fn groups_are_right(text: &[u8]) -> bool {
    let text = text.split(|&c| c == 0).next().unwrap_or_default();
    let (mut open, mut are_right) = (Vec::new(), true);
    each_mark(text, |place, end| match (end, open.pop()) {
        (Some(end), Some(start)) => are_right &= skip_group(text, start) == Some(end as u32),
        (Some(_), None) => {}
        (None, last) => {
            open.extend(last);
            open.push(place as u32);
        }
    });
    are_right && open.iter().all(|&start| skip_group(text, start).is_none())
}

/// `open` is the index of an opening bracket or quote. The result is the index after its partner.
pub fn skip_group<T: Text>(text: T, open: u32) -> Option<u32> {
    group(text, open as usize).map(|end| end as u32)
}

/// The most strings with an open `${` around a place.
const DEEPEST: usize = 16;

/// It counts the brackets of 32 bytes at once, because their kinds do not matter.
#[inline(never)]
fn group<T: Text>(text: T, open: usize) -> Option<usize> {
    // For each string with an open `${`: whether it is an indented one, and the number of open brackets around it.
    let (mut outer, mut strings) = ([(false, 0); DEEPEST], 0);
    let (mut at, mut depth) = (open, 0);
    // The last indented string or comment ended here. Its end looks like a part of a name or of a path.
    let mut floor = open;
    loop {
        let (opens, closes, others) = code_marks(text, at)?;
        let before = others.isolate_lowest_one().wrapping_sub(1);
        let is_indented;
        match count_brackets(opens & before, closes & before, depth) {
            Brackets::Closed(last) => {
                at += last as usize + 1;
                if strings == 0 {
                    return Some(at);
                }
                strings -= 1;
                (is_indented, depth) = outer[strings];
            }
            Brackets::Open(now) => {
                depth = now;
                if others == 0 {
                    at += 32;
                    if at >= text.len() {
                        return None;
                    }
                    continue;
                }
                at += others.trailing_zeros() as usize;
                let next = text.byte(at + 1);
                match text[at] {
                    b'"' => is_indented = false,
                    b'\'' if next == b'\'' && !is_in_word(text, floor, at) => is_indented = true,
                    b'/' if next == b'*' && !is_in_word(text, floor, at) => {
                        at = comment_end(text, at)?;
                        floor = at;
                        continue;
                    }
                    other => {
                        at = end_of_other(text, at, other);
                        continue;
                    }
                }
                at += 1 + is_indented as usize;
            }
        }
        let is_end;
        (is_end, at) = if is_indented { indented_part(text, at)? } else { string_part(text, at)? };
        if is_end {
            floor = at;
            if depth == 0 {
                return Some(at);
            }
        } else {
            *outer.get_mut(strings)? = (is_indented, depth);
            strings += 1;
            depth = 1;
        }
    }
}

/// The end of something that is no bracket, no string and no `/* */` comment.
#[inline(always)]
fn end_of_other<T: Text>(text: T, at: usize, mark: u8) -> usize {
    match mark {
        b'#' => line_end(text, at),
        b'\'' => Lexer::new(text, at).word_end(at),
        _ => at + 1,
    }
}

/// The brackets that open, those that close, and the other marks, in the 32 bytes from here on.
#[inline(always)]
fn code_marks<T: Text>(text: T, at: usize) -> Option<(u32, u32, u32)> {
    match text.lane(at) {
        Some(bytes) => Some(code_classes(bytes, &CODE)),
        None => classes_at_end(&text, at),
    }
}

#[inline(never)]
fn classes_at_end(text: &[u8], at: usize) -> Option<(u32, u32, u32)> {
    let rest = text.get(at..).filter(|rest| !rest.is_empty())?;
    let mut bytes = [0; 32];
    bytes[..rest.len()].copy_from_slice(rest);
    Some(code_classes(&bytes, &CODE))
}

enum Brackets {
    /// So many are open now.
    Open(u32),
    /// The bit of the one that closed the last pair.
    Closed(u32),
}

#[inline(always)]
fn count_brackets(opens: u32, mut closes: u32, depth: u32) -> Brackets {
    let all = depth + opens.count_ones();
    let count = closes.count_ones();
    if count < depth {
        return Brackets::Open(all - count);
    }
    let mut closed = 0;
    while closes != 0 {
        let bit = closes.trailing_zeros();
        closed += 1;
        if depth + (opens & ((1 << bit) - 1)).count_ones() == closed {
            return Brackets::Closed(bit);
        }
        closes &= closes - 1;
    }
    Brackets::Open(all - closed)
}

static IN_STRING: [[u8; 32]; 3] = [[b'"'; 32], [b'$'; 32], [b'\\'; 32]];
static IN_INDENTED: [[u8; 32]; 3] = [[b'\''; 32], [b'$'; 32], [b'$'; 32]];

/// From inside of a string to its end or to the next `${`: whether it is the end, and the index after it.
#[inline(always)]
fn string_part<T: Text>(text: T, mut at: usize) -> Option<(bool, usize)> {
    loop {
        at = next_of(text, at, &IN_STRING);
        match (*text.get(at)?, text.byte(at + 1)) {
            (b'"', _) => return Some((true, at + 1)),
            (b'$', b'{') => return Some((false, at + 2)),
            (b'\\', _) | (_, b'$') => at += 2,
            _ => at += 1,
        }
    }
}

/// The same for an indented string.
#[inline(always)]
fn indented_part<T: Text>(text: T, mut at: usize) -> Option<(bool, usize)> {
    loop {
        at = next_of(text, at, &IN_INDENTED);
        at += match (*text.get(at)?, text.byte(at + 1), text.byte(at + 2)) {
            (b'$', b'{', _) => return Some((false, at + 2)),
            (b'$', b'$', _) => 2,
            (b'\'', b'\'', b'\'' | b'$') => 3,
            (b'\'', b'\'', b'\\') => 4,
            (b'\'', b'\'', _) => return Some((true, at + 2)),
            _ => 1,
        };
    }
}

/// Whether `at` is inside a token that starts before it: a name (`a''`), a URI (`x:/*`), but not a number or a path.
#[inline(always)]
pub fn is_in_word<T: Text>(text: T, floor: usize, at: usize) -> bool {
    at > floor && is_class(text[at - 1], class::URI | class::ID) && token_covers(text, floor, at)
}

#[cold]
#[inline(never)]
fn token_covers<T: Text>(text: T, floor: usize, at: usize) -> bool {
    let mut start = at;
    while start > floor && is_class(text[start - 1], class::URI | class::ID) {
        start -= 1;
    }
    let mut lexer = Lexer::new(text, start);
    while start < at {
        let (_, end) = lexer.scan(start);
        if end > at {
            return true;
        }
        start = end.max(start + 1);
    }
    false
}

/// Whether the value from here on is short, and `;` ends it. If it is not sure, it says no.
///
/// `skip_value` finds the end of any value, but it reads each token, and the parser then reads a short value again.
#[inline(always)]
pub fn is_short_value<T: Text>(text: T, from: u32, limit: usize) -> bool {
    let from = from as usize;
    let at = if text.byte(from) == b'"' {
        let end = next_of(text, from + 1, &IN_STRING);
        if text.byte(end) != b'"' {
            return false;
        }
        end + 1
    } else {
        next_in(text, from, &ENDS, 1 | 2 | 4)
    };
    text.byte(at) == b';' && at - from <= limit
}

/// `;` and what can hide one.
static ENDS: Tables = tables([(b"{}[]", 1), (b"()'\"#/", 2), (b";", 4)]);

/// The index of the `;` that ends the value of a binding. The value starts at `from`.
///
/// `let` works as a bracket that `in` closes, and `with` and `assert` have one `;` each.
pub fn skip_value<T: Text>(t: T, from: u32) -> Option<u32> {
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
                lexer.next = group(t, at)?;
            }
            Tok::DollarCurly => lexer.next = group(t, at + 1)?,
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
fn path_end<T: Text>(lexer: &Lexer<T>, at: usize) -> Option<usize> {
    let mut at = lexer.path_rest(at);
    while lexer.starts_interpolation(at) {
        at = lexer.path_rest(group(lexer.text, at + 1)?);
    }
    Some(at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::check_class;

    #[test]
    fn each_mark_has_its_classes() {
        check_class(&MARKS, inside::CODE, |c| b"{}[]()'\"#/".contains(&c));
        check_class(&MARKS, inside::STRING, |c| b"\"$\\".contains(&c));
        check_class(&MARKS, inside::INDENTED, |c| b"'$".contains(&c));
        check_class(&MARKS, inside::RETURN | inside::ZERO, |c| b"\r\0".contains(&c));
    }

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
    fn short_values() {
        for (text, is_short) in [
            ("a.b;", true),
            ("\"a\";", true),
            ("\"a\" + b;", false),
            ("\"${a}\";", false),
            ("a { };", false),
            ("a # ;\n;", false),
            ("a", false),
            ("aaaaaaaaaaa;", false),
        ] {
            assert_eq!(is_short_value(text.as_bytes(), 0, 8), is_short, "{text}");
        }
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
        assert_eq!(skip_group(&b"( a"[..], 0), None);
        assert_eq!(skip_group(&b"(".repeat(600)[..], 0), None);
    }
}
