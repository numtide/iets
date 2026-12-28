//! The lexer, as N/lexer.l: the longest match wins.
//!
//! It gives the tokens outside of strings and paths. The parser reads the inside of those itself.

use crate::ahead::{is_helper, must_end};
use crate::scan::{self, Tables, next_in, next_not_in, tables, two_classes};
use crate::sym::{self, Syms};
use crate::vm::Lint;
use crate::word::Sym;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Tok {
    // The keywords, in the order of their symbols.
    If,
    Then,
    Else,
    Assert,
    With,
    Let,
    In,
    Rec,
    Inherit,
    Id,
    Int,
    Float,
    /// The opening quote. The parser continues at `Lexer::next`.
    Str,
    IndStr,
    /// The first part of a path, up to a `${` or to its end.
    Path,
    SearchPath,
    Uri,
    DollarCurly,
    Eof,
    Eq,
    Ne,
    Le,
    Ge,
    Lt,
    Gt,
    And,
    Or,
    Implies,
    Update,
    Concat,
    /// `<|` and `|>`
    PipeFrom,
    PipeInto,
    Ellipsis,
    Not,
    Add,
    Sub,
    Mul,
    Div,
    Question,
    Assign,
    Semicolon,
    Colon,
    Comma,
    At,
    Dot,
    ParenOpen,
    ParenClose,
    BraceOpen,
    BraceClose,
    BracketOpen,
    BracketClose,
    Unknown,
}

const KEYWORDS: [Tok; sym::KEYWORDS as usize] =
    [Tok::If, Tok::Then, Tok::Else, Tok::Assert, Tok::With, Tok::Let, Tok::In, Tok::Rec, Tok::Inherit];

#[derive(Clone, Copy, Debug)]
pub struct Token {
    pub kind: Tok,
    /// The byte where it starts.
    pub at: u32,
    /// The byte after its end.
    pub end: u32,
    /// The symbol of an identifier or a keyword.
    pub sym: Sym,
}

impl Token {
    pub(crate) const NONE: Token = Token { kind: Tok::Eof, at: 0, end: 0, sym: 0 };
}

/// The settings of Nix that change what a text means.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Dialect {
    /// The experimental feature `pipe-operators`.
    pub pipes: bool,
    /// `--pure-eval`: a path cannot start with `~`.
    pub pure: bool,
    /// `lint-url-literals`, `lint-short-path-literals` and `lint-absolute-path-literals`.
    pub urls: Lint,
    pub short_paths: Lint,
    pub absolute_paths: Lint,
}

impl Dialect {
    pub fn has_lints(self) -> bool {
        [self.urls, self.short_paths, self.absolute_paths].iter().any(|&lint| lint != Lint::Ignore)
    }
}

pub mod class {
    /// Continues an identifier.
    pub const ID: u8 = 1;
    /// PATH_CHAR of the lexer of Nix.
    pub const PATH: u8 = 2;
    pub const URI: u8 = 4;
    /// Starts an identifier.
    pub const START: u8 = 8;
    pub const SPACE: u8 = 16;
    pub const DIGIT: u8 = 32;
    /// Occurs in the scheme of a URI.
    pub const SCHEME: u8 = 64;
    /// Can end an operator of two bytes.
    pub const SECOND: u8 = 128;
}

const CLASSES: [u8; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = class_of(i as u8);
        i += 1;
    }
    table
};

const fn class_of(c: u8) -> u8 {
    let mut class = 0;
    if c.is_ascii_alphabetic() || c == b'_' {
        class |= class::START | class::ID | class::PATH;
    }
    if c.is_ascii_digit() {
        class |= class::DIGIT | class::ID | class::PATH;
    }
    if c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.') {
        class |= class::SCHEME | class::PATH;
    }
    if matches!(c, b'-' | b'\'') {
        class |= class::ID;
    }
    if c.is_ascii_alphanumeric() || is_uri_mark(c) {
        class |= class::URI;
    }
    if matches!(c, b' ' | b'\n' | b'\t' | b'\r') {
        class |= class::SPACE;
    }
    if matches!(c, b'\'' | b'{' | b'=' | b'&' | b'|' | b'>' | b'/' | b'+' | b'.') {
        class |= class::SECOND;
    }
    class
}

