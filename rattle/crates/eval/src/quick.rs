//! The fast check of a whole text: grammar, double names, free names, and the ends that `skip.rs` finds.
//!
//! It makes no tree and no message. It says "no error", or that it is not sure. Then `exact.rs` reads the text again.

use crate::lex::{Dialect, Lexer, Tok, Token, parse_float, parse_integer};
use crate::parse::MAX_FORMALS;
use crate::rank::Found;
use crate::skip::{find_marks, plain_end, skip_value};
use crate::strings::unescaped;
use crate::sym::{self, Syms};
use crate::table::Table;
use crate::word::{NONE, Sym};

/// The parser uses native recursion, and a helper thread has a stack of 2 MiB.
const MAX_DEPTH: u32 = 300;

/// What a caller has to know about an expression. A set literal is the index of its `Names`.
type Kind = u32;
const OTHER: Kind = NONE;
/// A string that could be known without an evaluation, so it could be a static name.
const TEXT: Kind = NONE - 1;
/// `a or`, which gives a warning as an argument.
const OLD_OR: Kind = NONE - 2;

/// In `Entry::name` and in a path.
const DYNAMIC: Sym = NONE;

/// A binding `name.path = value`. An inherited name has the value `OTHER`.
#[derive(Clone, Copy)]
struct Entry {
    name: Sym,
    /// The first of the names after `name`, in `paths`, and their number.
    path: u32,
    length: u32,
    value: Kind,
}

/// The bindings of a set literal, in `entries`.
#[derive(Clone, Copy)]
struct Names {
    first: u32,
    count: u32,
    recursive: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Skips {
    pub right: u32,
    /// `skip_value` was not sure, so the parser would read the value at once.
    pub unsure: u32,
    pub wrong: u32,
}

/// The tables of the check. They keep their memory, and the numbers of the names, from one text to the next.
pub struct Quick {
    syms: Syms,
    globals: Vec<Sym>,
    /// By symbol: how many scopes around this place define the name.
    defined: Table<u32>,
    /// By symbol: the number of the last list of names that had it.
    seen_in: Table<u32>,
    /// By symbol: the number of the last text that had it, and its hash or 0.
    made_in: Vec<(u32, u32)>,
    texts: u32,
    /// The names of the last text, in the order in which Nix makes their symbols.
    pub made: Vec<Found>,
    lists: u32,
    /// Used names that no scope around them defines yet. An outer `let` or `rec` can still do it.
    free: Vec<Sym>,
    /// The same for `inherit x` in a scope that is still open, which looks for `x` outside of the scope.
    free_outside: Vec<Sym>,
    /// The bindings of the sets that are not complete.
    open: Vec<Entry>,
    entries: Table<Entry>,
    paths: Table<Sym>,
    sets: Table<Names>,
    formals: Vec<Sym>,
    /// The brackets and quotes that `skip.rs` finds. This parser compares each one with its own.
    marks: Table<u32>,
    /// For tests: compare each binding with `skip_value`, and count the results. It takes much time.
    pub compare_skips: bool,
    pub skips: Skips,
}

impl Quick {
    /// `globals` are the names that are defined in each file.
    pub fn new<'n>(globals: impl Iterator<Item = &'n [u8]>) -> Quick {
        let mut syms = Syms::small();
        let globals = globals.map(|name| syms.intern(name)).collect();
        let mut quick = Quick {
            syms,
            globals,
            defined: Table::default(),
            seen_in: Table::default(),
            made_in: Vec::new(),
            texts: 0,
            made: Vec::new(),
            lists: 0,
            free: Vec::new(),
            free_outside: Vec::new(),
            open: Vec::new(),
            entries: Table::default(),
            paths: Table::default(),
            sets: Table::default(),
            formals: Vec::new(),
            marks: Table::default(),
            compare_skips: false,
            skips: Skips::default(),
        };
        quick.forget_scopes();
        quick
    }

