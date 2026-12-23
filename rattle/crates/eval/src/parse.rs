//! The parser. It makes a flat tree, as N/parser.y accepts it.
//!
//! With `late`, it does not read long values. Such a node has the kind `Late`, and `gen.rs` makes its code at the first use.
//! So this parser does not find all errors of a text. That is the work of `check.rs`.

use crate::error::Msg;
use crate::lex::{Lexer, Tok, Token, next_of};
use crate::skip::{plain_end, skip_group, skip_value};
use crate::sym::{self, Syms};
use crate::table::{NumberMap, pair};
use crate::word::{NONE, Sym};

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SyntaxError {
    pub byte: u32,
    pub msg: Msg,
    /// The message ends with ` at ` and this position.
    pub other: Option<u32>,
}

pub type NodeId = u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum NodeKind {
    /// `a` is the low half, `b` the high half.
    Int,
    /// Index in `floats`.
    Float,
    /// A symbol. The text has at most `SHORT_TEXT` bytes.
    Text,
    /// Index in the texts.
    LongText,
    /// Index in the texts: a full path without a slash at its end.
    Path,
    /// `<a>`, with the symbol of its text.
    SearchPath,
    Var,
    CurPos,
    /// `a.b or c`. `b` is the index in `extra` of a path and the default (or `NONE`).
    Select,
    /// `a ? b`, with a path.
    Has,
    /// `b` is the index in `extra` of the number of arguments and the arguments.
    Call,
    /// Index in `lambdas`.
    Lambda,
    /// `a` is an index in `sets`, `b` the body.
    Let,
    /// Index in `sets`.
    Set,
    /// `b` items from `extra[a]`.
    List,
    /// `extra[b]` and the one after it are the two results.
    If,
    Assert,
    With,
    Not,
    Negate,
    Equal,
    NotEqual,
    Less,
    Greater,
    LessEqual,
    GreaterEqual,
    And,
    Or,
    Implies,
    Add,
    Sub,
    Mul,
    Div,
    Update,
    Concat,
    /// A string of `b` parts from `extra[a]`.
    Interpolation,
    /// A path of `b` parts. The first one is a `RawPath`.
    InterpolatedPath,
    /// Index in the texts: the start of a path. It can end with a slash.
    RawPath,
    /// The text from `a` to `b`, not read yet.
    Late,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Node {
    pub kind: NodeKind,
    /// The byte in the text.
    pub at: u32,
    pub a: u32,
    pub b: u32,
}

/// In a path or in `Binding::name`: not a symbol but the node of a dynamic name.
pub const DYNAMIC: u32 = 1 << 31;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BindingKind {
    Plain,
    /// `inherit x`. The value is a `Var` that belongs to the outer scope.
    Inherited,
    /// `inherit (e) x`. The value is an index in `sources`.
    InheritedFrom,
}

#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub name: u32,
    pub value: u32,
    pub at: u32,
    /// The next binding of this set, or `NONE`.
    pub next: u32,
    pub kind: BindingKind,
}

#[derive(Clone, Copy, Debug)]
pub struct SetLit {
    /// In the order of the source.
    pub first: u32,
    last: u32,
    pub count: u32,
    pub dynamic: u32,
    pub recursive: bool,
    /// The first of its `inherit (e)`, or `NONE`.
    pub sources: u32,
}