const fn is_uri_mark(c: u8) -> bool {
    matches!(
        c,
        b'%' | b'/'
            | b'?'
            | b':'
            | b'@'
            | b'&'
            | b'='
            | b'+'
            | b'$'
            | b','
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
    )
}

#[inline(always)]
pub fn is_class(c: u8, class: u8) -> bool {
    CLASSES[c as usize] & class != 0
}

/// Classes for the search with 32-byte compares.
pub(crate) mod wide {
    /// `class::ID`
    pub const ID: u8 = 1 | 2 | 4 | 8 | 16;
    /// `class::SPACE`
    pub const SPACE: u8 = 32 | 64;
    /// `class::PATH`, in `PATHS`
    pub const PATH: u8 = 1 | 2 | 4 | 8 | 16;
    pub const LINE_END: u8 = 1;
    pub const STAR: u8 = 2;
}

pub(crate) static WORDS: Tables = tables([
    (b"0123456789", 1),
    (b"ABCDEFGHIJKLMNOabcdefghijklmno", 2),
    (b"PQRSTUVWXYZpqrstuvwxyz", 4),
    (b"_", 8),
    (b"-'", 16),
    (b" ", 32),
    (b"\t\n\r", 64),
]);

static PATHS: Tables = tables([
    (b"0123456789", 1),
    (b"ABCDEFGHIJKLMNOabcdefghijklmno", 2),
    (b"PQRSTUVWXYZpqrstuvwxyz", 4),
    (b"_", 8),
    (b"+-.", 16),
]);

static COMMENTS: Tables = tables([(b"\n\r", wide::LINE_END), (b"*", wide::STAR)]);

/// The end of the comment `# …` that starts here.
#[inline(never)]
pub fn line_end(text: &[u8], at: usize) -> usize {
    next_in(text, at, &COMMENTS, wide::LINE_END)
}

/// The end of the comment `/* … */` that starts here. Without its end it is no comment, but operators.
#[inline(never)]
pub fn comment_end(text: &[u8], start: usize) -> Option<usize> {
    let mut at = start + 2;
    loop {
        at = next_in(text, at, &COMMENTS, wide::STAR) + 1;
        if at >= text.len() {
            return None;
        }
        if text[at] == b'/' {
            return Some(at + 1);
        }
    }
}

#[derive(Clone, Copy)]
pub struct Lexer<'t> {
    pub text: &'t [u8],
    /// Where the next token starts, or space before it.
    pub next: usize,
    /// No path and no URI starts before this byte. So the parts of `a.b.c` do not read the same text again.
    pub(crate) plain: u32,
    /// Where the next question of a helper comes: see `Lexer::go_on`. 0 if the text is cut.
    ask: u32,
}

/// A helper asks after so many bytes if it has to end. This takes less than 1 ms.
pub(crate) const ASK_BYTES: usize = 4096;

impl<'t> Lexer<'t> {
    pub fn new(text: &'t [u8], start: usize) -> Lexer<'t> {
        Lexer { text, next: start, plain: start as u32, ask: u32::MAX }
    }

    /// After this, `go_on` ends the text if this thread is a helper that has to end. Then `is_cut` says so.
    pub(crate) fn asks(self) -> Lexer<'t> {
        // 0 is for a text that is cut.
        Lexer { ask: if is_helper() { self.next.max(1) as u32 } else { u32::MAX }, ..self }
    }

    pub(crate) fn is_cut(&self) -> bool {
        self.ask == 0
    }

    /// Each part of a grammar rule that can come again and again calls this.
    #[inline(always)]
    pub(crate) fn go_on(&mut self) {
        if self.next >= self.ask as usize {
            self.ask();
        }
    }

    #[cold]
    #[inline(never)]
    fn ask(&mut self) {
        if self.is_cut() || must_end() {
            (self.ask, self.next) = (0, self.text.len());
        } else {
            self.ask = (self.next + ASK_BYTES) as u32;
        }
    }

    /// The byte at an index, or 0 after the end.
    #[inline(always)]
    pub fn byte(&self, at: usize) -> u8 {
        if at < self.text.len() { self.text[at] } else { 0 }
    }

    #[inline(always)]
    pub fn is(&self, at: usize, class: u8) -> bool {
        is_class(self.byte(at), class)
    }

    /// The end of a run of bytes of a class.
    #[inline(always)]
    pub fn run(&self, mut at: usize, class: u8) -> usize {
        while self.is(at, class) {
            at += 1;
        }
        at
    }

