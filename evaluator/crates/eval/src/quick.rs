//! The fast check of a whole text: grammar, double names, free names, and the ends that `skip.rs` finds.
//!
//! It makes no tree and no message. It says "no error", or that it is not sure. Then `exact.rs` reads the text again.
//!
//! Each function starts at the place of a token and gives the place of the token after what it read. If it is not sure, it
//! gives the end of the text, where nothing can follow. So all its callers stop there, too, without a test for errors.

mod names;
mod runs;

use crate::lex::{Dialect, Lexer, Tok, class, comment_end, is_class, line_end, parse_float};
use crate::padded::{Padded, Text};
use crate::parse::MAX_FORMALS;
use crate::skip::{indented_mark, is_in_word, skip_group, skip_value, string_mark};
use crate::strings::unescaped;
use crate::word::NONE;

use names::{Key, Keyword, Name, Names};
use runs::Runs;

/// The parser uses native recursion, and a helper thread has a stack of 2 MiB.
/// Without optimization, the frames are much larger.
const MAX_DEPTH: u32 = if cfg!(debug_assertions) { 80 } else { 300 };

/// In `Entry::name`: the name is not known here.
const DYNAMIC: Name = NONE;

/// What a caller has to know about an expression. A set literal is the index of its last binding, and maybe `IS_RECURSIVE`.
type Kind = u32;
const OTHER: Kind = NONE;
/// A string that could be known without an evaluation, so it could be a static name.
const TEXT: Kind = NONE - 1;
const NO_BINDING: u32 = (1 << 30) - 1;
const IS_RECURSIVE: Kind = 1 << 30;

/// A binding of a set literal. `a.b = value` is a binding of `a`, and its value is a set with a binding of `b`.
#[derive(Clone, Copy)]
struct Entry {
    name: Name,
    /// The binding before this one in the same set.
    before: u32,
    value: Kind,
}

/// The last string or set that was a whole operand, with the parentheses around it.
#[derive(Clone, Copy)]
struct Literal {
    start: usize,
    /// The token after it.
    next: usize,
    kind: Kind,
}

const NO_LITERAL: Literal = Literal { start: usize::MAX, next: usize::MAX, kind: OTHER };

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Skips {
    pub right: u32,
    /// `skip.rs` was not sure, so the parser would read the text at once.
    pub unsure: u32,
    pub wrong: u32,
}

/// The tables of the check. They keep their memory from one text to the next.
pub struct Quick {
    tables: Option<Tables>,
    /// For tests: compare each binding and each group with the ends in `skip.rs`, and count the results. It takes much time.
    pub compare_skips: bool,
    pub skips: Skips,
}

struct Tables {
    runs: Runs,
    names: Names,
    /// Used names that no scope around them defines yet. An outer `let` or `rec` can still do it.
    free: Vec<Name>,
    /// The same for `inherit x` in a scope that is still open, which looks for `x` outside of the scope.
    free_outside: Vec<Name>,
    entries: Vec<Entry>,
    formals: Vec<Name>,
    path: Vec<Name>,
}

impl Quick {
    /// `globals` are the names that are defined in each file.
    pub fn new<'n>(globals: impl Iterator<Item = &'n [u8]>) -> Quick {
        let tables = Tables {
            runs: Runs::new(),
            names: Names::new(globals),
            free: Vec::new(),
            free_outside: Vec::new(),
            entries: Vec::new(),
            formals: Vec::new(),
            path: Vec::new(),
        };
        Quick { tables: Some(tables), compare_skips: false, skips: Skips::default() }
    }

    /// Whether Nix accepts the text without a warning, and `skip.rs` finds the right ends in it. `false` means "not sure".
    /// `extra` has the names of `scopedImport`.
    pub fn check(&mut self, text: Padded, dialect: Dialect, extra: &[Vec<u8>]) -> bool {
        let mut room = Names::room_for(text.len());
        loop {
            let mut tables = self.tables.take().expect("one check at a time");
            tables.begin(text, room, extra);
            let mut reader = Reader {
                text,
                dialect,
                tables,
                withs: 0,
                depth: 0,
                plain: 0,
                floor: 0,
                literal: NO_LITERAL,
                skips: self.compare_skips.then_some(self.skips),
            };
            let is_fine = reader.file();
            let is_full = reader.tables.names.is_full();
            self.skips = reader.skips.unwrap_or_default();
            self.tables = Some(reader.tables);
            if !is_full {
                return is_fine;
            }
            room *= 4;
        }
    }
}

impl Tables {
    fn begin(&mut self, text: Padded, room: usize, extra: &[Vec<u8>]) {
        self.runs.begin(text);
        self.names.begin(room, extra);
        self.free.clear();
        self.free_outside.clear();
        self.entries.clear();
        self.formals.clear();
        self.path.clear();
    }