/// The `e` of an `inherit (e)`.
#[derive(Clone, Copy, Debug)]
pub struct Source {
    pub value: NodeId,
    pub next: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Formal {
    pub name: Sym,
    /// A node, or `NONE`.
    pub default: u32,
    pub at: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Lambda {
    /// The name of the argument, or `NONE`.
    pub arg: Sym,
    /// The first and the last + 1 of its `formals`, sorted by symbol. `NONE` if it has no set pattern.
    pub formals: (u32, u32),
    pub ellipsis: bool,
    pub body: NodeId,
    pub at: u32,
}

/// Longer texts are no symbols, but string objects.
pub const SHORT_TEXT: usize = 64;
/// Shorter values are read at once.
const LATE_VALUE: usize = 48;
const LATE_ARGUMENT: usize = 64;
/// Larger sets use a hash table to find a name.
const SMALL_SET: u32 = 16;

pub struct Tree {
    pub nodes: Vec<Node>,
    pub extra: Vec<u32>,
    pub root: NodeId,
    pub bindings: Vec<Binding>,
    pub sets: Vec<SetLit>,
    pub sources: Vec<Source>,
    pub lambdas: Vec<Lambda>,
    pub formals: Vec<Formal>,
    pub floats: Vec<f64>,
    text_spans: Vec<(u32, u32)>,
    text_bytes: Vec<u8>,
    /// The bindings of large sets: a number of the set over the whole life of the tree, and the name.
    names: NumberMap,
    sets_before: u32,
    pending: Vec<u32>,
}

impl Tree {
    pub fn new() -> Tree {
        Tree {
            nodes: Vec::with_capacity(1024),
            extra: Vec::new(),
            root: NONE,
            bindings: Vec::new(),
            sets: Vec::new(),
            sources: Vec::new(),
            lambdas: Vec::new(),
            formals: Vec::new(),
            floats: Vec::new(),
            text_spans: Vec::new(),
            text_bytes: Vec::new(),
            names: NumberMap::new(1 << 12),
            sets_before: 0,
            pending: Vec::new(),
        }
    }

    /// Makes it empty, but keeps the memory for the next text.
    fn clear(&mut self) {
        self.sets_before += self.sets.len() as u32;
        self.nodes.clear();
        self.extra.clear();
        self.root = NONE;
        self.bindings.clear();
        self.sets.clear();
        self.sources.clear();
        self.lambdas.clear();
        self.formals.clear();
        self.floats.clear();
        self.text_spans.clear();
        self.text_bytes.clear();
        self.pending.clear();
    }

    #[inline(always)]
    pub fn node(&self, n: NodeId) -> Node {
        self.nodes[n as usize]
    }

    pub fn text(&self, index: u32) -> &[u8] {
        let (start, end) = self.text_spans[index as usize];
        &self.text_bytes[start as usize..end as usize]
    }

    fn add_text(&mut self, bytes: &[u8]) -> u32 {
        let start = self.text_bytes.len() as u32;
        self.text_bytes.extend_from_slice(bytes);
        self.text_spans.push((start, self.text_bytes.len() as u32));
        self.text_spans.len() as u32 - 1
    }

    #[inline(always)]
    fn add(&mut self, kind: NodeKind, at: u32, a: u32, b: u32) -> NodeId {
        self.nodes.push(Node { kind, at, a, b });
        self.nodes.len() as u32 - 1
    }

    /// The items of a path: symbols, or `DYNAMIC` and a node.
    pub fn path(&self, at: u32) -> &[u32] {
        let count = self.extra[at as usize] as usize;
        &self.extra[at as usize + 1..][..count]
    }

    pub fn bindings_of(&self, set: u32) -> Bindings<'_> {
        Bindings { tree: self, next: self.sets[set as usize].first }
    }

    fn find(&self, set: u32, name: Sym) -> Option<u32> {
        let lit = self.sets[set as usize];
        if lit.count > SMALL_SET {
            return self.names.get(pair(self.sets_before + set, name));
        }
        let mut next = lit.first;
        while next != NONE {
            let binding = &self.bindings[next as usize];
            if binding.name == name {
                return Some(next);
            }
            next = binding.next;
        }
        None
    }

    /// Adds a binding whose name is not in the set.
    fn push_binding(&mut self, set: u32, binding: Binding) {
        let number = self.bindings.len() as u32;
        let uid = self.sets_before + set;
        if self.sets[set as usize].count == SMALL_SET {
            self.index_names(set, uid);
        }
        let lit = &mut self.sets[set as usize];
        lit.count += 1;
        if binding.name & DYNAMIC != 0 {
            lit.dynamic += 1;
        } else if lit.count > SMALL_SET {
            self.names.insert(pair(uid, binding.name), number);
        }
        if lit.last == NONE {
            lit.first = number;
        } else {
            self.bindings[lit.last as usize].next = number;
        }
        lit.last = number;
        self.bindings.push(Binding { next: NONE, ..binding });
    }

    fn index_names(&mut self, set: u32, uid: u32) {
        let mut next = self.sets[set as usize].first;
        while next != NONE {
            let binding = self.bindings[next as usize];
            if binding.name & DYNAMIC == 0 {
                self.names.insert(pair(uid, binding.name), next);
            }
            next = binding.next;
        }
    }

    fn add_source(&mut self, set: u32, value: NodeId) -> u32 {
        let lit = &mut self.sets[set as usize];
        self.sources.push(Source { value, next: lit.sources });
        lit.sources = self.sources.len() as u32 - 1;
        lit.sources
    }

    /// Moves the `inherit (e)` parts of one set to another one.
    fn move_sources(&mut self, from: u32, to: u32) {
        let first = std::mem::replace(&mut self.sets[from as usize].sources, NONE);
        if first == NONE {
            return;
        }
        let mut last = first;
        while self.sources[last as usize].next != NONE {
            last = self.sources[last as usize].next;
        }
        let lit = &mut self.sets[to as usize];
        self.sources[last as usize].next = lit.sources;
        lit.sources = first;
    }
}

pub struct Bindings<'t> {
    tree: &'t Tree,
    next: u32,
}

impl Iterator for Bindings<'_> {
    type Item = Binding;

    #[inline(always)]
    fn next(&mut self) -> Option<Binding> {
        if self.next == NONE {
            return None;
        }
        let binding = self.tree.bindings[self.next as usize];
        self.next = binding.next;
        Some(binding)
    }
}

/// The error is in `Parser::error`.
struct Bad;

type Result<T> = std::result::Result<T, Bad>;

struct Parser<'t> {
    lexer: Lexer<'t>,
    token: Token,
    syms: &'t mut Syms,
    dir: &'t [u8],
    late: bool,
    tree: &'t mut Tree,
    error: Option<SyntaxError>,
}

/// Reads a whole file. A relative path starts at `dir`.
pub fn parse(t: &[u8], y: &mut Syms, dir: &[u8], late: bool, out: &mut Tree) -> std::result::Result<(), SyntaxError> {
    run(Lexer::new(t, 0), y, dir, late, out, |token| token.kind == Tok::Eof)
}

/// Reads the value from `start` to `end`, which an earlier parse did not read. Values inside of it can be late again.
pub fn parse_at(
    t: &[u8],
    start: u32,
    end: u32,
    y: &mut Syms,
    dir: &[u8],
    out: &mut Tree,
) -> std::result::Result<(), SyntaxError> {
    run(Lexer::new(t, start as usize), y, dir, true, out, |token| token.at == end)
}

fn run(
    lexer: Lexer,
    syms: &mut Syms,
    dir: &[u8],
    late: bool,
    tree: &mut Tree,
    is_end: impl Fn(&Token) -> bool,
) -> std::result::Result<(), SyntaxError> {
    tree.clear();
    let token = Token { kind: Tok::Eof, at: 0, end: 0, sym: 0 };
    let mut parser = Parser { lexer, token, syms, dir, late, tree, error: None };
    parser.advance();
    let root = parser.expr();
    if let Ok(root) = root {
        if is_end(&parser.token) {
            parser.tree.root = root;
            return Ok(());
        }
        let Bad = parser.unexpected("end of file");
    }
    Err(parser.error.expect("an error"))
}