    /// The same for `class::PATH`.
    #[inline(always)]
    fn path_run(&self, at: usize) -> usize {
        next_not_in(self.text, at, &PATHS, wide::PATH)
    }

    /// The end of a run of bytes that can continue a name.
    #[inline(always)]
    pub fn word_end(&self, at: usize) -> usize {
        next_not_in(self.text, at, &WORDS, wide::ID)
    }

    /// The end of the next token of a path, after its first one: `{PATH}|{PATH_SEG}|{PATH_CHAR}+`
    pub fn path_part_end(&self, start: usize) -> usize {
        let mut at = self.run(start, class::PATH);
        while self.byte(at) == b'/' {
            let next = self.run(at + 1, class::PATH);
            if next == at + 1 {
                return next;
            }
            at = next;
        }
        at
    }

    /// The end of the text that continues a path here. After the first token, a path can have `//`.
    pub fn path_rest(&self, mut at: usize) -> usize {
        while self.is(at, class::PATH) || self.byte(at) == b'/' {
            at += 1;
        }
        at
    }

    #[inline(always)]
    pub fn starts_interpolation(&self, at: usize) -> bool {
        self.byte(at) == b'$' && self.byte(at + 1) == b'{'
    }

    /// The end of the word that starts here, and the next byte after it that is no space.
    #[inline(always)]
    fn word(&self, at: usize) -> (usize, usize) {
        if let Some(bytes) = self.text.get(at..).and_then(|rest| rest.first_chunk::<32>()) {
            let (words, spaces) = two_classes(bytes, &WORDS, wide::ID, wide::SPACE);
            let end = (!words).trailing_zeros();
            let after = !(spaces as u64) >> end;
            let space = after.trailing_zeros();
            if end + space < 32 {
                return (at.wrapping_add(end as usize), at.wrapping_add((end + space) as usize));
            }
        }
        let end = self.word_end(at);
        (end, self.space_end(end))
    }

    /// The end of a run of space, without comments.
    #[inline(always)]
    pub fn space_end(&self, at: usize) -> usize {
        scan::space_end(self.text, at)
    }

    /// Skips space and comments.
    #[inline(always)]
    pub fn skip_space(&mut self) {
        // One space between two tokens is common.
        let mut first = self.byte(self.next);
        if first == b' ' {
            self.next += 1;
            first = self.byte(self.next);
        }
        // It is also true for `'` and `+`, not only for `#` and `/`.
        if first <= b' ' || first & 0xF3 == b'#' {
            self.skip_space_here();
        }
    }

    #[inline(never)]
    fn skip_space_here(&mut self) {
        loop {
            self.next = self.space_end(self.next);
            match (self.byte(self.next), self.byte(self.next + 1)) {
                (b'#', _) => self.next = line_end(self.text, self.next),
                (b'/', b'*') => match comment_end(self.text, self.next) {
                    Some(end) => self.next = end,
                    None => return,
                },
                _ => return,
            }
        }
    }

    /// After `let`: whether this is the old form `let { …; body = …; }`.
    pub fn opens_old_let(&self) -> bool {
        let mut ahead = *self;
        ahead.skip_space();
        ahead.byte(ahead.next) == b'{'
    }

    /// Goes over a token. A keyword is a name here.
    pub fn skip_token(&mut self) -> Tok {
        self.skip_space();
        let (kind, end) = self.scan(self.next);
        self.next = end;
        kind
    }

    pub fn token(&mut self, y: &mut Syms) -> Token {
        let mut token = Token::NONE;
        self.token_to(y, &mut token);
        token
    }

    /// As `token`. A result would go through memory twice, because it does not fit into a register.
    #[inline(always)]
    pub(crate) fn token_to(&mut self, y: &mut Syms, to: &mut Token) {
        self.skip_space();
        let at = self.next;
        let first = self.byte(at);
        let (kind, end) = if is_class(first, class::START) {
            let (end, next) = self.word(at);
            match self.longer_word(at, end) {
                Some(found) => found,
                None => {
                    self.next = next;
                    self.word_token(at, end, y, to);
                    return;
                }
            }
        } else if ALONE[first as usize] {
            (SINGLE[first as usize], at + 1)
        } else {
            self.scan_other(at, first)
        };
        self.next = end;
        *to = Token { kind, at: at as u32, end: end as u32, sym: 0 };
    }

