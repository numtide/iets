//! Finds the end of a piece of source text without a parse, so its code can be made at the first use.
//!
//! A wrong end would change the meaning of a program, so each case that is not clear goes through `Lexer::scan`. `None`
//! means "not sure"; then the parser reads the text at once.

use crate::lex::{Lexer, Tok, class, comment_end, is_class, line_end};
use crate::scan::{Tables, next_in, tables};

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

/// The next byte that has a meaning in a string.
#[inline(always)]
pub fn plain_end(text: &[u8], at: usize) -> usize {
    next_in(text, at, &MARKS, inside::STRING | inside::RETURN | inside::ZERO)
}

/// The next byte that has a meaning for the end of a string.
#[inline(always)]
pub fn string_mark(text: &[u8], at: usize) -> usize {
    next_in(text, at, &MARKS, inside::STRING | inside::ZERO)
}

/// The next byte that has a meaning in an indented string.
#[inline(always)]
pub fn indented_mark(text: &[u8], at: usize) -> usize {
    next_in(text, at, &MARKS, inside::INDENTED | inside::ZERO)
}

/// What `walk` is inside of now, and what it does at a bracket or a quote.
trait Nesting {
    /// More classes of bytes that end the walk.
    const STOPS: u8;
    /// `false` ends the walk.
    fn open(&mut self, outer: u8, at: usize) -> bool;
    /// The mode outside of this pair, or `None` at the end of the walk.
    fn close(&mut self, at: usize) -> Option<u8>;
}

/// To find the partner of the first bracket.
struct Partner {
    outer: [u8; 128],
    depth: usize,
}

impl Nesting for Partner {
    const STOPS: u8 = 0;

    #[inline(always)]
    fn open(&mut self, outer: u8, _at: usize) -> bool {
        if self.depth == self.outer.len() {
            return false;
        }
        self.outer[self.depth] = outer;
        self.depth += 1;
        true
    }

    #[inline(always)]
    fn close(&mut self, _at: usize) -> Option<u8> {
        self.depth -= 1;
        if self.depth == 0 { None } else { Some(self.outer[self.depth]) }
    }
}

/// To find all brackets and quotes of a text.
struct All<'m> {
    outer: Vec<u8>,
    places: &'m mut Vec<u32>,
}

impl Nesting for All<'_> {
    const STOPS: u8 = inside::ZERO;

    #[inline(always)]
    fn open(&mut self, outer: u8, at: usize) -> bool {
        self.outer.push(outer);
        self.places.push(at as u32);
        true
    }

    #[inline(always)]
    fn close(&mut self, at: usize) -> Option<u8> {
        self.places.push(at as u32);
        self.outer.pop()
    }
}

/// Finds each bracket and quote that opens or closes something, up to a zero byte. For `${` it is the place of the `{`.
///
/// If these are the places that the lexer of Nix finds, then `skip_group` is right in this text: it makes the same steps from
/// an opening bracket as this walk. And `skip_value` reads all other tokens with the lexer.
pub fn find_marks(text: &[u8], places: &mut Vec<u32>) {
    places.clear();
    walk(&Lexer::new(text, 0), 0, &mut All { outer: Vec::new(), places });
}

/// `open` is the index of an opening bracket or quote. The result is the index after its partner.
pub fn skip_group(t: &[u8], open: u32) -> Option<u32> {
    group(&Lexer::new(t, 0), open as usize).map(|end| end as u32)
}

#[inline(never)]
fn group(lexer: &Lexer, open: usize) -> Option<usize> {
    walk(lexer, open, &mut Partner { outer: [0; 128], depth: 0 })
}

/// Goes from `start` to the end of the outer pair. The result is the index after it.
#[inline(always)]
fn walk<N: Nesting>(lexer: &Lexer, start: usize, nesting: &mut N) -> Option<usize> {
    let mut mode = inside::CODE;
    let mut at = start;
    // The last string or comment ended here. Its end looks like a part of a name or of a path.
    let mut floor = start;
    loop {
        at = next_in(lexer.text, at, &MARKS, mode | N::STOPS);
        if at >= lexer.text.len() || N::STOPS != 0 && lexer.text[at] == 0 {
            return None;
        }
        let next = lexer.byte(at + 1);
        // (length, opens this)
        let (length, opens) = match (mode, lexer.text[at]) {
            (inside::CODE, b'{' | b'(' | b'[') => (1, inside::CODE),
            (inside::CODE, b'"') => (1, inside::STRING),
            (inside::CODE, b'}' | b')' | b']') | (inside::STRING, b'"') => {
                let Some(outer) = nesting.close(at) else { return Some(at + 1) };
                at += 1;
                mode = outer;
                floor = at;
                continue;
            }
            (inside::CODE, b'\'') => {
                if next != b'\'' || is_in_word(lexer.text, floor, at) {
                    at = lexer.word_end(at);
                    continue;
                }
                (2, inside::INDENTED)
            }
            (inside::CODE, b'#') => {
                at = line_end(lexer.text, at);
                continue;
            }
            (inside::CODE, _) => {
                if next == b'*' && !is_in_word(lexer.text, floor, at) {
                    at = comment_end(lexer.text, at)?;
                    floor = at;
                } else {
                    at += 1;
                }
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
                        let Some(outer) = nesting.close(at) else { return Some(at + 2) };
                        at += 2;
                        mode = outer;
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
        // At a `${`, this is the `{`.
        if !nesting.open(mode, at + (lexer.text[at] == b'$') as usize) {
            return None;
        }
        mode = opens;
        at += length;
        floor = at;
    }
}

/// Whether `at` is inside a token that starts before it: a name (`a''`), a URI (`x:/*`), but not a number or a path.
#[inline(always)]
pub fn is_in_word(text: &[u8], floor: usize, at: usize) -> bool {
    at > floor && is_class(text[at - 1], class::URI | class::ID) && token_covers(text, floor, at)
}

#[cold]
#[inline(never)]
fn token_covers(text: &[u8], floor: usize, at: usize) -> bool {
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