/// How a binary operator binds: its level, the lowest level on its right side, and whether it can stand beside itself.
struct Binary {
    level: u8,
    right: u8,
    kind: NodeKind,
    chains: bool,
}

const NOT_LEVEL: u8 = 14;
const HAS_LEVEL: u8 = 22;
const NEGATE_LEVEL: u8 = 24;

#[inline(always)]
fn binary(token: Tok) -> Option<Binary> {
    let (level, right, kind, chains) = match token {
        Tok::Implies => (2, 2, NodeKind::Implies, true),
        Tok::Or => (4, 5, NodeKind::Or, true),
        Tok::And => (6, 7, NodeKind::And, true),
        Tok::Eq => (8, 9, NodeKind::Equal, false),
        Tok::Ne => (8, 9, NodeKind::NotEqual, false),
        Tok::Lt => (10, 11, NodeKind::Less, false),
        Tok::Gt => (10, 11, NodeKind::Greater, false),
        Tok::Le => (10, 11, NodeKind::LessEqual, false),
        Tok::Ge => (10, 11, NodeKind::GreaterEqual, false),
        Tok::Update => (12, 12, NodeKind::Update, true),
        Tok::Add => (16, 17, NodeKind::Add, true),
        Tok::Sub => (16, 17, NodeKind::Sub, true),
        Tok::Mul => (18, 19, NodeKind::Mul, true),
        Tok::Div => (18, 19, NodeKind::Div, true),
        Tok::Concat => (20, 20, NodeKind::Concat, true),
        _ => return None,
    };
    Some(Binary { level, right, kind, chains })
}