    #[inline(always)]
    fn word_token(&self, at: usize, end: usize, y: &mut Syms, to: &mut Token) {
        let sym = y.intern_here(&self.text[at..end]);
        let keyword = sym.wrapping_sub(sym::FIRST_KEYWORD) as usize;
        let kind = if keyword < KEYWORDS.len() { KEYWORDS[keyword] } else { Tok::Id };
        *to = Token { kind, at: at as u32, end: end as u32, sym };
    }

    /// The token that starts at a byte, and its end. A keyword is an `Id` here.
    #[inline(always)]
    pub fn scan(&mut self, at: usize) -> (Tok, usize) {
        let first = self.byte(at);
        if !is_class(first, class::START) {
            return self.scan_other(at, first);
        }
        let end = self.word_end(at + 1);
        self.longer_word(at, end).unwrap_or((Tok::Id, end))
    }

    /// The path or the URI that starts with a word.
    #[inline(always)]
    fn longer_word(&mut self, at: usize, end: usize) -> Option<(Tok, usize)> {
        let can_be = at >= self.plain as usize && matches!(self.byte(end), b'/' | b'.' | b'+' | b':');
        if can_be { self.path_or_uri(at) } else { None }
    }

    #[inline(never)]
    fn scan_other(&mut self, at: usize, first: u8) -> (Tok, usize) {
        if is_class(first, class::PATH) || matches!(first, b'/' | b'~') {
            if at >= self.plain as usize
                && let Some(found) = self.path_or_uri(at)
            {
                return found;
            }
            if let Some(number) = self.number(at) {
                return number;
            }
        }
        if first == b'<'
            && let Some(end) = self.search_path_end(at)
        {
            return (Tok::SearchPath, end);
        }
        let (kind, length) = self.mark(at);
        (kind, at + length)
    }

    #[inline(never)]
    pub(crate) fn path_or_uri(&mut self, at: usize) -> Option<(Tok, usize)> {
        let stop = if self.byte(at) == b'~' { at + 1 } else { self.path_run(at) };
        match self.byte(stop) {
            b'/' => self.path_end(stop).map(|end| (Tok::Path, end)),
            b':' => self.uri_end(at).map(|end| (Tok::Uri, end)),
            _ => {
                self.plain = stop as u32;
                None
            }
        }
    }

    /// The end of a path whose first slash is here: PATH, HPATH, or one segment and a slash before a `${`.
    fn path_end(&self, slash: usize) -> Option<usize> {
        let mut at = slash;
        while self.byte(at) == b'/' && self.is(at + 1, class::PATH) {
            at = self.path_run(at + 1);
        }
        if self.byte(at) != b'/' {
            return Some(at);
        }
        if at > slash || self.starts_interpolation(at + 1) { Some(at + 1) } else { None }
    }

    pub(crate) fn uri_end(&self, at: usize) -> Option<usize> {
        let colon = self.run(at, class::SCHEME);
        if self.is(at, class::START) && self.byte(colon) == b':' && self.is(colon + 1, class::URI) {
            Some(self.run(colon + 1, class::URI))
        } else {
            None
        }
    }

    pub(crate) fn search_path_end(&self, at: usize) -> Option<usize> {
        let mut end = self.run(at + 1, class::PATH);
        if end == at + 1 {
            return None;
        }
        while self.byte(end) == b'/' && self.is(end + 1, class::PATH) {
            end = self.run(end + 1, class::PATH);
        }
        if self.byte(end) == b'>' { Some(end + 1) } else { None }
    }

    fn number(&self, at: usize) -> Option<(Tok, usize)> {
        let digits = self.run(at, class::DIGIT);
        let after_dot = digits + 1;
        let is_float = self.byte(digits) == b'.'
            && match digits - at {
                0 => self.is(after_dot, class::DIGIT),
                1 if self.byte(at) == b'0' => self.is(after_dot, class::DIGIT),
                _ => self.byte(at) != b'0',
            };
        if is_float {
            return Some((Tok::Float, self.exponent_end(self.run(after_dot, class::DIGIT))));
        }
        if digits > at { Some((Tok::Int, digits)) } else { None }
    }