    /// Whether Nix accepts the text without a warning, and `skip.rs` finds the right ends in it. `false` means "not sure".
    /// `extra` has the names of `scopedImport`.
    pub fn check(&mut self, text: &[u8], dialect: Dialect, extra: &[Vec<u8>]) -> bool {
        let extra: Vec<Sym> = extra.iter().map(|name| self.syms.intern(name)).collect();
        self.texts += 1;
        self.made.clear();
        extra.iter().for_each(|&name| self.define(name));
        let mut marks = std::mem::take(&mut self.marks);
        find_marks(text, &mut marks);
        let token = Token { kind: Tok::Eof, at: 0, end: 0, sym: 0 };
        let lexer = Lexer::new(text, 0);
        let mut reader = Reader { lexer, token, dialect, withs: 0, depth: 0, marks: marks.all(), state: self };
        let is_fine = reader.file().is_ok();
        marks.clear();
        self.marks = marks;
        extra.iter().for_each(|&name| self.undefine(name));
        if !is_fine {
            self.forget_scopes();
        }
        self.entries.clear();
        self.paths.clear();
        self.sets.clear();
        is_fine
    }

    /// Nix makes the symbol of a name now, if it has none.
    #[inline(always)]
    fn make(&mut self, name: Sym, at: u32) {
        if name as usize >= self.made_in.len() {
            self.make_room();
        }
        let (text, hash) = &mut self.made_in[name as usize];
        if *text != self.texts {
            *text = self.texts;
            if *hash == 0 {
                *hash = sym::hash(self.syms.text(name));
            }
            self.made.push(Found { at, hash: *hash });
        }
    }

    fn forget_scopes(&mut self) {
        self.defined.all_mut().fill(0);
        self.free.clear();
        self.free_outside.clear();
        self.open.clear();
        self.formals.clear();
        for i in 0..self.globals.len() {
            self.define(self.globals[i]);
        }
    }

    #[inline(always)]
    fn is_defined(&self, name: Sym) -> bool {
        name < self.defined.len() && self.defined.get(name) != 0
    }

    #[inline(always)]
    fn define(&mut self, name: Sym) {
        if name >= self.defined.len() {
            self.make_room();
        }
        self.defined[name as usize] += 1;
    }

    #[inline(always)]
    fn undefine(&mut self, name: Sym) {
        self.defined[name as usize] -= 1;
    }

    #[cold]
    #[inline(never)]
    fn make_room(&mut self) {
        let room = self.syms.len() / 4 * 5 + 1024;
        self.defined.fill_up(room, 0);
        self.seen_in.fill_up(room, 0);
        self.made_in.resize(room, (0, 0));
    }

    fn new_list(&mut self) {
        self.lists += 1;
        if (self.seen_in.len() as usize) < self.syms.len() {
            self.make_room();
        }
    }

    /// Whether the current list has the name already.
    #[inline(always)]
    fn is_double(&mut self, name: Sym) -> bool {
        std::mem::replace(&mut self.seen_in[name as usize], self.lists) == self.lists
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
            if !self.is_defined(name) {
                self.free[kept] = name;
                kept += 1;
            }
        }
        self.free.truncate(kept);
    }

    /// `ParserState::addAttr` for the bindings of one set, where a name occurs more than once.
    ///
    /// Two set literals for one name become one. If one of them is `rec`, the scopes change, which is too hard for here.
    #[inline(never)]
    fn can_merge(&self, mut items: Vec<Entry>) -> bool {
        items.retain(|item| item.name != DYNAMIC);
        items.sort_unstable_by_key(|item| item.name);
        items.chunk_by(|a, b| a.name == b.name).filter(|same| same.len() > 1).all(|same| {
            let mut inner = Vec::new();
            for item in same {
                if item.length > 0 {
                    let name = self.paths[item.path as usize];
                    inner.push(Entry { name, path: item.path + 1, length: item.length - 1, ..*item });
                    continue;
                }
                let Some(&names) = self.sets.all().get(item.value as usize) else { return false };
                if names.recursive {
                    return false;
                }
                inner.extend_from_slice(self.entries_of(names));
            }
            self.can_merge(inner)
        })
    }

    fn entries_of(&self, names: Names) -> &[Entry] {
        &self.entries.all()[names.first as usize..][..names.count as usize]
    }
}

/// `exact.rs` has to look at the text.
struct Unsure;