    /// Drops the free names since a mark that are defined now.
    #[inline(always)]
    fn settle(&mut self, mark: usize) {
        if self.free.len() > mark {
            self.settle_all(mark);
        }
    }

    #[inline(never)]
    fn settle_all(&mut self, mark: usize) {
        let mut kept = mark;
        for i in mark..self.free.len() {
            let name = self.free[i];
            if !self.names.is_defined(name) {
                self.free[kept] = name;
                kept += 1;
            }
        }
        self.free.truncate(kept);
    }

    #[inline(always)]
    fn add_binding(&mut self, name: Name, before: u32, value: Kind) -> u32 {
        self.entries.push(Entry { name, before, value });
        self.entries.len() as u32 - 1
    }

    #[inline(always)]
    fn has_double(&mut self, last: u32) -> bool {
        self.names.new_list();
        let mut has_double = false;
        let mut at = last;
        while at != NO_BINDING {
            let entry = self.entries[at as usize];
            has_double |= entry.name != DYNAMIC && self.names.is_double(entry.name);
            at = entry.before;
        }
        has_double
    }

    fn push_bindings(&self, set: Kind, out: &mut Vec<Entry>) {
        let mut at = set & !IS_RECURSIVE;
        while at != NO_BINDING {
            let entry = self.entries[at as usize];
            if entry.name != DYNAMIC {
                out.push(entry);
            }
            at = entry.before;
        }
    }

    /// `ParserState::addAttr` for the bindings of one set, where a name occurs more than once.
    ///
    /// Two set literals for one name become one. If one of them is `rec`, the scopes change, which is too hard for here.
    #[inline(never)]
    fn can_merge(&self, mut bindings: Vec<Entry>) -> bool {
        bindings.sort_unstable_by_key(|entry| entry.name);
        bindings.chunk_by(|a, b| a.name == b.name).filter(|same| same.len() > 1).all(|same| {
            let mut inner = Vec::new();
            for entry in same {
                if matches!(entry.value, OTHER | TEXT) || entry.value & IS_RECURSIVE != 0 {
                    return false;
                }
                self.push_bindings(entry.value, &mut inner);
            }
            self.can_merge(inner)
        })
    }
}

/// Where a token starts, and its first byte. After the last token it is the end of the text and 0.
#[derive(Clone, Copy)]
struct Place {
    at: usize,
    byte: u8,
}

struct Word {
    key: Key,
    end: usize,
    next: Place,
}

struct Reader<'t> {
    text: Padded<'t>,
    dialect: Dialect,
    tables: Tables,
    /// The number of `with` around this place. Inside of one, each name can be defined.
    withs: u32,
    depth: u32,
    /// No path and no URI starts before this byte, as in `Lexer`.
    plain: usize,
    /// The last indented string or comment ended here. Its end looks like a part of a name.
    floor: usize,
    literal: Literal,
    skips: Option<Skips>,
}

/// What the first byte of a token says about it.
mod start {
    /// Nothing: the token after an operand or after a whole expression.
    pub const END: u8 = 0;
    pub const WORD: u8 = 1;
    pub const STRING: u8 = 2;
    pub const QUOTE: u8 = 3;
    pub const SET: u8 = 4;
    pub const LIST: u8 = 5;
    pub const GROUP: u8 = 6;
    /// `lex.rs` has to say it: a number, a path, or an operator.
    pub const OTHER: u8 = 7;
    /// One more bit, for the first byte of an operator.
    pub const OPERATOR: u8 = 8;
}

const STARTS: [u8; 256] = {
    let mut table = [start::END; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = match i as u8 {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => start::WORD,
            b'"' => start::STRING,
            b'\'' => start::QUOTE,
            b'{' => start::SET,
            b'[' => start::LIST,
            b'(' => start::GROUP,
            b'0'..=b'9' | b'.' | b'~' => start::OTHER,
            b'+' | b'-' | b'/' | b'<' => start::OTHER | start::OPERATOR,
            b'*' | b'=' | b'!' | b'>' | b'&' | b'|' | b'?' => start::END | start::OPERATOR,
            _ => start::END,
        };
        i += 1;
    }
    table
};