    fn exponent_end(&self, at: usize) -> usize {
        if !matches!(self.byte(at), b'e' | b'E') {
            return at;
        }
        let digits = if matches!(self.byte(at + 1), b'+' | b'-') { at + 2 } else { at + 1 };
        if self.is(digits, class::DIGIT) { self.run(digits, class::DIGIT) } else { at }
    }

    /// An operator or a bracket, and its length.
    fn mark(&self, at: usize) -> (Tok, usize) {
        let (first, second) = (self.byte(at), self.byte(at + 1));
        if is_class(second, class::SECOND) {
            match (first, second) {
                (b'\'', b'\'') => return (Tok::IndStr, 2),
                (b'$', b'{') => return (Tok::DollarCurly, 2),
                (b'=', b'=') => return (Tok::Eq, 2),
                (b'!', b'=') => return (Tok::Ne, 2),
                (b'<', b'=') => return (Tok::Le, 2),
                (b'>', b'=') => return (Tok::Ge, 2),
                (b'&', b'&') => return (Tok::And, 2),
                (b'|', b'|') => return (Tok::Or, 2),
                (b'-', b'>') => return (Tok::Implies, 2),
                (b'/', b'/') => return (Tok::Update, 2),
                (b'+', b'+') => return (Tok::Concat, 2),
                (b'<', b'|') => return (Tok::PipeFrom, 2),
                (b'|', b'>') => return (Tok::PipeInto, 2),
                (b'.', b'.') if self.byte(at + 2) == b'.' => return (Tok::Ellipsis, 3),
                _ => {}
            }
        }
        if at >= self.text.len() { (Tok::Eof, 0) } else { (SINGLE[first as usize], 1) }
    }
}

const SINGLE: [Tok; 256] = {
    let mut table = [Tok::Unknown; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = single(i as u8);
        i += 1;
    }
    table
};

/// The bytes that are always a token of their own.
const ALONE: [bool; 256] = {
    let mut table = [false; 256];
    let bytes = b";,(){}[]:@?\"";
    let mut i = 0;
    while i < bytes.len() {
        table[bytes[i] as usize] = true;
        i += 1;
    }
    table
};

const fn single(c: u8) -> Tok {
    match c {
        // Nix stops at a zero byte, as if the text ends there.
        0 => Tok::Eof,
        b'"' => Tok::Str,
        b'<' => Tok::Lt,
        b'>' => Tok::Gt,
        b'!' => Tok::Not,
        b'+' => Tok::Add,
        b'-' => Tok::Sub,
        b'*' => Tok::Mul,
        b'/' => Tok::Div,
        b'?' => Tok::Question,
        b'=' => Tok::Assign,
        b';' => Tok::Semicolon,
        b':' => Tok::Colon,
        b',' => Tok::Comma,
        b'@' => Tok::At,
        b'.' => Tok::Dot,
        b'(' => Tok::ParenOpen,
        b')' => Tok::ParenClose,
        b'{' => Tok::BraceOpen,
        b'}' => Tok::BraceClose,
        b'[' => Tok::BracketOpen,
        b']' => Tok::BracketClose,
        _ => Tok::Unknown,
    }
}

/// `None` if it does not fit in 64 bits.
pub fn parse_integer(digits: &[u8]) -> Option<i64> {
    digits.iter().try_fold(0i64, |value, digit| value.checked_mul(10)?.checked_add((digit - b'0') as i64))
}