type Result<T> = std::result::Result<T, Unsure>;

struct Reader<'t> {
    lexer: Lexer<'t>,
    token: Token,
    dialect: Dialect,
    /// The number of `with` around this place. Inside of one, each name can be defined.
    withs: u32,
    depth: u32,
    /// Those that are left.
    marks: &'t [u32],
    state: &'t mut Quick,
}

const NOT_LEVEL: u8 = 14;
const HAS_LEVEL: u8 = 22;
const NEGATE_LEVEL: u8 = 24;

/// The level of a binary operator, the lowest level on its right side, and whether it can stand beside itself.
#[inline(always)]
fn binary(token: Tok) -> Option<(u8, u8, bool)> {
    Some(match token {
        Tok::Implies => (2, 2, true),
        Tok::Or => (4, 5, true),
        Tok::And => (6, 7, true),
        Tok::Eq | Tok::Ne => (8, 9, false),
        Tok::Lt | Tok::Gt | Tok::Le | Tok::Ge => (10, 11, false),
        Tok::Update => (12, 12, true),
        Tok::Add | Tok::Sub => (16, 17, true),
        Tok::Mul | Tok::Div => (18, 19, true),
        Tok::Concat => (20, 20, true),
        _ => return None,
    })
}

impl Reader<'_> {
    fn file(&mut self) -> Result<()> {
        self.advance();
        self.expr()?;
        if self.token.kind != Tok::Eof || !self.state.free.is_empty() {
            return Err(Unsure);
        }
        Ok(())
    }

    #[inline(always)]
    fn advance(&mut self) {
        self.token = self.lexer.token(&mut self.state.syms);
    }

    #[inline(always)]
    fn want(&mut self, kind: Tok) -> Result<()> {
        if self.token.kind != kind {
            return Err(Unsure);
        }
        self.advance();
        Ok(())
    }

    /// Goes over a bracket.
    #[inline(always)]
    fn bracket(&mut self, kind: Tok) -> Result<()> {
        self.mark(self.token.at)?;
        self.want(kind)
    }

    /// Compares the place of a bracket or a quote. `skip_group` is wrong in this text if they differ.
    #[inline(always)]
    fn mark(&mut self, at: u32) -> Result<()> {
        let Some((&place, rest)) = self.marks.split_first() else { return Err(Unsure) };
        self.marks = rest;
        if place == at { Ok(()) } else { Err(Unsure) }
    }

    #[inline(always)]
    fn is_or(&self) -> bool {
        self.token.kind == Tok::Id && self.token.sym == sym::OR
    }

    #[inline(always)]
    fn use_name(&mut self, name: Sym) {
        if !self.state.is_defined(name) && self.withs == 0 {
            self.state.free.push(name);
        }
    }

    #[inline(always)]
    fn deeper(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH { Err(Unsure) } else { Ok(()) }
    }

    fn expr(&mut self) -> Result<Kind> {
        self.deeper()?;
        let kind = self.expr_here()?;
        self.depth -= 1;
        Ok(kind)
    }

    #[inline(always)]
    fn expr_here(&mut self) -> Result<Kind> {
        let kind = self.token.kind;
        match kind {
            Tok::Id => return self.function_or_operators(),
            Tok::BraceOpen if self.is_pattern() => self.pattern_function(None)?,
            Tok::If => {
                self.advance();
                self.expr()?;
                self.want(Tok::Then)?;
                self.expr()?;
                self.want(Tok::Else)?;
                self.expr()?;
            }
            Tok::Assert => {
                self.advance();
                self.expr()?;
                self.want(Tok::Semicolon)?;
                self.expr()?;
            }
            Tok::With => {
                self.advance();
                self.expr()?;
                self.want(Tok::Semicolon)?;
                self.withs += 1;
                self.expr()?;
                self.withs -= 1;
            }
            Tok::Let if !self.lexer.opens_old_let() => {
                self.advance();
                let names = self.bindings(Tok::In, true)?;
                let names = self.state.sets[names as usize];
                if self.state.entries_of(names).iter().any(|entry| entry.name == DYNAMIC) {
                    return Err(Unsure);
                }
                self.advance();
                self.expr()?;
                self.leave_scope(names);
            }
            _ => return self.pipes(),
        }
        Ok(OTHER)
    }

    #[inline(always)]
    fn function_or_operators(&mut self) -> Result<Kind> {
        let next = self.lexer.byte(self.lexer.space_end(self.lexer.next));
        if !matches!(next, b':' | b'@' | b'#' | b'/') || self.is_or() {
            return self.pipes();
        }
        let saved = (self.lexer, self.token);
        let (arg, at) = (self.token.sym, self.token.at);
        self.advance();
        match self.token.kind {
            Tok::Colon => {
                self.advance();
                self.state.define(arg);
                self.expr()?;
                self.state.undefine(arg);
                self.state.make(arg, at);
                Ok(OTHER)
            }
            Tok::At => {
                self.advance();
                self.pattern_function(Some((arg, at)))?;
                Ok(OTHER)
            }
            _ => {
                (self.lexer, self.token) = saved;
                self.pipes()
            }
        }
    }

    /// Whether the `{` starts a set pattern and not a set.
    fn is_pattern(&mut self) -> bool {
        let saved = (self.lexer, self.token);
        self.advance();
        let answer = match self.token.kind {
            Tok::Ellipsis => true,
            Tok::BraceClose => self.is_pattern_end(),
            Tok::Id => {
                self.advance();
                match self.token.kind {
                    Tok::Comma | Tok::Question => true,
                    Tok::BraceClose => self.is_pattern_end(),
                    _ => false,
                }
            }
            _ => false,
        };
        (self.lexer, self.token) = saved;
        answer
    }

    fn is_pattern_end(&mut self) -> bool {
        self.advance();
        matches!(self.token.kind, Tok::Colon | Tok::At)
    }

    /// From the `{` of a set pattern. `arg` is the name before it, and its place.
    fn pattern_function(&mut self, mut arg: Option<(Sym, u32)>) -> Result<()> {
        let (mark, free) = (self.state.formals.len(), self.state.free.len());
        if let Some((arg, _)) = arg {
            self.add_formal(arg);
        }
        self.bracket(Tok::BraceOpen)?;
        self.formals()?;
        self.bracket(Tok::BraceClose)?;
        if self.token.kind == Tok::At {
            self.advance();
            if arg.is_some() || self.token.kind != Tok::Id || self.is_or() {
                return Err(Unsure);
            }
            self.add_formal(self.token.sym);
            arg = Some((self.token.sym, self.token.at));
            self.advance();
        }
        self.want(Tok::Colon)?;
        if self.state.formals.len() - mark > MAX_FORMALS {
            return Err(Unsure);
        }
        self.state.new_list();
        for i in mark..self.state.formals.len() {
            if self.state.is_double(self.state.formals[i]) {
                return Err(Unsure);
            }
        }
        // A default can use the names after it.
        self.state.settle(free);
        self.expr()?;
        for i in mark..self.state.formals.len() {
            self.state.undefine(self.state.formals[i]);
        }
        if let Some((arg, at)) = arg {
            self.state.make(arg, at);
        }
        self.state.formals.truncate(mark);
        Ok(())
    }

    #[inline(always)]
    fn add_formal(&mut self, name: Sym) {
        self.state.formals.push(name);
        self.state.define(name);
    }

    fn formals(&mut self) -> Result<()> {
        while self.token.kind != Tok::BraceClose {
            if self.token.kind == Tok::Ellipsis {
                self.advance();
                return Ok(());
            }
            if self.token.kind != Tok::Id || self.is_or() {
                return Err(Unsure);
            }
            let Token { sym: name, at, .. } = self.token;
            self.add_formal(name);
            self.advance();
            if self.token.kind == Tok::Question {
                self.advance();
                self.expr()?;
            }
            self.state.make(name, at);
            if self.token.kind != Tok::Comma {
                return Ok(());
            }
            self.advance();
        }
        // `{ , }` is no pattern, but no caller comes here with it.
        Ok(())
    }

    fn pipes(&mut self) -> Result<Kind> {
        let kind = self.operators(0)?;
        let pipe = self.token.kind;
        if !matches!(pipe, Tok::PipeFrom | Tok::PipeInto) {
            return Ok(kind);
        }
        if !self.dialect.pipes {
            return Err(Unsure);
        }
        while self.token.kind == pipe {
            self.advance();
            self.operators(0)?;
        }
        Ok(OTHER)
    }

    /// An expression of operators with at least this level.
    fn operators(&mut self, lowest: u8) -> Result<Kind> {
        let mut kind = match self.token.kind {
            Tok::Not => self.prefix(NOT_LEVEL)?,
            Tok::Sub => self.prefix(NEGATE_LEVEL)?,
            _ => self.application()?,
        };
        // The level of the last operator, if it cannot stand beside another one of its level.
        let mut single = 0;
        loop {
            if self.token.kind == Tok::Question {
                if HAS_LEVEL < lowest {
                    return Ok(kind);
                }
                single = 0;
                self.advance();
                self.path()?;
                kind = OTHER;
                continue;
            }
            let Some((level, right, chains)) = binary(self.token.kind) else { return Ok(kind) };
            if level < lowest {
                return Ok(kind);
            }
            if single == level {
                return Err(Unsure);
            }
            single = if chains { 0 } else { level };
            self.advance();
            self.operand(right)?;
            kind = OTHER;
        }
    }

    fn prefix(&mut self, level: u8) -> Result<Kind> {
        self.advance();
        self.operand(level)?;
        Ok(OTHER)
    }

    /// `a ++ b ++ …` and `!!…a` nest without `expr`.
    fn operand(&mut self, lowest: u8) -> Result<()> {
        self.deeper()?;
        self.operators(lowest)?;
        self.depth -= 1;
        Ok(())
    }

    #[inline(always)]
    fn starts_argument(&self) -> bool {
        match self.token.kind {
            Tok::Id => self.token.sym != sym::OR,
            Tok::Int | Tok::Float | Tok::Str | Tok::IndStr | Tok::Path | Tok::SearchPath | Tok::Uri => true,
            Tok::Rec | Tok::Let | Tok::ParenOpen | Tok::BraceOpen | Tok::BracketOpen => true,
            _ => false,
        }
    }

    fn application(&mut self) -> Result<Kind> {
        let kind = self.selection()?;
        if !self.starts_argument() {
            return Ok(if kind == OLD_OR { OTHER } else { kind });
        }
        while self.starts_argument() {
            self.argument()?;
        }
        Ok(OTHER)
    }

    /// An argument of a function or an item of a list.
    fn argument(&mut self) -> Result<()> {
        if self.selection()? == OLD_OR { Err(Unsure) } else { Ok(()) }
    }

    fn selection(&mut self) -> Result<Kind> {
        let kind = self.simple()?;
        self.after_simple(kind)
    }

    #[inline(always)]
    fn after_simple(&mut self, kind: Kind) -> Result<Kind> {
        if self.token.kind == Tok::Dot {
            self.advance();
            self.path()?;
            if self.is_or() {
                self.advance();
                self.deeper()?;
                if self.selection()? == OLD_OR {
                    return Err(Unsure);
                }
                self.depth -= 1;
            }
            return Ok(OTHER);
        }
        if self.is_or() {
            self.use_name(sym::OR);
            self.advance();
            return Ok(OLD_OR);
        }
        Ok(kind)
    }

    fn group(&mut self) -> Result<Kind> {
        self.bracket(Tok::ParenOpen)?;
        let kind = self.expr()?;
        self.bracket(Tok::ParenClose)?;
        Ok(kind)
    }

    /// The names after a `.` or a `?`.
    fn path(&mut self) -> Result<()> {
        loop {
            self.attribute_name()?;
            if self.token.kind != Tok::Dot {
                return Ok(());
            }
            self.advance();
        }
    }

    /// A symbol or `DYNAMIC`.
    fn attribute_name(&mut self) -> Result<Sym> {
        match self.token.kind {
            Tok::Id => {
                let Token { sym: name, at, .. } = self.token;
                self.state.make(name, at);
                self.advance();
                Ok(name)
            }
            Tok::Str => self.quoted_name(),
            Tok::DollarCurly => {
                // The place of the `{`.
                self.mark(self.token.at + 1)?;
                self.advance();
                let kind = self.expr()?;
                self.bracket(Tok::BraceClose)?;
                if kind == TEXT { Err(Unsure) } else { Ok(DYNAMIC) }
            }
            _ => Err(Unsure),
        }
    }

    fn quoted_name(&mut self) -> Result<Sym> {
        let (at, start) = (self.token.at, self.lexer.next);
        let end = plain_end(self.lexer.text, start);
        if self.lexer.byte(end) == b'"' {
            let name = self.state.syms.intern(&self.lexer.text[start..end]);
            self.state.make(name, at);
            self.mark(at)?;
            self.mark(end as u32)?;
            self.lexer.next = end + 1;
            self.advance();
            return Ok(name);
        }
        let close = self.marks.get(1).map_or(start, |&place| place as usize);
        if self.string(1)? != TEXT {
            return Ok(DYNAMIC);
        }
        let (name, _) = unescaped(&self.lexer.text[start..close]);
        let name = self.state.syms.intern(&name);
        self.state.make(name, at);
        Ok(name)
    }

    fn simple(&mut self) -> Result<Kind> {
        let Token { kind, at, end, sym } = self.token;
        match kind {
            Tok::Id => {
                if sym == sym::OR {
                    return Err(Unsure);
                }
                if sym != sym::CUR_POS {
                    self.use_name(sym);
                    self.state.make(sym, at);
                }
            }
            Tok::Int if parse_integer(&self.lexer.text[at as usize..end as usize]).is_none() => return Err(Unsure),
            Tok::Float if parse_float(&self.lexer.text[at as usize..end as usize]).is_none() => return Err(Unsure),
            Tok::Int | Tok::Float | Tok::SearchPath => {}
            Tok::Str => return self.string(1),
            Tok::IndStr => return self.string(2),
            Tok::Path => return self.path_literal(),
            Tok::Uri => {
                self.advance();
                return Ok(TEXT);
            }
            Tok::ParenOpen => return self.group(),
            Tok::BracketOpen => {
                self.deeper()?;
                self.bracket(Tok::BracketOpen)?;
                while self.token.kind != Tok::BracketClose {
                    self.argument()?;
                }
                self.mark(self.token.at)?;
                self.depth -= 1;
            }
            Tok::BraceOpen => return self.braces(false),
            Tok::Rec => {
                self.advance();
                return self.braces(true);
            }
            Tok::Let => {
                self.advance();
                self.braces(true)?;
                return Ok(OTHER);
            }
            _ => return Err(Unsure),
        }
        self.advance();
        Ok(OTHER)
    }

    fn braces(&mut self, recursive: bool) -> Result<Kind> {
        self.bracket(Tok::BraceOpen)?;
        let names = self.bindings(Tok::BraceClose, recursive)?;
        self.bracket(Tok::BraceClose)?;
        if recursive {
            self.leave_scope(self.state.sets[names as usize]);
        }
        Ok(names)
    }

    fn leave_scope(&mut self, names: Names) {
        for i in names.first..names.first + names.count {
            let name = self.state.entries[i as usize].name;
            if name != DYNAMIC {
                self.state.undefine(name);
            }
        }
    }

    /// Bindings up to `end`, which the caller reads. If the set is `recursive`, its names are defined then.
    fn bindings(&mut self, end: Tok, recursive: bool) -> Result<Kind> {
        let (mark, free, outside) = (self.state.open.len(), self.state.free.len(), self.state.free_outside.len());
        while self.token.kind != end {
            if self.token.kind == Tok::Inherit {
                self.inherit(recursive)?;
            } else {
                self.binding(recursive)?;
            }
        }
        self.state.new_list();
        let mut has_double = false;
        for i in mark..self.state.open.len() {
            let name = self.state.open[i].name;
            has_double |= name != DYNAMIC && self.state.is_double(name);
        }
        let state = &mut *self.state;
        if has_double && !state.can_merge(state.open[mark..].to_vec()) {
            return Err(Unsure);
        }
        let names = Names { first: state.entries.len(), count: (state.open.len() - mark) as u32, recursive };
        state.entries.extend(&state.open[mark..]);
        state.open.truncate(mark);
        state.sets.push(names);
        if recursive {
            state.settle(free);
            state.free.extend(state.free_outside.drain(outside..));
        }
        Ok(state.sets.len() - 1)
    }

    fn inherit(&mut self, recursive: bool) -> Result<()> {
        self.advance();
        let has_source = self.token.kind == Tok::ParenOpen;
        if has_source {
            self.group()?;
        }
        while self.token.kind != Tok::Semicolon {
            let name = self.attribute_name()?;
            if name == DYNAMIC {
                return Err(Unsure);
            }
            if !has_source && !self.state.is_defined(name) && self.withs == 0 {
                if recursive { &mut self.state.free_outside } else { &mut self.state.free }.push(name);
            }
            if recursive {
                self.state.define(name);
            }
            self.state.open.push(Entry { name, path: 0, length: 0, value: OTHER });
        }
        self.advance();
        Ok(())
    }

    fn binding(&mut self, recursive: bool) -> Result<()> {
        let name = self.attribute_name()?;
        let path = self.state.paths.len();
        while self.token.kind == Tok::Dot {
            self.advance();
            let name = self.attribute_name()?;
            self.state.paths.push(name);
        }
        let length = self.state.paths.len() - path;
        self.want(Tok::Assign)?;
        if recursive && name != DYNAMIC {
            self.state.define(name);
        }
        let start = self.token.at;
        let value = self.expr()?;
        if self.state.compare_skips {
            let skips = &mut self.state.skips;
            match skip_value(self.lexer.text, start) {
                None => skips.unsure += 1,
                Some(end) if end == self.token.at => skips.right += 1,
                Some(_) => skips.wrong += 1,
            }
        }
        self.want(Tok::Semicolon)?;
        self.state.open.push(Entry { name, path, length, value });
        Ok(())
    }

    /// The value in a `${…}`. `at` is the place of the `{`. The lexer is after the `}` then.
    fn interpolated(&mut self, at: usize) -> Result<Kind> {
        self.mark(at as u32)?;
        self.lexer.next = at + 1;
        self.advance();
        let kind = self.expr()?;
        self.mark(self.token.at)?;
        if self.token.kind != Tok::BraceClose {
            return Err(Unsure);
        }
        self.lexer.next = self.token.end as usize;
        Ok(kind)
    }

    /// `"…"` or `''…''`. The walk of `find_marks` read its text, so only the values are left.
    fn string(&mut self, quotes: usize) -> Result<Kind> {
        self.mark(self.token.at)?;
        let mut kind = TEXT;
        loop {
            let Some(&place) = self.marks.first() else { return Err(Unsure) };
            if self.lexer.byte(place as usize) != b'{' {
                self.marks = &self.marks[1..];
                self.lexer.next = place as usize + quotes;
                self.advance();
                return Ok(kind);
            }
            if self.interpolated(place as usize)? != TEXT || quotes == 1 {
                kind = OTHER;
            }
        }
    }

    fn path_literal(&mut self) -> Result<Kind> {
        let Token { at, end, .. } = self.token;
        if self.dialect.pure && self.lexer.byte(at as usize) == b'~' {
            return Err(Unsure);
        }
        let has_value = self.lexer.starts_interpolation(end as usize);
        if has_value || self.lexer.byte(end as usize - 1) == b'/' {
            self.path_with_values()?;
        }
        self.advance();
        Ok(OTHER)
    }

    fn path_with_values(&mut self) -> Result<()> {
        let (mut has_value, mut texts) = (false, 0);
        loop {
            let start = self.lexer.next;
            if self.lexer.starts_interpolation(start) {
                self.interpolated(start + 1)?;
                has_value = true;
                continue;
            }
            let end = self.lexer.path_part_end(start);
            if end == start {
                break;
            }
            texts += 1;
            // As in `Parser::path_with_values`.
            if !has_value && texts > 1 {
                return Err(Unsure);
            }
            self.lexer.next = end;
        }
        if !has_value || self.lexer.text[self.lexer.next - 1] == b'/' {
            return Err(Unsure);
        }
        Ok(())
    }
}