impl Reader<'_> {
    fn file(&mut self) -> bool {
        let first = self.after(0);
        let end = self.expr(first);
        // A failure gives this place, too, but it also sets `depth`.
        end.at == self.text.len() && self.depth == 0 && self.tables.free.is_empty()
    }

    /// The place that means "not sure".
    #[cold]
    #[inline(never)]
    fn stop(&mut self) -> Place {
        // Nothing sets it back to 0.
        self.depth = 1 << 30;
        Place { at: self.text.len(), byte: 0 }
    }

    #[inline(always)]
    fn byte(&self, at: usize) -> u8 {
        self.text.byte(at)
    }

    /// The first token from this byte on.
    #[inline(always)]
    fn after(&mut self, at: usize) -> Place {
        let at = self.tables.runs.space_end(self.text, at);
        self.token_after_space(at)
    }

    #[inline(always)]
    fn token_after_space(&mut self, at: usize) -> Place {
        let byte = self.byte(at);
        // It is true for `#` and `/`, which can start a comment, and for `'` and `+`.
        if byte & 0xF3 == b'#' { self.after_comments(at) } else { Place { at, byte } }
    }

    #[inline(never)]
    fn after_comments(&mut self, mut at: usize) -> Place {
        loop {
            at = match (self.byte(at), self.byte(at + 1)) {
                (b'#', _) => line_end(self.text, at),
                (b'/', b'*') => match comment_end(self.text, at) {
                    Some(end) if !is_in_word(self.text, self.floor, at) => {
                        self.floor = end;
                        end
                    }
                    _ => return self.stop(),
                },
                (byte, _) => return Place { at, byte },
            };
            at = self.tables.runs.space_end(self.text, at);
        }
    }

    #[inline(always)]
    fn word(&mut self, at: usize) -> Word {
        let (end, next) = self.tables.runs.word(self.text, at);
        let next = self.token_after_space(next);
        Word { key: Key::new(self.text, at, end), end, next }
    }

    #[inline(always)]
    fn number(&mut self, at: usize, word: &Word) -> Name {
        self.tables.names.number(self.text, at, word.end, word.key)
    }

    /// Whether the word is the start of a path or a URI. `end` is its end.
    #[inline(always)]
    fn is_longer(&mut self, at: usize, end: usize) -> bool {
        match self.byte(end) {
            b'.' | b'/' | b'+' => at >= self.plain && self.is_path_or_uri(at),
            b':' => is_class(self.byte(end + 1), class::URI) && at >= self.plain && self.is_path_or_uri(at),
            _ => false,
        }
    }

    #[inline(never)]
    fn is_path_or_uri(&mut self, at: usize) -> bool {
        let mut lexer = Lexer::new(self.text, at);
        let found = lexer.path_or_uri(at).is_some();
        self.plain = lexer.plain as usize;
        found
    }

    #[inline(always)]
    fn expr(&mut self, p: Place) -> Place {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.stop();
        }
        let next = self.expr_here(p);
        self.depth -= 1;
        next
    }

    fn expr_here(&mut self, p: Place) -> Place {
        let next = match STARTS[p.byte as usize] {
            start::WORD => {
                let word = self.word(p.at);
                if self.is_longer(p.at, word.end) {
                    self.operand(p)
                } else {
                    match (word.key.keyword(), word.next.byte) {
                        (Keyword::No, b':') => return self.function(p.at, &word),
                        (Keyword::No, b'@') => {
                            let arg = self.number(p.at, &word);
                            let open = self.after(word.next.at + 1);
                            return if open.byte == b'{' { self.pattern_function(open, arg) } else { self.stop() };
                        }
                        (Keyword::No, _) => {
                            self.use_name(p.at, &word);
                            return self.rest_of_expr(word.next);
                        }
                        (Keyword::Rec, _) | (Keyword::Let, b'{') => self.operand(p),
                        (keyword, _) => return self.keyword_expr(keyword, word.next),
                    }
                }
            }
            start::SET if self.is_pattern(p) => return self.pattern_function(p, NONE),
            _ => self.operand(p),
        };
        self.operators(next)
    }

    #[inline(never)]
    fn keyword_expr(&mut self, keyword: Keyword, first: Place) -> Place {
        match keyword {
            Keyword::If => {
                let then = self.expr(first);
                let yes = self.after_keyword(then, Keyword::Then);
                let or_else = self.expr(yes);
                let no = self.after_keyword(or_else, Keyword::Else);
                self.expr(no)
            }
            Keyword::Assert => {
                let end = self.expr(first);
                let body = self.past(end, b';');
                self.expr(body)
            }
            Keyword::With => {
                let end = self.expr(first);
                let body = self.past(end, b';');
                self.withs += 1;
                let next = self.expr(body);
                self.withs -= 1;
                next
            }
            Keyword::Let => {
                let (last, body) = self.bindings::<true, true>(first);
                let next = self.expr(body);
                self.leave_scope(last);
                next
            }
            _ => self.stop(),
        }
    }

    /// The place after a token of one byte.
    #[inline(always)]
    fn past(&mut self, p: Place, byte: u8) -> Place {
        if p.byte == byte { self.after(p.at + 1) } else { self.stop() }
    }

    fn after_keyword(&mut self, p: Place, keyword: Keyword) -> Place {
        if STARTS[p.byte as usize] == start::WORD {
            let word = self.word(p.at);
            if word.key.keyword() == keyword {
                return word.next;
            }
        }
        self.stop()
    }

    /// `name: body`, from the name.
    #[inline(always)]
    fn function(&mut self, at: usize, word: &Word) -> Place {
        let arg = self.number(at, word);
        let body = self.after(word.next.at + 1);
        self.tables.names.define(arg);
        let next = self.expr(body);
        self.tables.names.undefine(arg);
        next
    }

    /// Whether the `{` starts a set pattern and not a set.
    fn is_pattern(&mut self, open: Place) -> bool {
        let first = self.after(open.at + 1);
        let end = match STARTS[first.byte as usize] {
            start::WORD => {
                let word_end = self.tables.runs.word_end(self.text, first.at);
                let next = self.after(word_end);
                if matches!(next.byte, b',' | b'?') {
                    return true;
                }
                next
            }
            _ if first.byte == b'.' => return true,
            _ => first,
        };
        end.byte == b'}' && matches!(self.after(end.at + 1).byte, b':' | b'@')
    }

    /// From the `{` of a set pattern. `arg` is the name before it, or `NONE`.
    fn pattern_function(&mut self, open: Place, arg: Name) -> Place {
        let (mark, free) = (self.tables.formals.len(), self.tables.free.len());
        if arg != NONE {
            self.add_formal(arg);
        }
        let first = self.after(open.at + 1);
        let close = self.formals(first);
        let mut colon = self.past(close, b'}');
        if colon.byte == b'@' {
            let name = self.after(colon.at + 1);
            if arg != NONE || STARTS[name.byte as usize] != start::WORD {
                return self.stop();
            }
            let word = self.word(name.at);
            if word.key.keyword() != Keyword::No || self.is_longer(name.at, word.end) {
                return self.stop();
            }
            let arg = self.number(name.at, &word);
            self.add_formal(arg);
            colon = word.next;
        }
        let body = self.past(colon, b':');
        let tables = &mut self.tables;
        tables.names.new_list();
        let formals = &tables.formals[mark..];
        if formals.len() > MAX_FORMALS || formals.iter().any(|&name| tables.names.is_double(name)) {
            return self.stop();
        }
        // A default can use the names after it.
        tables.settle(free);
        let next = self.expr(body);
        let tables = &mut self.tables;
        tables.formals[mark..].iter().for_each(|&name| tables.names.undefine(name));
        tables.formals.truncate(mark);
        next
    }

    #[inline(always)]
    fn add_formal(&mut self, name: Name) {
        self.tables.formals.push(name);
        self.tables.names.define(name);
    }

    /// The place of the `}`, if there is no error.
    fn formals(&mut self, mut p: Place) -> Place {
        while STARTS[p.byte as usize] == start::WORD {
            let word = self.word(p.at);
            if word.key.keyword() != Keyword::No {
                return self.stop();
            }
            let name = self.number(p.at, &word);
            self.add_formal(name);
            p = word.next;
            if p.byte == b'?' {
                let default = self.after(p.at + 1);
                p = self.expr(default);
            }
            if p.byte != b',' || self.tables.runs.is_over {
                return p;
            }
            p = self.after(p.at + 1);
        }
        if p.byte == b'.' && self.byte(p.at + 1) == b'.' && self.byte(p.at + 2) == b'.' {
            self.after(p.at + 3)
        } else {
            p
        }
    }

    #[inline(always)]
    fn use_name(&mut self, at: usize, word: &Word) {
        if self.withs > 0 {
            return;
        }
        let name = self.number(at, word);
        if !self.tables.names.is_defined(name) {
            self.tables.free.push(name);
        }
    }

    /// The operators after an operand, and their operands. The levels of the operators do not matter for an error, but two
    /// of `==` and `!=` cannot stand beside each other, and neither can two of `<`, `<=`, `>` and `>=`.
    #[inline(always)]
    fn operators(&mut self, p: Place) -> Place {
        if STARTS[p.byte as usize] & start::OPERATOR == 0 { p } else { self.operators_here(p) }
    }

    #[inline(never)]
    fn operators_here(&mut self, mut p: Place) -> Place {
        const EQUAL: u8 = 1;
        const LESS: u8 = 2;
        // The operators since the last one of a lower level.
        let mut seen = 0;
        let mut pipe = 0;
        loop {
            let length = match (p.byte, self.byte(p.at + 1)) {
                (b'-', b'>') | (b'|', b'|') | (b'&', b'&') => {
                    seen = 0;
                    2
                }
                (b'=' | b'!', b'=') => {
                    if seen & EQUAL != 0 {
                        return self.stop();
                    }
                    seen = EQUAL;
                    2
                }
                (b'|', b'>') | (b'<', b'|') => {
                    if !self.dialect.pipes || pipe != 0 && pipe != p.byte {
                        return self.stop();
                    }
                    (pipe, seen) = (p.byte, 0);
                    2
                }
                (b'<' | b'>', second) => {
                    if seen & LESS != 0 {
                        return self.stop();
                    }
                    seen |= LESS;
                    1 + (second == b'=') as usize
                }
                (b'+', b'+') | (b'/', b'/') => 2,
                (b'+' | b'-' | b'*' | b'/', _) => 1,
                (b'?', _) => {
                    let path = self.after(p.at + 1);
                    p = self.path(path);
                    // An argument cannot follow.
                    if self.arguments(p).at != p.at {
                        return self.stop();
                    }
                    continue;
                }
                _ => return p,
            };
            let operand = self.after(p.at + length);
            p = self.operand(operand);
        }
    }

    /// Prefix operators, and a value or a call.
    fn operand(&mut self, mut p: Place) -> Place {
        for _ in 0..MAX_DEPTH {
            let next = self.arguments(p);
            if next.at != p.at {
                return next;
            }
            match (p.byte, self.byte(p.at + 1)) {
                (b'!', b'=') | (b'-', b'>') => return self.stop(),
                (b'!' | b'-', _) => p = self.after(p.at + 1),
                _ => return self.stop(),
            }
        }
        self.stop()
    }

    /// All values from here on: a function and its arguments, or the items of a list. If there is none, it gives `p`.
    fn arguments(&mut self, mut p: Place) -> Place {
        loop {
            let next = match STARTS[p.byte as usize] & !start::OPERATOR {
                start::WORD => self.word_argument(p),
                start::STRING => self.string(p),
                start::QUOTE => self.indented_string(p),
                start::SET => self.set(p),
                start::LIST => self.list(p),
                start::GROUP => self.group(p),
                start::OTHER => self.other(p),
                _ => return p,
            };
            if self.tables.runs.is_over {
                return self.stop();
            }
            if next.at == p.at {
                return p;
            }
            p = self.rest_of_selection(next);
        }
    }

    #[inline(always)]
    fn word_argument(&mut self, p: Place) -> Place {
        let word = self.word(p.at);
        if self.is_longer(p.at, word.end) {
            return self.other(p);
        }
        match (word.key.keyword(), word.next.byte) {
            (Keyword::No, _) => {
                self.use_name(p.at, &word);
                word.next
            }
            (Keyword::Rec, b'{') => {
                let next = self.recursive_set(word.next);
                self.literal.start = p.at;
                next
            }
            // The old form of `let`. It is no set literal.
            (Keyword::Let, b'{') => self.recursive_set(word.next),
            // `a or` is a call with the variable `or`, for old programs. It can give a warning.
            (Keyword::Or, _) => self.stop(),
            _ => p,
        }
    }

    /// `.a.b` and `or c` after a value, if they are there.
    #[inline(always)]
    fn rest_of_selection(&mut self, p: Place) -> Place {
        if p.byte == b'.' { self.selection(p) } else { p }
    }

    fn selection(&mut self, dot: Place) -> Place {
        if !self.is_dot(dot.at) {
            return dot;
        }
        let first = self.after(dot.at + 1);
        let p = self.path(first);
        if p.byte == b'o' && self.is_or(p.at) {
            let first = self.after(p.at + 2);
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                return self.stop();
            }
            let next = self.one_value(first);
            self.depth -= 1;
            return next;
        }
        p
    }

    /// What comes after the first value of an expression.
    #[inline(always)]
    fn rest_of_expr(&mut self, p: Place) -> Place {
        let mut p = self.rest_of_selection(p);
        if STARTS[p.byte as usize] & !start::OPERATOR != start::END {
            p = self.arguments(p);
        }
        self.operators(p)
    }

    /// Whether this is not the start of a path or a number.
    #[inline(always)]
    fn is_dot(&mut self, at: usize) -> bool {
        at < self.plain || self.token(at).0 == Tok::Dot
    }

    /// The token at a byte and its end, as `lex.rs` finds them.
    #[inline(never)]
    fn token(&mut self, at: usize) -> (Tok, usize) {
        let mut lexer = Lexer::new(self.text, at);
        lexer.plain = self.plain as u32;
        let found = lexer.scan(at);
        self.plain = lexer.plain as usize;
        found
    }

    fn is_or(&mut self, at: usize) -> bool {
        self.byte(at + 1) == b'r' && self.token(at) == (Tok::Id, at + 2)
    }

    /// The names after a `.` or a `?`, with the first of them at `p`.
    fn path(&mut self, mut p: Place) -> Place {
        loop {
            p = self.path_name(p);
            if p.byte != b'.' || !self.is_dot(p.at) || self.tables.runs.is_over {
                return p;
            }
            p = self.after(p.at + 1);
        }
    }

    #[inline(always)]
    fn path_name(&mut self, p: Place) -> Place {
        match p.byte {
            b'"' => self.string(p),
            b'$' => self.interpolated_name(p),
            byte if is_class(byte, class::START) => {
                let word = self.word(p.at);
                let is_name = matches!(word.key.keyword(), Keyword::No | Keyword::Or);
                if is_name && !self.is_longer(p.at, word.end) { word.next } else { self.stop() }
            }
            _ => self.stop(),
        }
    }

    /// One argument of `arguments`.
    fn one_value(&mut self, p: Place) -> Place {
        let next = match STARTS[p.byte as usize] & !start::OPERATOR {
            start::WORD => self.word_argument(p),
            start::STRING => self.string(p),
            start::QUOTE => self.indented_string(p),
            start::SET => self.set(p),
            start::LIST => self.list(p),
            start::GROUP => self.group(p),
            start::OTHER => self.other(p),
            _ => p,
        };
        if next.at == p.at { self.stop() } else { self.rest_of_selection(next) }
    }

    fn list(&mut self, open: Place) -> Place {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.stop();
        }
        let first = self.after(open.at + 1);
        let end = self.arguments(first);
        self.depth -= 1;
        self.past(end, b']')
    }

    fn group(&mut self, open: Place) -> Place {
        let first = self.after(open.at + 1);
        let end = self.expr(first);
        let next = self.past(end, b')');
        self.compare_group(open.at, end.at);
        if self.literal.next == end.at && self.literal.start == first.at {
            self.literal = Literal { start: open.at, next: next.at, ..self.literal };
        }
        next
    }

    #[inline(always)]
    fn compare_group(&mut self, open: usize, close: usize) {
        if self.skips.is_some() {
            self.compare(skip_group(self.text, open as u32), close + 1);
        }
    }

    #[cold]
    fn compare(&mut self, found: Option<u32>, end: usize) {
        let Some(skips) = &mut self.skips else { return };
        match found {
            None => skips.unsure += 1,
            Some(found) if found as usize == end => skips.right += 1,
            // After an error, the end is not known.
            Some(_) if end >= self.text.len() => {}
            Some(_) => skips.wrong += 1,
        }
    }

    fn set(&mut self, open: Place) -> Place {
        let first = self.after(open.at + 1);
        let (last, next) = self.bindings::<false, false>(first);
        self.literal = Literal { start: open.at, next: next.at, kind: last };
        next
    }

    fn recursive_set(&mut self, open: Place) -> Place {
        let first = self.after(open.at + 1);
        let (last, next) = self.bindings::<true, false>(first);
        self.leave_scope(last);
        self.literal = Literal { start: open.at, next: next.at, kind: last | IS_RECURSIVE };
        next
    }

    fn leave_scope(&mut self, last: u32) {
        let mut at = last;
        while at != NO_BINDING {
            let entry = self.tables.entries[at as usize];
            if entry.name != DYNAMIC {
                self.tables.names.undefine(entry.name);
            }
            at = entry.before;
        }
    }

    /// Bindings and the `}` or the `in` after them. The result is the last binding, and the place after the end.
    ///
    /// If the set is recursive, its names are defined then.
    fn bindings<const RECURSIVE: bool, const LET: bool>(&mut self, mut p: Place) -> (u32, Place) {
        let (free, outside) = (self.tables.free.len(), self.tables.free_outside.len());
        let mut last = NO_BINDING;
        let end = loop {
            let name;
            if is_class(p.byte, class::START) {
                let word = self.word(p.at);
                match word.key.keyword() {
                    Keyword::No | Keyword::Or => {}
                    Keyword::Inherit => {
                        (last, p) = self.inherit::<RECURSIVE>(word.next, last);
                        continue;
                    }
                    Keyword::In if LET && !self.is_longer(p.at, word.end) => break word.next,
                    _ => return (last, self.stop()),
                }
                name = self.number(p.at, &word);
                p = word.next;
            } else if p.byte == b'}' && !LET {
                break self.after(p.at + 1);
            } else {
                (name, p) = self.quoted_or_dynamic_name(p);
                if LET && name == DYNAMIC {
                    return (last, self.stop());
                }
            }
            let path = self.tables.path.len();
            while p.byte == b'.' && !self.tables.runs.is_over {
                p = self.after(p.at + 1);
                let name;
                (name, p) = self.attribute_name(p);
                self.tables.path.push(name);
            }
            if p.byte != b'=' || self.tables.names.is_full() || self.tables.runs.is_over {
                return (last, self.stop());
            }
            if RECURSIVE && name != DYNAMIC {
                self.tables.names.define(name);
            }
            let start = self.after(p.at + 1);
            let (mut value, next) = self.value(start);
            p = self.past(next, b';');
            if self.tables.path.len() > path {
                value = self.nested(path, value);
            }
            last = self.tables.add_binding(name, last, value);
        };
        self.end_bindings::<RECURSIVE>(last, free, outside, end)
    }

    #[inline(always)]
    fn end_bindings<const RECURSIVE: bool>(
        &mut self,
        last: u32,
        free: usize,
        outside: usize,
        end: Place,
    ) -> (u32, Place) {
        let tables = &mut self.tables;
        if tables.has_double(last) {
            let mut bindings = Vec::new();
            tables.push_bindings(last, &mut bindings);
            if !tables.can_merge(bindings) {
                return (last, self.stop());
            }
        }
        if RECURSIVE {
            tables.settle(free);
            tables.free.extend(tables.free_outside.drain(outside..));
        }
        (last, end)
    }

    /// The value of a binding, and the token after it.
    #[inline(always)]
    fn value(&mut self, start: Place) -> (Kind, Place) {
        let mark = self.tables.entries.len();
        let next = if start.byte == b'"' { self.string_value(start) } else { self.expr(start) };
        if self.skips.is_some() {
            self.compare(skip_value(self.text, start.at as u32), next.at);
        }
        if self.literal.next == next.at && self.literal.start == start.at && self.literal.kind != TEXT {
            return (self.literal.kind, next);
        }
        // Nobody can ask for the sets inside of it.
        self.tables.entries.truncate(mark);
        (OTHER, next)
    }

    /// An expression that starts with a string. Most often it is only the string.
    #[inline(always)]
    fn string_value(&mut self, open: Place) -> Place {
        let next = self.string(open);
        if next.byte == b';' {
            return next;
        }
        self.rest_of_expr(next)
    }

    /// The set that a path of names makes around a value.
    fn nested(&mut self, path: usize, mut value: Kind) -> Kind {
        while self.tables.path.len() > path
            && let Some(name) = self.tables.path.pop()
        {
            value = self.tables.add_binding(name, NO_BINDING, value);
        }
        value
    }

    fn inherit<const RECURSIVE: bool>(&mut self, mut p: Place, mut last: u32) -> (u32, Place) {
        let has_source = p.byte == b'(';
        if has_source {
            p = self.group(p);
        }
        while p.byte != b';' {
            let name;
            (name, p) = self.attribute_name(p);
            if name == DYNAMIC || !self.tables.names.is_sure(name) || self.tables.runs.is_over {
                return (last, self.stop());
            }
            if !has_source && self.withs == 0 && !self.tables.names.is_defined(name) {
                if RECURSIVE { &mut self.tables.free_outside } else { &mut self.tables.free }.push(name);
            }
            if RECURSIVE {
                self.tables.names.define(name);
            }
            last = self.tables.add_binding(name, last, OTHER);
        }
        (last, self.after(p.at + 1))
    }

    /// A name in a set. No test for a path or a URI is necessary: a `/` or a `:` cannot follow the name.
    #[inline(always)]
    fn attribute_name(&mut self, p: Place) -> (Name, Place) {
        if !is_class(p.byte, class::START) {
            return self.quoted_or_dynamic_name(p);
        }
        let word = self.word(p.at);
        if !matches!(word.key.keyword(), Keyword::No | Keyword::Or) {
            return (DYNAMIC, self.stop());
        }
        (self.number(p.at, &word), word.next)
    }

    #[inline(never)]
    fn quoted_or_dynamic_name(&mut self, p: Place) -> (Name, Place) {
        if p.byte != b'"' {
            return (DYNAMIC, if p.byte == b'$' { self.interpolated_name(p) } else { self.stop() });
        }
        let end = string_mark(self.text, p.at + 1);
        if self.byte(end) == b'"' {
            let key = Key::new(self.text, p.at + 1, end);
            if !key.is_ascii() {
                return (DYNAMIC, self.stop());
            }
            let name = self.tables.names.number(self.text, p.at + 1, end, key);
            return (name, self.after(end + 1));
        }
        let next = self.string(p);
        if self.literal.start != p.at {
            return (DYNAMIC, next);
        }
        let Some(end) = skip_group(self.text, p.at as u32) else { return (DYNAMIC, self.stop()) };
        let (name, _) = unescaped(&self.text[p.at + 1..end as usize - 1]);
        match self.tables.names.number_of_escaped(&name) {
            Some(name) => (name, next),
            None => (DYNAMIC, self.stop()),
        }
    }

    /// `${…}` as a name.
    fn interpolated_name(&mut self, p: Place) -> Place {
        if self.byte(p.at + 1) != b'{' {
            return self.stop();
        }
        let first = self.after(p.at + 2);
        let end = self.expr(first);
        // Nix sees a string here before the evaluation.
        if self.literal.next == end.at && self.literal.start == first.at && self.literal.kind == TEXT {
            return self.stop();
        }
        self.past(end, b'}')
    }

    /// The value in a `${…}` of a string or a path. `at` is the byte after the `{`. The result is the byte after the `}`.
    #[inline(always)]
    fn interpolated(&mut self, at: usize) -> usize {
        let first = self.after(at);
        let end = self.expr(first);
        if end.byte == b'}' && !self.tables.runs.is_over { end.at + 1 } else { self.stop().at }
    }

    /// `"…"`, with the steps of `skip::string_part`. This one stops at a zero byte, too.
    fn string(&mut self, open: Place) -> Place {
        let mut at = open.at + 1;
        let mut is_text = true;
        loop {
            at = string_mark(self.text, at);
            match (self.byte(at), self.byte(at + 1)) {
                (b'"', _) => break,
                (b'$', b'{') => {
                    is_text = false;
                    at = self.interpolated(at + 2);
                }
                (b'\\', _) | (b'$', b'$') => at += 2,
                (b'$', _) => at += 1,
                _ => return self.stop(),
            }
        }
        let next = self.after(at + 1);
        if is_text {
            self.literal = Literal { start: open.at, next: next.at, kind: TEXT };
        }
        next
    }

    /// `''…''`, with the steps of `skip::indented_part`. This one stops at a zero byte, too.
    fn indented_string(&mut self, open: Place) -> Place {
        if self.byte(open.at + 1) != b'\'' || is_in_word(self.text, self.floor, open.at) {
            return self.stop();
        }
        let mut at = open.at + 2;
        // Nix knows `''${"a"}''` before the evaluation, too.
        let mut is_text = true;
        loop {
            at = indented_mark(self.text, at);
            match (self.byte(at), self.byte(at + 1)) {
                (b'$', b'{') => {
                    let first = at + 2;
                    at = self.interpolated(first);
                    is_text &= self.literal.next == at - 1 && self.literal.kind == TEXT;
                }
                (b'$', b'$') => at += 2,
                (b'\'', b'\'') => match self.byte(at + 2) {
                    b'\'' | b'$' => at += 3,
                    b'\\' => at += 4,
                    _ => break,
                },
                (b'$' | b'\'', _) => at += 1,
                _ => return self.stop(),
            }
        }
        self.floor = at + 2;
        let next = self.after(at + 2);
        if is_text {
            self.literal = Literal { start: open.at, next: next.at, kind: TEXT };
        }
        next
    }

    /// A number, a path or a URI. If there is none, it gives `p`.
    #[inline(never)]
    fn other(&mut self, p: Place) -> Place {
        let (token, end) = self.token(p.at);
        let text = &self.text[p.at..end];
        match token {
            // More digits can be too large for 64 bits.
            Tok::Int if text.len() <= 18 => self.after(end),
            Tok::Float if parse_float(text).is_some() => self.after(end),
            Tok::SearchPath => self.after(end),
            Tok::Path => self.path_literal(p.at, end),
            // `skip.rs` could see a string or a comment in it.
            Tok::Uri if !text.iter().any(|c| matches!(c, b'\'' | b'*')) => {
                let next = self.after(end);
                self.literal = Literal { start: p.at, next: next.at, kind: TEXT };
                next
            }
            Tok::Int | Tok::Float | Tok::Uri => self.stop(),
            _ => p,
        }
    }

    fn path_literal(&mut self, at: usize, end: usize) -> Place {
        if self.dialect.pure && self.byte(at) == b'~' {
            return self.stop();
        }
        if self.byte(end - 1) != b'/' && !(self.byte(end) == b'$' && self.byte(end + 1) == b'{') {
            return self.after(end);
        }
        self.path_with_values(end)
    }

    /// The rest of a path after its first token.
    fn path_with_values(&mut self, mut at: usize) -> Place {
        let lexer = Lexer::new(self.text, at);
        let (mut has_value, mut texts) = (false, 0);
        loop {
            if lexer.starts_interpolation(at) {
                at = self.interpolated(at + 2);
                has_value = true;
                continue;
            }
            let end = lexer.path_part_end(at);
            if end == at {
                break;
            }
            texts += 1;
            // As in `Parser::path_with_values`.
            if !has_value && texts > 1 {
                return self.stop();
            }
            at = end;
        }
        if !has_value || self.text[at - 1] == b'/' { self.stop() } else { self.after(at) }
    }
}