/// `None` where `strtod` reports ERANGE: too large, or not a normal number.
pub fn parse_float(text: &[u8]) -> Option<f64> {
    let text = str::from_utf8(text).ok()?;
    let value: f64 = text.parse().ok()?;
    let mantissa = text.split(['e', 'E']).next()?;
    let is_zero = mantissa.bytes().all(|c| matches!(c, b'0' | b'.'));
    (value.is_normal() || is_zero).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::check_class;

    #[test]
    fn wide_classes_are_the_same() {
        check_class(&WORDS, wide::ID, |c| is_class(c, class::ID));
        check_class(&WORDS, wide::SPACE, |c| is_class(c, class::SPACE));
        check_class(&PATHS, wide::PATH, |c| is_class(c, class::PATH));
        check_class(&COMMENTS, wide::LINE_END, |c| c == b'\n' || c == b'\r');
        check_class(&COMMENTS, wide::STAR, |c| c == b'*');
    }

    fn kinds(text: &str) -> Vec<(Tok, String)> {
        let mut syms = Syms::new();
        let mut lexer = Lexer::new(text.as_bytes(), 0);
        let mut found = Vec::new();
        loop {
            let token = lexer.token(&mut syms);
            if token.kind == Tok::Eof {
                return found;
            }
            found.push((token.kind, text[token.at as usize..token.end as usize].to_string()));
        }
    }

    fn check(text: &str, expected: &[(Tok, &str)]) {
        let expected: Vec<(Tok, String)> = expected.iter().map(|(kind, text)| (*kind, text.to_string())).collect();
        assert_eq!(kinds(text), expected, "{text}");
    }

    #[test]
    fn longest_match() {
        check("a.b/c", &[(Tok::Path, "a.b/c")]);
        check("a'/b", &[(Tok::Id, "a'"), (Tok::Path, "/b")]);
        check("1.5/2", &[(Tok::Path, "1.5/2")]);
        check("x:x", &[(Tok::Uri, "x:x")]);
        check("x: x", &[(Tok::Id, "x"), (Tok::Colon, ":"), (Tok::Id, "x")]);
        check("a+b:c", &[(Tok::Uri, "a+b:c")]);
        check("a_b:c", &[(Tok::Id, "a_b"), (Tok::Colon, ":"), (Tok::Id, "c")]);
        check("a -b/c", &[(Tok::Id, "a"), (Tok::Path, "-b/c")]);
        check("a->b", &[(Tok::Id, "a-"), (Tok::Gt, ">"), (Tok::Id, "b")]);
        check("~/x", &[(Tok::Path, "~/x")]);
        check("./a/${x}", &[(Tok::Path, "./a/"), (Tok::DollarCurly, "${"), (Tok::Id, "x"), (Tok::BraceClose, "}")]);
        check("a / b", &[(Tok::Id, "a"), (Tok::Div, "/"), (Tok::Id, "b")]);
        check("a.b.c/d", &[(Tok::Path, "a.b.c/d")]);
        check("a_b.c:d", &[(Tok::Id, "a_b"), (Tok::Dot, "."), (Tok::Uri, "c:d")]);
        check("a.b_c d/e", &[(Tok::Id, "a"), (Tok::Dot, "."), (Tok::Id, "b_c"), (Tok::Path, "d/e")]);
        check("1:x", &[(Tok::Int, "1"), (Tok::Colon, ":"), (Tok::Id, "x")]);
        check("a'.b/c", &[(Tok::Id, "a'"), (Tok::Path, ".b/c")]);
        check("<a/b> <a", &[(Tok::SearchPath, "<a/b>"), (Tok::Lt, "<"), (Tok::Id, "a")]);
    }

    #[test]
    fn numbers() {
        check(
            "1 1.5 1. .5 0.5 1.e3",
            &[
                (Tok::Int, "1"),
                (Tok::Float, "1.5"),
                (Tok::Float, "1."),
                (Tok::Float, ".5"),
                (Tok::Float, "0.5"),
                (Tok::Float, "1.e3"),
            ],
        );
        check("1e3", &[(Tok::Int, "1"), (Tok::Id, "e3")]);
        check("0.", &[(Tok::Int, "0"), (Tok::Dot, ".")]);
    }

    #[test]
    fn comments_of_all_sizes() {
        for size in 0..40 {
            for end in ["\n", "\r", "\u{e9}\n"] {
                let text = format!("a #{}{end}{} b", "x".repeat(size), " ".repeat(size));
                check(&text, &[(Tok::Id, "a"), (Tok::Id, "b")]);
            }
            check(&format!("a #{}", "x".repeat(size)), &[(Tok::Id, "a")]);
            check(&format!("a /*{}*/ b", "x".repeat(size)), &[(Tok::Id, "a"), (Tok::Id, "b")]);
        }
        check("a /* b", &[(Tok::Id, "a"), (Tok::Div, "/"), (Tok::Mul, "*"), (Tok::Id, "b")]);
        check("a /*/", &[(Tok::Id, "a"), (Tok::Div, "/"), (Tok::Mul, "*"), (Tok::Div, "/")]);
    }

    #[test]
    fn space_and_comments() {
        check(
            "a # b\n /* c * / */ d ... or if",
            &[(Tok::Id, "a"), (Tok::Id, "d"), (Tok::Ellipsis, "..."), (Tok::Id, "or"), (Tok::If, "if")],
        );
    }
}