impl Parser<'_> {
    #[inline(always)]
    fn advance(&mut self) {
        self.token = self.lexer.token(self.syms);
    }

    #[cold]
    #[inline(never)]
    fn fail(&mut self, byte: u32, msg: impl Into<Msg>) -> Bad {
        self.error = Some(SyntaxError { byte, msg: msg.into(), other: None });
        Bad
    }

    #[cold]
    #[inline(never)]
    fn unexpected(&mut self, wanted: &str) -> Bad {
        let Token { at, end, .. } = self.token;
        let found = &self.lexer.text[at as usize..end as usize];
        let found = if found.is_empty() { &b"end of file"[..] } else { found };
        let msg = Msg::new("syntax error, unexpected '").bytes(found).text("', expecting ").text(wanted);
        self.fail(at, msg)
    }

    #[inline(always)]
    fn want(&mut self, kind: Tok, name: &str) -> Result<()> {
        if self.token.kind != kind {
            return Err(self.unexpected(name));
        }
        self.advance();
        Ok(())
    }

    fn is_or(&self) -> bool {
        self.token.kind == Tok::Id && self.token.sym == sym::OR
    }

    #[inline(always)]
    fn node(&mut self, kind: NodeKind, at: u32, a: u32, b: u32) -> NodeId {
        self.tree.add(kind, at, a, b)
    }

    fn push_extra(&mut self, words: &[u32]) -> u32 {
        let at = self.tree.extra.len() as u32;
        self.tree.extra.extend_from_slice(words);
        at
    }

    /// Moves the items that are pending since `mark` to `extra`, after their count if `counted`.
    #[inline(always)]
    fn take_pending(&mut self, mark: usize, counted: bool) -> u32 {
        let at = self.tree.extra.len() as u32;
        if counted {
            self.tree.extra.push((self.tree.pending.len() - mark) as u32);
        }
        self.tree.extra.extend_from_slice(&self.tree.pending[mark..]);
        self.tree.pending.truncate(mark);
        at
    }

    fn expr(&mut self) -> Result<NodeId> {
        let (at, kind) = (self.token.at, self.token.kind);
        match kind {
            Tok::Id => self.function_or_operators(at),
            Tok::BraceOpen if self.is_pattern() => self.pattern_function(at, NONE),
            Tok::If => {
                self.advance();
                let condition = self.expr()?;
                self.want(Tok::Then, "'then'")?;
                let yes = self.expr()?;
                self.want(Tok::Else, "'else'")?;
                let no = self.expr()?;
                let results = self.push_extra(&[yes, no]);
                Ok(self.node(NodeKind::If, at, condition, results))
            }
            Tok::Assert => self.prefix(NodeKind::Assert),
            Tok::With => self.prefix(NodeKind::With),
            Tok::Let if !self.lexer.opens_old_let() => self.let_in(at),
            _ => self.operators(0),
        }
    }

    /// `assert a; b` or `with a; b`.
    fn prefix(&mut self, kind: NodeKind) -> Result<NodeId> {
        let at = self.token.at;
        self.advance();
        let first = self.expr()?;
        self.want(Tok::Semicolon, "';'")?;
        let body = self.expr()?;
        Ok(self.node(kind, at, first, body))
    }

    fn let_in(&mut self, at: u32) -> Result<NodeId> {
        let saved = (self.lexer, self.token);
        self.advance();
        if self.token.kind == Tok::BraceOpen {
            // A comment stands between `let` and `{`.
            (self.lexer, self.token) = saved;
            return self.operators(0);
        }
        let set = self.bindings(Tok::In)?;
        let lit = &mut self.tree.sets[set as usize];
        lit.recursive = true;
        if lit.dynamic != 0 {
            return Err(self.fail(at, "dynamic attributes not allowed in let"));
        }
        self.advance();
        let body = self.expr()?;
        Ok(self.node(NodeKind::Let, at, set, body))
    }

    #[inline(always)]
    fn function_or_operators(&mut self, at: u32) -> Result<NodeId> {
        let next = self.lexer.byte(self.lexer.space_end(self.lexer.next));
        if !matches!(next, b':' | b'@' | b'#' | b'/') || self.is_or() {
            return self.operators(0);
        }
        let saved = (self.lexer, self.token);
        let arg = self.token.sym;
        self.advance();
        match self.token.kind {
            Tok::Colon => {
                self.advance();
                let body = self.expr()?;
                self.tree.lambdas.push(Lambda { arg, formals: (NONE, NONE), ellipsis: false, body, at });
                Ok(self.node(NodeKind::Lambda, at, self.tree.lambdas.len() as u32 - 1, 0))
            }
            Tok::At => {
                self.advance();
                self.pattern_function(at, arg)
            }
            _ => {
                (self.lexer, self.token) = saved;
                self.operators(0)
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

    /// From the `{` of a set pattern. `arg` is the name before it, or `NONE`.
    fn pattern_function(&mut self, at: u32, mut arg: Sym) -> Result<NodeId> {
        self.want(Tok::BraceOpen, "'{'")?;
        let (mut formals, ellipsis) = self.formals()?;
        self.want(Tok::BraceClose, "'}'")?;
        if self.token.kind == Tok::At {
            self.advance();
            if arg != NONE || self.token.kind != Tok::Id || self.is_or() {
                return Err(self.unexpected("':'"));
            }
            arg = self.token.sym;
            self.advance();
        }
        self.want(Tok::Colon, "':'")?;
        self.sort_formals(at, arg, &mut formals)?;
        let body = self.expr()?;
        let first = self.tree.formals.len() as u32;
        self.tree.formals.extend_from_slice(&formals);
        let formals = (first, self.tree.formals.len() as u32);
        self.tree.lambdas.push(Lambda { arg, formals, ellipsis, body, at });
        Ok(self.node(NodeKind::Lambda, at, self.tree.lambdas.len() as u32 - 1, 0))
    }

    fn formals(&mut self) -> Result<(Vec<Formal>, bool)> {
        let mut formals = Vec::new();
        while self.token.kind != Tok::BraceClose {
            if self.token.kind == Tok::Ellipsis {
                self.advance();
                return Ok((formals, true));
            }
            if self.token.kind != Tok::Id || self.is_or() {
                return Err(self.unexpected("identifier"));
            }
            let Token { sym: name, at, .. } = self.token;
            self.advance();
            let mut default = NONE;
            if self.token.kind == Tok::Question {
                self.advance();
                default = self.expr()?;
            }
            formals.push(Formal { name, default, at });
            if self.token.kind != Tok::Comma {
                break;
            }
            self.advance();
        }
        Ok((formals, false))
    }

    fn sort_formals(&mut self, at: u32, arg: Sym, formals: &mut [Formal]) -> Result<()> {
        formals.sort_unstable_by_key(|formal| (formal.name, formal.at));
        let double = formals.windows(2).find(|two| two[0].name == two[1].name).map(|two| (two[1].name, two[1].at));
        let double = double.or_else(|| formals.iter().find(|formal| formal.name == arg).map(|_| (arg, at)));
        let Some((name, at)) = double else { return Ok(()) };
        let msg = Msg::new("duplicate formal function argument '").bytes(self.syms.text(name)).text("'");
        Err(self.fail(at, msg))
    }

    /// An expression of operators with at least this level.
    fn operators(&mut self, lowest: u8) -> Result<NodeId> {
        let at = self.token.at;
        let mut left = match self.token.kind {
            Tok::Not => {
                self.advance();
                let value = self.operators(NOT_LEVEL)?;
                self.node(NodeKind::Not, at, value, 0)
            }
            Tok::Sub => {
                self.advance();
                let value = self.operators(NEGATE_LEVEL)?;
                self.node(NodeKind::Negate, at, value, 0)
            }
            _ => self.application()?,
        };
        // The level of the last operator, if it cannot stand beside another one of its level.
        let mut single = 0;
        loop {
            let at = self.token.at;
            if self.token.kind == Tok::Question {
                if HAS_LEVEL < lowest {
                    return Ok(left);
                }
                if single == HAS_LEVEL {
                    return Err(self.unexpected("another operator"));
                }
                single = HAS_LEVEL;
                self.advance();
                let path = self.path()?;
                left = self.node(NodeKind::Has, at, left, path);
                continue;
            }
            let Some(operator) = binary(self.token.kind) else { return Ok(left) };
            if operator.level < lowest {
                return Ok(left);
            }
            if single == operator.level {
                return Err(self.unexpected("another operator"));
            }
            single = if operator.chains { 0 } else { operator.level };
            self.advance();
            let right = self.operators(operator.right)?;
            left = self.node(operator.kind, at, left, right);
        }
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

    fn application(&mut self) -> Result<NodeId> {
        let at = self.token.at;
        let function = self.selection()?;
        if !self.starts_argument() {
            return Ok(function);
        }
        let mark = self.tree.pending.len();
        while self.starts_argument() {
            let argument = self.argument()?;
            self.tree.pending.push(argument);
        }
        let arguments = self.take_pending(mark, true);
        Ok(self.node(NodeKind::Call, at, function, arguments))
    }

    fn selection(&mut self) -> Result<NodeId> {
        let at = self.token.at;
        let value = self.simple()?;
        if self.token.kind == Tok::Dot {
            self.advance();
            let path = self.path()?;
            let mut default = NONE;
            if self.is_or() {
                self.advance();
                default = self.selection()?;
            }
            let rest = self.push_extra(&[path, default]);
            return Ok(self.node(NodeKind::Select, at, value, rest));
        }
        if self.is_or() {
            // `a or` is a call with the variable `or`, for old programs.
            let or = self.node(NodeKind::Var, self.token.at, sym::OR, 0);
            self.advance();
            let arguments = self.push_extra(&[1, or]);
            return Ok(self.node(NodeKind::Call, at, value, arguments));
        }
        Ok(value)
    }

    /// The index in `extra` of the number of names and the names.
    fn path(&mut self) -> Result<u32> {
        let mark = self.tree.pending.len();
        loop {
            let name = self.attribute_name()?;
            self.tree.pending.push(name);
            if self.token.kind != Tok::Dot {
                return Ok(self.take_pending(mark, true));
            }
            self.advance();
        }
    }

    /// A symbol, or `DYNAMIC` and a node.
    fn attribute_name(&mut self) -> Result<u32> {
        let name = match self.token.kind {
            Tok::Id => {
                let name = self.token.sym;
                self.advance();
                return Ok(name);
            }
            Tok::Str => self.string()?,
            Tok::DollarCurly => {
                self.advance();
                let name = self.expr()?;
                self.want(Tok::BraceClose, "'}'")?;
                name
            }
            _ => return Err(self.unexpected("identifier")),
        };
        let node = self.tree.node(name);
        Ok(match node.kind {
            NodeKind::Text => node.a,
            NodeKind::LongText => self.syms.intern(self.tree.text(node.a)),
            _ => DYNAMIC | name,
        })
    }

    fn simple(&mut self) -> Result<NodeId> {
        let Token { kind, at, end, sym } = self.token;
        match kind {
            Tok::Id if sym == sym::OR => Err(self.unexpected("an expression")),
            Tok::Id => {
                self.advance();
                let kind = if sym == sym::CUR_POS { NodeKind::CurPos } else { NodeKind::Var };
                Ok(self.node(kind, at, sym, 0))
            }
            Tok::Int => self.integer(),
            Tok::Float => self.float(),
            Tok::Str => self.string(),
            Tok::IndStr => self.indented_string(),
            Tok::Path => self.path_literal(),
            Tok::SearchPath => {
                let name = self.syms.intern(&self.lexer.text[at as usize + 1..end as usize - 1]);
                self.advance();
                Ok(self.node(NodeKind::SearchPath, at, name, 0))
            }
            Tok::Uri => {
                let text = self.lexer.text;
                let uri = self.text_node(at, &text[at as usize..end as usize]);
                self.advance();
                Ok(uri)
            }
            Tok::ParenOpen => {
                self.advance();
                let value = self.expr()?;
                self.want(Tok::ParenClose, "')'")?;
                Ok(value)
            }
            Tok::BracketOpen => self.list(),
            Tok::BraceOpen => {
                let set = self.braces()?;
                Ok(self.node(NodeKind::Set, at, set, 0))
            }
            Tok::Rec => {
                self.advance();
                let set = self.braces()?;
                self.tree.sets[set as usize].recursive = true;
                Ok(self.node(NodeKind::Set, at, set, 0))
            }
            Tok::Let => {
                self.advance();
                let set = self.braces()?;
                self.tree.sets[set as usize].recursive = true;
                let set = self.node(NodeKind::Set, at, set, 0);
                let path = self.push_extra(&[1, sym::BODY]);
                let rest = self.push_extra(&[path, NONE]);
                Ok(self.node(NodeKind::Select, at, set, rest))
            }
            _ => Err(self.unexpected("an expression")),
        }
    }

    fn integer(&mut self) -> Result<NodeId> {
        let Token { at, end, .. } = self.token;
        let digits = &self.lexer.text[at as usize..end as usize];
        let mut value = 0i64;
        for digit in digits {
            match value.checked_mul(10).and_then(|value| value.checked_add((digit - b'0') as i64)) {
                Some(next) => value = next,
                None => return Err(self.fail(at, Msg::new("invalid integer '").bytes(digits).text("'"))),
            }
        }
        self.advance();
        Ok(self.node(NodeKind::Int, at, value as u32, (value >> 32) as u32))
    }

    fn float(&mut self) -> Result<NodeId> {
        let Token { at, end, .. } = self.token;
        let text = str::from_utf8(&self.lexer.text[at as usize..end as usize]).expect("digits");
        let value: f64 = text.parse().expect("a float");
        // `strtod` reports these with ERANGE.
        let mantissa = text.split(['e', 'E']).next().unwrap();
        let is_zero = mantissa.bytes().all(|c| matches!(c, b'0' | b'.'));
        if !value.is_finite() || !value.is_normal() && !is_zero {
            return Err(self.fail(at, format!("invalid float '{text}'")));
        }
        self.advance();
        self.tree.floats.push(value);
        Ok(self.node(NodeKind::Float, at, self.tree.floats.len() as u32 - 1, 0))
    }

    fn list(&mut self) -> Result<NodeId> {
        let at = self.token.at;
        self.advance();
        let mark = self.tree.pending.len();
        while self.token.kind != Tok::BracketClose {
            let item = self.argument()?;
            self.tree.pending.push(item);
        }
        self.advance();
        let count = (self.tree.pending.len() - mark) as u32;
        let first = self.take_pending(mark, false);
        Ok(self.node(NodeKind::List, at, first, count))
    }

    /// An argument of a function or an item of a list. The inside of long parentheses is not read.
    fn argument(&mut self) -> Result<NodeId> {
        if self.late
            && self.token.kind == Tok::ParenOpen
            && let Some(end) = skip_group(self.lexer.text, self.token.at)
            && (end - self.token.at) as usize > LATE_ARGUMENT
            && !self.continues_selection(end as usize)
        {
            let start = self.token.at + 1;
            self.lexer.next = end as usize;
            self.advance();
            return Ok(self.node(NodeKind::Late, start, start, end - 1));
        }
        self.selection()
    }

    /// Whether `.` or `or` can follow. It is also true in some other cases.
    fn continues_selection(&self, end: usize) -> bool {
        let next = self.lexer.space_end(end);
        match self.lexer.byte(next) {
            b'.' | b'#' | b'/' => true,
            b'o' => self.lexer.byte(next + 1) == b'r',
            _ => false,
        }
    }

    /// The value of a binding. A long one is not read.
    fn binding_value(&mut self) -> Result<NodeId> {
        let start = self.token.at;
        if self.late
            && let Some(end) = skip_value(self.lexer.text, start)
            && (end - start) as usize > LATE_VALUE
        {
            self.lexer.next = end as usize;
            self.advance();
            return Ok(self.node(NodeKind::Late, start, start, end));
        }
        self.expr()
    }

    /// Reads a value that `binding_value` left out.
    fn read_now(&mut self, n: NodeId) -> Result<()> {
        let node = self.tree.node(n);
        if node.kind != NodeKind::Late {
            return Ok(());
        }
        let saved = (self.lexer, self.token);
        self.lexer = Lexer::new(self.lexer.text, node.a as usize);
        self.advance();
        let value = self.expr()?;
        if self.token.at != node.b {
            return Err(self.unexpected("';'"));
        }
        self.tree.nodes[n as usize] = self.tree.node(value);
        (self.lexer, self.token) = saved;
        Ok(())
    }

    fn new_set(&mut self) -> u32 {
        let empty = SetLit { first: NONE, last: NONE, count: 0, dynamic: 0, recursive: false, sources: NONE };
        self.tree.sets.push(empty);
        self.tree.sets.len() as u32 - 1
    }

    fn braces(&mut self) -> Result<u32> {
        self.want(Tok::BraceOpen, "'{'")?;
        let set = self.bindings(Tok::BraceClose)?;
        self.advance();
        Ok(set)
    }

    /// Bindings up to `end`. The caller reads the end itself.
    fn bindings(&mut self, end: Tok) -> Result<u32> {
        let set = self.new_set();
        while self.token.kind != end {
            if self.token.kind == Tok::Inherit {
                self.inherit(set)?;
                continue;
            }
            let at = self.token.at;
            let path = self.path()?;
            self.want(Tok::Assign, "'.' or '='")?;
            let value = self.binding_value()?;
            self.want(Tok::Semicolon, "';'")?;
            self.bind_path(set, path, value, at)?;
        }
        Ok(set)
    }

    fn inherit(&mut self, set: u32) -> Result<()> {
        self.advance();
        let mut source = NONE;
        if self.token.kind == Tok::ParenOpen {
            self.advance();
            let value = self.expr()?;
            self.want(Tok::ParenClose, "')'")?;
            source = self.tree.add_source(set, value);
        }
        while self.token.kind != Tok::Semicolon {
            let at = self.token.at;
            let name = self.attribute_name()?;
            if name & DYNAMIC != 0 {
                return Err(self.fail(at, "dynamic attributes not allowed in inherit"));
            }
            let (kind, value) = if source == NONE {
                (BindingKind::Inherited, self.node(NodeKind::Var, at, name, 0))
            } else {
                (BindingKind::InheritedFrom, source)
            };
            if let Some(old) = self.tree.find(set, name) {
                return Err(self.already_defined(&[name], at, old));
            }
            self.tree.push_binding(set, Binding { name, value, at, next: NONE, kind });
        }
        self.advance();
        Ok(())
    }

    /// `a.b.c = value`.
    fn bind_path(&mut self, set: u32, path: u32, value: NodeId, at: u32) -> Result<()> {
        let count = self.tree.extra[path as usize] as usize;
        let mut set = set;
        for i in 1..count {
            let name = self.tree.extra[path as usize + i];
            set = self.inner_set(set, name, at, path, i)?;
        }
        let name = self.tree.extra[path as usize + count];
        let mut names = self.tree.path(path).to_vec();
        self.add_attribute(set, Binding { name, value, at, next: NONE, kind: BindingKind::Plain }, &mut names)
    }

    /// The set that `name` has in `set`, or a new one.
    fn inner_set(&mut self, set: u32, name: u32, at: u32, path: u32, length: usize) -> Result<u32> {
        if name & DYNAMIC == 0
            && let Some(old) = self.tree.find(set, name)
        {
            if let Some(inner) = self.set_of(old)? {
                return Ok(inner);
            }
            let names = self.tree.path(path)[..length].to_vec();
            return Err(self.already_defined(&names, at, old));
        }
        let inner = self.new_set();
        let value = self.node(NodeKind::Set, at, inner, 0);
        self.tree.push_binding(set, Binding { name, value, at, next: NONE, kind: BindingKind::Plain });
        Ok(inner)
    }

    /// The set literal of a binding, if its value is one.
    fn set_of(&mut self, binding: u32) -> Result<Option<u32>> {
        let binding = self.tree.bindings[binding as usize];
        if binding.kind != BindingKind::Plain {
            return Ok(None);
        }
        self.read_now(binding.value)?;
        let node = self.tree.node(binding.value);
        Ok(if node.kind == NodeKind::Set { Some(node.a) } else { None })
    }

    /// `ParserState::addAttr`: two set literals for one name become one set, also if one of them is `rec`.
    ///
    /// `names` is the whole path, for the message.
    fn add_attribute(&mut self, set: u32, binding: Binding, names: &mut Vec<u32>) -> Result<()> {
        let name = binding.name;
        let old = if name & DYNAMIC == 0 { self.tree.find(set, name) } else { None };
        let Some(old) = old else {
            self.tree.push_binding(set, binding);
            return Ok(());
        };
        let inner = self.set_of(old)?;
        let added = if binding.kind == BindingKind::Plain {
            self.read_now(binding.value)?;
            self.tree.node(binding.value)
        } else {
            Node { kind: NodeKind::Var, at: 0, a: 0, b: 0 }
        };
        let (Some(inner), NodeKind::Set) = (inner, added.kind) else {
            return Err(self.already_defined(names, binding.at, old));
        };
        self.tree.move_sources(added.a, inner);
        let mut next = self.tree.sets[added.a as usize].first;
        while next != NONE {
            let moved = self.tree.bindings[next as usize];
            next = moved.next;
            names.push(moved.name);
            self.add_attribute(inner, moved, names)?;
            names.pop();
        }
        Ok(())
    }

    #[cold]
    fn already_defined(&mut self, names: &[u32], at: u32, old: u32) -> Bad {
        let mut msg = Msg::new("attribute '");
        for (i, &name) in names.iter().enumerate() {
            if i > 0 {
                msg = msg.text(".");
            }
            msg = if name & DYNAMIC == 0 { msg.bytes(self.syms.text(name)) } else { msg.text("\"${...}\"") };
        }
        let other = Some(self.tree.bindings[old as usize].at);
        self.error = Some(SyntaxError { byte: at, msg: msg.text("' already defined"), other });
        Bad
    }

    fn text_node(&mut self, at: u32, text: &[u8]) -> NodeId {
        if text.len() <= SHORT_TEXT {
            let symbol = self.syms.intern(text);
            self.node(NodeKind::Text, at, symbol, 0)
        } else {
            let index = self.tree.add_text(text);
            self.node(NodeKind::LongText, at, index, 0)
        }
    }

    /// The parts of a string, or a plain text if there is no interpolation.
    fn join_parts(&mut self, at: u32, mut parts: Vec<NodeId>, rest: Vec<u8>, kind: NodeKind) -> NodeId {
        if parts.is_empty() {
            return self.text_node(at, &rest);
        }
        if !rest.is_empty() {
            parts.push(self.text_node(at, &rest));
        }
        let first = self.push_extra(&parts);
        self.node(kind, at, first, parts.len() as u32)
    }

    /// The value in a `${…}`. `at` is the byte after the `{`. The lexer is after the `}` then.
    fn interpolated(&mut self, at: usize) -> Result<NodeId> {
        self.lexer.next = at;
        self.advance();
        let value = self.expr()?;
        if self.token.kind != Tok::BraceClose {
            return Err(self.unexpected("'}'"));
        }
        self.lexer.next = self.token.end as usize;
        Ok(value)
    }

    fn string(&mut self) -> Result<NodeId> {
        let at = self.token.at;
        let text = self.lexer.text;
        let start = self.lexer.next;
        let mut next = plain_end(text, start);
        if self.lexer.byte(next) == b'"' {
            self.lexer.next = next + 1;
            let node = self.text_node(at, &text[start..next]);
            self.advance();
            return Ok(node);
        }
        let mut bytes = text[start..next].to_vec();
        let mut parts = Vec::new();
        loop {
            match self.lexer.byte(next) {
                b'"' => break,
                b'\\' if next + 1 < text.len() => {
                    bytes.push(unescape(text[next + 1]));
                    next += 2;
                }
                b'$' if self.lexer.byte(next + 1) == b'{' => {
                    if !bytes.is_empty() {
                        parts.push(self.text_node(at, &bytes));
                        bytes.clear();
                    }
                    parts.push(self.interpolated(next + 2)?);
                    next = self.lexer.next;
                }
                b'$' => {
                    let length = if self.lexer.byte(next + 1) == b'$' { 2 } else { 1 };
                    bytes.extend_from_slice(&text[next..next + length]);
                    next += length;
                }
                b'\r' => {
                    bytes.push(b'\n');
                    next += if self.lexer.byte(next + 1) == b'\n' { 2 } else { 1 };
                }
                _ if next >= text.len() || text[next] == b'\\' => return Err(self.unterminated()),
                0 => return Err(self.fail(at, "input string contains null bytes")),
                _ => unreachable!(),
            }
            let end = plain_end(text, next);
            bytes.extend_from_slice(&text[next..end]);
            next = end;
        }
        self.lexer.next = next + 1;
        let node = self.join_parts(at, parts, bytes, NodeKind::Interpolation);
        self.advance();
        Ok(node)
    }

    #[cold]
    fn unterminated(&mut self) -> Bad {
        self.fail(self.lexer.text.len() as u32, "syntax error, unexpected end of file, expecting '\"'")
    }

    fn indented_string(&mut self) -> Result<NodeId> {
        let at = self.token.at;
        let spaces_end = self.lexer.text[self.lexer.next..].iter().position(|&c| c != b' ').unwrap_or(0);
        if self.lexer.byte(self.lexer.next + spaces_end) == b'\n' {
            self.lexer.next += spaces_end + 1;
        }
        let pieces = self.indented_pieces()?;
        let (parts, rest) = self.strip_indentation(at, &pieces);
        let node = self.join_parts(at, parts, rest, NodeKind::Interpolation);
        self.advance();
        Ok(node)
    }

    /// The tokens between `''` and `''`, as the lexer of Nix cuts them.
    fn indented_pieces(&mut self) -> Result<Vec<Piece>> {
        let text = self.lexer.text;
        let mut pieces = Vec::new();
        let mut start = self.lexer.next;
        let mut next = start;
        loop {
            next = next_of(text, next, b'\'', b'$', 0);
            let (this, second, third) = (self.lexer.byte(next), self.lexer.byte(next + 1), self.lexer.byte(next + 2));
            if this == 0 {
                return Err(if next >= text.len() {
                    self.unterminated()
                } else {
                    self.fail(next as u32, "input string contains null bytes")
                });
            }
            // Pairs that stay a part of the plain text.
            let is_plain_pair = match this {
                b'$' => !matches!(second, b'{' | b'\''),
                _ => !matches!(second, b'\'' | b'$'),
            };
            if is_plain_pair && next + 1 < text.len() {
                next += 2;
                continue;
            }
            if next > start {
                pieces.push(Piece::Plain(start as u32, next as u32));
            }
            match (this, second, third) {
                (b'$', b'{', _) => {
                    pieces.push(Piece::Value(self.interpolated(next + 2)?));
                    next = self.lexer.next;
                }
                (b'$', _, _) => {
                    pieces.push(Piece::Escaped(b"$"));
                    next += 1;
                }
                (_, b'\'', b'$') => {
                    pieces.push(Piece::Escaped(b"$"));
                    next += 3;
                }
                (_, b'\'', b'\'') => {
                    pieces.push(Piece::Escaped(b"''"));
                    next += 3;
                }
                (_, b'\'', b'\\') if next + 3 < text.len() => {
                    pieces.push(Piece::Byte(unescape(text[next + 3])));
                    next += 4;
                }
                (_, b'\'', _) => {
                    self.lexer.next = next + 2;
                    return Ok(pieces);
                }
                _ => {
                    pieces.push(Piece::Escaped(b"'"));
                    next += 1;
                }
            }
            start = next;
        }
    }

    /// `ParserState::stripIndentation`. The result is the parts of the string and the text after the last value.
    fn strip_indentation(&mut self, at: u32, pieces: &[Piece]) -> (Vec<NodeId>, Vec<u8>) {
        let text = self.lexer.text;
        let indentation = common_indentation(text, pieces);
        let mut parts = Vec::new();
        let mut bytes = Vec::new();
        let mut line = Line { is_start: true, dropped: 0, indentation };
        for (i, piece) in pieces.iter().enumerate() {
            let from = bytes.len();
            match *piece {
                Piece::Value(node) => {
                    line.is_start = false;
                    line.dropped = 0;
                    if !bytes.is_empty() {
                        parts.push(self.text_node(at, &bytes));
                        bytes.clear();
                    }
                    parts.push(node);
                    continue;
                }
                Piece::Plain(start, end) => line.trim(&text[start as usize..end as usize], &mut bytes),
                Piece::Escaped(escaped) => line.trim(escaped, &mut bytes),
                Piece::Byte(c) => line.trim(&[c], &mut bytes),
            }
            if i + 1 == pieces.len() {
                drop_last_spaces(&mut bytes, from);
            }
        }
        (parts, bytes)
    }

    fn path_literal(&mut self) -> Result<NodeId> {
        let Token { at, end, .. } = self.token;
        let end = self.lexer.path_rest(end as usize);
        self.lexer.next = end;
        let text = &self.lexer.text[at as usize..end];
        let mut full = match text[0] {
            b'/' => Vec::new(),
            b'~' => crate::sys::env(b"HOME").unwrap_or_default(),
            _ => [self.dir, b"/"].concat(),
        };
        full.extend_from_slice(if text[0] == b'~' { &text[1..] } else { text });
        let mut full = canonical_path(&full);
        self.check_path_end(at, end)?;
        if !self.lexer.starts_interpolation(end) {
            let index = self.tree.add_text(&full);
            self.advance();
            return Ok(self.node(NodeKind::Path, at, index, 0));
        }
        if text.ends_with(b"/") {
            full.push(b'/');
        }
        let index = self.tree.add_text(&full);
        let mut parts = vec![self.node(NodeKind::RawPath, at, index, 0)];
        while self.lexer.starts_interpolation(self.lexer.next) {
            parts.push(self.interpolated(self.lexer.next + 2)?);
            let start = self.lexer.next;
            let end = self.lexer.path_rest(start);
            if end > start {
                let text = self.lexer.text;
                parts.push(self.text_node(start as u32, &text[start..end]));
                self.lexer.next = end;
                self.check_path_end(at, end)?;
            }
        }
        self.advance();
        let first = self.push_extra(&parts);
        Ok(self.node(NodeKind::InterpolatedPath, at, first, parts.len() as u32))
    }

    fn check_path_end(&mut self, start: u32, end: usize) -> Result<()> {
        if self.lexer.text[start as usize..end].ends_with(b"/") && !self.lexer.starts_interpolation(end) {
            return Err(self.fail(end as u32, "path has a trailing slash"));
        }
        Ok(())
    }
}

/// A token inside of `''…''`.
enum Piece {
    /// A part of the source text. Only its spaces count as indentation.
    Plain(u32, u32),
    Escaped(&'static [u8]),
    Byte(u8),
    Value(NodeId),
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

/// Removes the spaces after the last newline of the last piece, if nothing else is there.
fn drop_last_spaces(bytes: &mut Vec<u8>, from: usize) {
    if let Some(newline) = bytes[from..].iter().rposition(|&c| c == b'\n') {
        let line = from + newline + 1;
        if bytes[line..].iter().all(|&c| c == b' ') {
            bytes.truncate(line);
        }
    }
}

fn unescape(c: u8) -> u8 {
    match c {
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        c => c,
    }
}

/// `CanonPath`: absolute, without empty parts, `.` and `..`.
pub fn canonical_path(path: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in path.split(|&c| c == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let mut out = Vec::with_capacity(path.len());
    for part in parts {
        out.push(b'/');
        out.extend_from_slice(part);
    }
    if out.is_empty() {
        out.push(b'/');
    }
    out
}
