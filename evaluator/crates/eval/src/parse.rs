//! The parser. It makes a flat tree, as N/parser.y accepts it.
//!
//! With `late`, it does not read long values. Such a node has the kind `Late`, and `gen.rs` makes its code at the first use.
//! So this parser does not find all errors of a text. That is the work of `check.rs`.

use std::mem::take;

use crate::error::Msg;
use crate::lex::{Lexer, Tok, Token, parse_float, parse_integer};
use crate::padded::{Padded, PaddedCopy};
use crate::scan::{Tables, tables, two_classes};
use crate::skip::{is_short_value, plain_end, skip_group, skip_value};
use crate::strings::{Indented, Part, Piece, indented_start, indented_token, strip_indentation, unescape};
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

impl SyntaxError {
    /// A helper has to end, or the program starts again. Nobody sees it.
    pub(crate) fn nothing() -> SyntaxError {
        SyntaxError { byte: NONE, msg: Msg::default(), other: None }
    }
}

pub type NodeId = u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum NodeKind {
    /// `a` is the low half, `b` the high half.
    Int,
    /// Index in `floats`.
    Float,
    /// A symbol. The text has at most `SHORT_TEXT` bytes. `b` can be `JOINED`.
    Text,
    /// Index in the texts. `b` can be `JOINED`.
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

impl NodeKind {
    /// An operator between two sides. The node has the position of the operator, and `a` is the left side.
    pub fn is_infix(self) -> bool {
        OPERATORS.iter().any(|operator| operator.level != 0 && operator.kind == self)
    }

    /// Nix has no node of its own for these kinds, but a call. It adds the arguments of a call to the call that is its function,
    /// as in `(f a) b` and `(a - b) c`.
    pub fn is_call_in_nix(self) -> bool {
        use NodeKind::*;
        match self {
            Call | SearchPath | Negate | Less | Greater | Sub | Mul | Div => true,
            Int | Float | Text | LongText | Path | Var | CurPos | Select | Has | Lambda | Let | Set | List | If
            | Assert | With | Not | Equal | NotEqual | LessEqual | GreaterEqual | And | Or | Implies | Add | Update
            | Concat | Interpolation | InterpolatedPath | RawPath | Late => false,
        }
    }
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

/// Nix sees more than one string here, such as in `''a''$b''`. So this is no name of an attribute that Nix knows early, and
/// its value is a thunk.
pub const JOINED: u32 = 1;

impl Node {
    pub fn is_joined_text(self) -> bool {
        matches!(self.kind, NodeKind::Text | NodeKind::LongText) && self.b == JOINED
    }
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
    /// False for the inner set of a path such as `a.b = 1`. Nix has no position for it.
    pub has_braces: bool,
    /// The first of its `inherit (e)`, or `NONE`.
    pub sources: u32,
    /// The bit of each name. So a search for a new name reads no binding in most cases.
    marks: u64,
}

/// The `e` of an `inherit (e)`.
#[derive(Clone, Copy, Debug)]
pub struct Source {
    pub value: NodeId,
    /// The first byte after the parenthesis.
    pub at: u32,
    pub next: u32,
}

/// More names in a set pattern are an error of Nix.
pub const MAX_FORMALS: usize = 0xFFFF;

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

#[inline(always)]
pub fn is_late_value(start: u32, end: u32) -> bool {
    (end - start) as usize > LATE_VALUE
}

#[inline(always)]
pub fn is_late_argument(start: u32, end: u32) -> bool {
    (end - start) as usize > LATE_ARGUMENT
}

/// Larger sets use a hash table to find a name.
const SMALL_SET: u32 = 16;
/// The first size of `Tree::names`. It gets this size again when it has old names of many files.
const NAMES: usize = 1 << 12;

#[derive(Default)]
struct TextList {
    spans: Vec<(u32, u32)>,
    bytes: Vec<u8>,
}

impl TextList {
    /// Makes a text of the bytes that `write` adds. The result is its index.
    fn add(&mut self, write: impl FnOnce(&mut Vec<u8>)) -> u32 {
        let start = self.bytes.len() as u32;
        write(&mut self.bytes);
        self.spans.push((start, self.bytes.len() as u32));
        self.spans.len() as u32 - 1
    }
}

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
    texts: TextList,
    /// The bindings of large sets: a number of the set over the whole life of the tree, and the name.
    names: NumberMap,
    sets_before: u32,
    // What the rules around this place have so far. Each rule removes its part.
    pending: Vec<u32>,
    pending_formals: Vec<Formal>,
    pieces: Vec<Piece>,
    bytes: Vec<u8>,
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
            texts: TextList::default(),
            names: NumberMap::new(NAMES),
            sets_before: 0,
            pending: Vec::new(),
            pending_formals: Vec::new(),
            pieces: Vec::new(),
            bytes: Vec::new(),
        }
    }

    /// Makes it empty, but keeps the memory for the next text.
    fn clear(&mut self) {
        self.sets_before += self.sets.len() as u32;
        self.names.restart_over(NAMES / 2, NAMES);
        self.nodes.clear();
        self.extra.clear();
        self.root = NONE;
        self.bindings.clear();
        self.sets.clear();
        self.sources.clear();
        self.lambdas.clear();
        self.formals.clear();
        self.floats.clear();
        self.texts.spans.clear();
        self.texts.bytes.clear();
        self.pending.clear();
        self.pending_formals.clear();
        self.pieces.clear();
        self.bytes.clear();
    }

    #[inline(always)]
    pub fn node(&self, n: NodeId) -> Node {
        self.nodes[n as usize]
    }

    pub fn text(&self, index: u32) -> &[u8] {
        let (start, end) = self.texts.spans[index as usize];
        &self.texts.bytes[start as usize..end as usize]
    }

    #[inline(always)]
    fn add(&mut self, kind: NodeKind, at: u32, a: u32, b: u32) -> NodeId {
        let number = self.nodes.len() as u32;
        self.nodes.push(Node { kind, at, a, b });
        number
    }

    /// The items of a path: symbols, or `DYNAMIC` and a node.
    pub fn path(&self, at: u32) -> &[u32] {
        let count = self.extra[at as usize] as usize;
        &self.extra[at as usize + 1..][..count]
    }

    pub fn bindings_of(&self, set: u32) -> Bindings<'_> {
        Bindings { tree: self, next: self.sets[set as usize].first }
    }

    #[inline(always)]
    fn find(&self, set: u32, name: Sym) -> Option<u32> {
        if self.sets[set as usize].marks & mark_of(name) == 0 { None } else { self.find_far(set, name) }
    }

    #[inline(never)]
    fn find_far(&self, set: u32, name: Sym) -> Option<u32> {
        let lit = &self.sets[set as usize];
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
    #[inline(always)]
    fn push_binding(&mut self, set: u32, name: u32, value: u32, at: u32, kind: BindingKind) {
        let number = self.bindings.len() as u32;
        let lit = &mut self.sets[set as usize];
        lit.count += 1;
        let count = lit.count;
        if name & DYNAMIC != 0 {
            lit.dynamic += 1;
        } else {
            lit.marks |= mark_of(name);
        }
        let last = std::mem::replace(&mut lit.last, number);
        if last == NONE {
            lit.first = number;
        } else {
            self.bindings[last as usize].next = number;
        }
        self.bindings.push(Binding { name, value, at, next: NONE, kind });
        if count > SMALL_SET {
            self.index_names(set, if count == SMALL_SET + 1 { self.sets[set as usize].first } else { number });
        }
    }

    /// Adds the names from a binding on to the hash table.
    #[inline(never)]
    fn index_names(&mut self, set: u32, mut next: u32) {
        let uid = self.sets_before + set;
        while next != NONE {
            let binding = &self.bindings[next as usize];
            if binding.name & DYNAMIC == 0 {
                self.names.insert(pair(uid, binding.name), next);
            }
            next = binding.next;
        }
    }

    fn add_source(&mut self, set: u32, value: NodeId, at: u32) -> u32 {
        let lit = &mut self.sets[set as usize];
        self.sources.push(Source { value, at, next: lit.sources });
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

#[inline(always)]
fn mark_of(name: Sym) -> u64 {
    1 << (name % 64)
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

/// The text is not in the grammar. `exact.rs` finds the message.
struct Bad;

type Result<T> = std::result::Result<T, Bad>;

struct Parser<'t> {
    lexer: Lexer<Padded<'t>>,
    token: Token,
    syms: &'t mut Syms,
    dir: &'t [u8],
    late: bool,
    /// Keep the parts of a string as Nix has them, for `show`.
    keep_parts: bool,
    tree: &'t mut Tree,
}

/// Reads a whole file. A relative path starts at `dir`. If this is empty, such a path is an error.
///
/// It accepts pipe operators and home paths, also if a setting forbids them: that is for `check.rs`.
pub fn parse(t: Padded, y: &mut Syms, dir: &[u8], late: bool, out: &mut Tree) -> std::result::Result<(), SyntaxError> {
    run(Lexer::new(t, 0), y, dir, late, false, out, |parser| parser.expr_before(|token| token.kind == Tok::Eof))
}

/// Whether the text has the grammar of Nix only if somebody knows the folder for its relative paths.
pub fn has_relative_path(t: &[u8]) -> bool {
    if !t.contains(&b'/') {
        return false;
    }
    let (text, mut syms, mut tree) = (PaddedCopy::new(t), Syms::for_text(t), Tree::new());
    let mut fails = |dir| parse(text.text(), &mut syms, dir, false, &mut tree).is_err();
    fails(b"") && !fails(b"/")
}

/// Reads a whole file for `show`.
pub fn parse_to_show(t: Padded, y: &mut Syms, dir: &[u8], out: &mut Tree) -> std::result::Result<(), SyntaxError> {
    run(Lexer::new(t, 0), y, dir, false, true, out, |parser| parser.expr_before(|token| token.kind == Tok::Eof))
}

/// Reads the value from `start` to `end`, which an earlier parse did not read. Values inside of it can be late again.
pub fn parse_at(
    t: Padded,
    start: u32,
    end: u32,
    y: &mut Syms,
    dir: &[u8],
    out: &mut Tree,
) -> std::result::Result<(), SyntaxError> {
    run(Lexer::new(t, start as usize), y, dir, true, false, out, |parser| parser.expr_before(|token| token.at == end))
}

/// What `parse_part` reads.
#[derive(Clone, Copy)]
pub enum Rule {
    Value,
    /// A side of an `==`
    Side,
    /// Something in parentheses or quotes
    Group,
}

/// Reads a part whose end nobody knows, and gives the place of the token after it. See `parse_at` and `parse_at_to_show`.
pub fn parse_part(
    t: Padded,
    (start, rule): (u32, Rule),
    y: &mut Syms,
    dir: &[u8],
    keep_parts: bool,
    out: &mut Tree,
) -> std::result::Result<u32, SyntaxError> {
    let mut next = 0;
    run(Lexer::new(t, start as usize), y, dir, true, keep_parts, out, |parser| {
        let root = match rule {
            Rule::Value => parser.expr(),
            // An `==` cannot stand beside another one, so both of its sides have the same lowest level.
            Rule::Side => parser.operators(OPERATORS[Tok::Eq as usize].right),
            Rule::Group => parser.simple(),
        };
        next = parser.token.at;
        root
    })
    .map(|()| next)
}

/// As `parse_at`, but the parts of a string stay apart, as in the messages of Nix.
pub fn parse_at_to_show(
    t: Padded,
    (start, end): (u32, u32),
    y: &mut Syms,
    dir: &[u8],
    out: &mut Tree,
) -> std::result::Result<(), SyntaxError> {
    run(Lexer::new(t, start as usize), y, dir, true, true, out, |parser| parser.expr_before(|token| token.at == end))
}

fn run(
    lexer: Lexer<Padded>,
    syms: &mut Syms,
    dir: &[u8],
    late: bool,
    keep_parts: bool,
    tree: &mut Tree,
    read: impl FnOnce(&mut Parser) -> Result<NodeId>,
) -> std::result::Result<(), SyntaxError> {
    tree.clear();
    let mut parser = Parser { lexer: lexer.asks(), token: Token::NONE, syms, dir, late, keep_parts, tree };
    parser.advance();
    let root = read(&mut parser);
    if parser.lexer.is_cut() {
        return Err(SyntaxError::nothing());
    }
    if let Ok(root) = root {
        parser.tree.root = root;
        return Ok(());
    }
    Err(crate::exact::grammar_error(&parser.lexer.text))
}

/// How an operator after a value binds: its level, the lowest level on its right side, and whether it can stand beside itself.
#[derive(Clone, Copy)]
struct Operator {
    /// 0 for a token that is none.
    level: u8,
    right: u8,
    kind: NodeKind,
    chains: bool,
}

/// The lowest level of an operator.
const LOWEST: u8 = 1;
const NOT_LEVEL: u8 = 14;
const NEGATE_LEVEL: u8 = 24;

static OPERATORS: [Operator; Tok::Unknown as usize + 1] = {
    let list = [
        (Tok::Implies, 2, 2, NodeKind::Implies, true),
        (Tok::Or, 4, 5, NodeKind::Or, true),
        (Tok::And, 6, 7, NodeKind::And, true),
        (Tok::Eq, 8, 9, NodeKind::Equal, false),
        (Tok::Ne, 8, 9, NodeKind::NotEqual, false),
        (Tok::Lt, 10, 11, NodeKind::Less, false),
        (Tok::Gt, 10, 11, NodeKind::Greater, false),
        (Tok::Le, 10, 11, NodeKind::LessEqual, false),
        (Tok::Ge, 10, 11, NodeKind::GreaterEqual, false),
        (Tok::Update, 12, 12, NodeKind::Update, true),
        (Tok::Add, 16, 17, NodeKind::Add, true),
        (Tok::Sub, 16, 17, NodeKind::Sub, true),
        (Tok::Mul, 18, 19, NodeKind::Mul, true),
        (Tok::Div, 18, 19, NodeKind::Div, true),
        (Tok::Concat, 20, 20, NodeKind::Concat, true),
        // Its right side is a path.
        (Tok::Question, 22, 0, NodeKind::Has, true),
    ];
    let mut table = [Operator { level: 0, right: 0, kind: NodeKind::Var, chains: true }; Tok::Unknown as usize + 1];
    let mut i = 0;
    while i < list.len() {
        let (token, level, right, kind, chains) = list[i];
        table[token as usize] = Operator { level, right, kind, chains };
        i += 1;
    }
    table
};

impl<'t> Parser<'t> {
    #[inline(never)]
    fn advance(&mut self) {
        self.lexer.token_to(self.syms, &mut self.token);
    }

    #[inline(always)]
    fn want(&mut self, kind: Tok) -> Result<()> {
        if self.token.kind != kind {
            return Err(Bad);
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

    fn expr_before(&mut self, is_end: impl Fn(&Token) -> bool) -> Result<NodeId> {
        let root = self.expr()?;
        if is_end(&self.token) { Ok(root) } else { Err(Bad) }
    }

    fn expr(&mut self) -> Result<NodeId> {
        let (at, kind) = (self.token.at, self.token.kind);
        match kind {
            Tok::Id => self.function_or_operators(at),
            Tok::BraceOpen if self.is_pattern() => self.pattern_function(at, NONE),
            Tok::If => {
                self.advance();
                let condition = self.expr()?;
                self.want(Tok::Then)?;
                let yes = self.expr()?;
                self.want(Tok::Else)?;
                let no = self.expr()?;
                let results = self.push_extra(&[yes, no]);
                Ok(self.node(NodeKind::If, at, condition, results))
            }
            Tok::Assert => self.prefix(NodeKind::Assert),
            Tok::With => self.prefix(NodeKind::With),
            Tok::Let if !self.lexer.opens_old_let() => self.let_in(at),
            _ => self.operation(at),
        }
    }

    /// `assert a; b` or `with a; b`.
    fn prefix(&mut self, kind: NodeKind) -> Result<NodeId> {
        let at = self.token.at;
        self.advance();
        let first = self.expr()?;
        self.want(Tok::Semicolon)?;
        let body = self.expr()?;
        Ok(self.node(kind, at, first, body))
    }

    fn let_in(&mut self, at: u32) -> Result<NodeId> {
        self.advance();
        let set = self.bindings(Tok::In)?;
        let lit = &mut self.tree.sets[set as usize];
        lit.recursive = true;
        if lit.dynamic != 0 {
            return Err(Bad);
        }
        self.advance();
        let body = self.expr()?;
        Ok(self.node(NodeKind::Let, at, set, body))
    }

    #[inline(always)]
    fn function_or_operators(&mut self, at: u32) -> Result<NodeId> {
        // The lexer skips the space after a name.
        let next = self.lexer.byte(self.lexer.next);
        if !matches!(next, b':' | b'@' | b'#' | b'/') || self.is_or() {
            return self.operation(at);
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
                self.operation(at)
            }
        }
    }

    /// Whether the `{` starts a set pattern and not a set.
    fn is_pattern(&self) -> bool {
        let mut lexer = self.lexer;
        match lexer.skip_token() {
            Tok::Ellipsis => true,
            Tok::BraceClose => is_pattern_end(lexer),
            Tok::Id => match lexer.skip_token() {
                Tok::Comma | Tok::Question => true,
                Tok::BraceClose => is_pattern_end(lexer),
                _ => false,
            },
            _ => false,
        }
    }

    /// From the `{` of a set pattern. `arg` is the name before it, or `NONE`.
    fn pattern_function(&mut self, at: u32, mut arg: Sym) -> Result<NodeId> {
        self.want(Tok::BraceOpen)?;
        let mark = self.tree.pending_formals.len();
        let ellipsis = self.formals()?;
        self.want(Tok::BraceClose)?;
        if self.token.kind == Tok::At {
            self.advance();
            if arg != NONE || self.token.kind != Tok::Id || self.is_or() {
                return Err(Bad);
            }
            arg = self.token.sym;
            self.advance();
        }
        self.want(Tok::Colon)?;
        let formals = &mut self.tree.pending_formals[mark..];
        formals.sort_unstable_by_key(|formal| formal.name);
        let is_double = formals.windows(2).any(|two| two[0].name == two[1].name);
        if is_double || formals.iter().any(|formal| formal.name == arg) {
            return Err(Bad);
        }
        let first = self.tree.formals.len() as u32;
        self.tree.formals.extend_from_slice(formals);
        let formals = (first, self.tree.formals.len() as u32);
        self.tree.pending_formals.truncate(mark);
        let body = self.expr()?;
        self.tree.lambdas.push(Lambda { arg, formals, ellipsis, body, at });
        Ok(self.node(NodeKind::Lambda, at, self.tree.lambdas.len() as u32 - 1, 0))
    }

    /// Adds them to `pending_formals`. The result says whether they end with `...`.
    fn formals(&mut self) -> Result<bool> {
        while self.token.kind != Tok::BraceClose {
            self.lexer.go_on();
            if self.token.kind == Tok::Ellipsis {
                self.advance();
                return Ok(true);
            }
            if self.token.kind != Tok::Id || self.is_or() {
                return Err(Bad);
            }
            let Token { sym: name, at, .. } = self.token;
            self.advance();
            let mut default = NONE;
            if self.token.kind == Tok::Question {
                self.advance();
                default = self.expr()?;
            }
            self.tree.pending_formals.push(Formal { name, default, at });
            if self.token.kind != Tok::Comma {
                break;
            }
            self.advance();
        }
        Ok(false)
    }

    /// Operators, and all that binds more. The token is at `at`.
    #[inline(always)]
    fn operation(&mut self, at: u32) -> Result<NodeId> {
        let left = if matches!(self.token.kind, Tok::Not | Tok::Sub) {
            self.operators(LOWEST)?
        } else {
            let value = self.selection()?;
            if self.token.kind == Tok::Semicolon {
                return Ok(value);
            }
            let value = self.arguments(at, value)?;
            self.operators_after(value, LOWEST)?
        };
        if matches!(self.token.kind, Tok::PipeFrom | Tok::PipeInto) { self.pipes(left) } else { Ok(left) }
    }

    /// `a |> f |> g` or `g <| f <| a`, after the first of them. The two kinds do not mix.
    #[inline(never)]
    fn pipes(&mut self, mut left: NodeId) -> Result<NodeId> {
        if self.token.kind == Tok::PipeFrom {
            let at = self.token.at;
            self.advance();
            let argument = self.pipes_from()?;
            return Ok(self.pipe_call(at, left, argument));
        }
        while self.token.kind == Tok::PipeInto {
            let at = self.token.at;
            self.advance();
            let function = self.operators(LOWEST)?;
            left = self.pipe_call(at, function, left);
        }
        Ok(left)
    }

    fn pipes_from(&mut self) -> Result<NodeId> {
        let function = self.operators(LOWEST)?;
        if self.token.kind != Tok::PipeFrom {
            return Ok(function);
        }
        let at = self.token.at;
        self.advance();
        let argument = self.pipes_from()?;
        Ok(self.pipe_call(at, function, argument))
    }

    fn pipe_call(&mut self, at: u32, function: NodeId, argument: NodeId) -> NodeId {
        let arguments = self.push_extra(&[1, argument]);
        self.node(NodeKind::Call, self.place_of_call(function, at), function, arguments)
    }

    /// The place of the first call is the place of both, because they are one call in Nix.
    fn place_of_call(&self, function: NodeId, at: u32) -> u32 {
        let function = self.tree.node(function);
        if function.kind.is_call_in_nix() { function.at } else { at }
    }

    /// An expression of operators with at least this level.
    fn operators(&mut self, lowest: u8) -> Result<NodeId> {
        let at = self.token.at;
        let left = match self.token.kind {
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
            _ => {
                let value = self.selection()?;
                self.arguments(at, value)?
            }
        };
        self.operators_after(left, lowest)
    }

    #[inline(always)]
    fn operators_after(&mut self, left: NodeId, lowest: u8) -> Result<NodeId> {
        let is_end = OPERATORS[self.token.kind as usize].level < lowest;
        if is_end { Ok(left) } else { self.some_operators(left, lowest) }
    }

    #[inline(never)]
    fn some_operators(&mut self, mut left: NodeId, lowest: u8) -> Result<NodeId> {
        // The level of the last operator, if it cannot stand beside another one of its level.
        let mut single = 0;
        loop {
            let (at, operator) = (self.token.at, OPERATORS[self.token.kind as usize]);
            if operator.level < lowest {
                return Ok(left);
            }
            if single == operator.level {
                return Err(Bad);
            }
            single = if operator.chains { 0 } else { operator.level };
            self.advance();
            let right = if operator.kind == NodeKind::Has { self.path()? } else { self.operators(operator.right)? };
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

    /// The call of a function that starts at `at`, or only the function if no argument follows.
    #[inline(always)]
    fn arguments(&mut self, at: u32, function: NodeId) -> Result<NodeId> {
        if self.starts_argument() { self.some_arguments(at, function) } else { Ok(function) }
    }

    #[inline(never)]
    fn some_arguments(&mut self, at: u32, function: NodeId) -> Result<NodeId> {
        let mark = self.tree.pending.len();
        while self.starts_argument() {
            let argument = self.argument()?;
            self.tree.pending.push(argument);
        }
        let arguments = self.take_pending(mark, true);
        Ok(self.node(NodeKind::Call, self.place_of_call(function, at), function, arguments))
    }

    fn selection(&mut self) -> Result<NodeId> {
        self.lexer.go_on();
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
            let or = self.node(NodeKind::Var, at, sym::OR, 0);
            self.advance();
            let arguments = self.push_extra(&[1, or]);
            return Ok(self.node(NodeKind::Call, at, value, arguments));
        }
        Ok(value)
    }

    /// The index in `extra` of the number of names and the names.
    fn path(&mut self) -> Result<u32> {
        let at = self.push_extra(&[0]);
        while self.token.kind == Tok::Id {
            self.lexer.go_on();
            self.tree.extra.push(self.token.sym);
            self.advance();
            if self.token.kind != Tok::Dot {
                self.tree.extra[at as usize] = self.tree.extra.len() as u32 - at - 1;
                return Ok(at);
            }
            self.advance();
        }
        self.path_with_expressions(at)
    }

    /// The rest of a path. The first names are already in `extra`, but an expression in the path needs `extra`, too.
    #[inline(never)]
    fn path_with_expressions(&mut self, at: u32) -> Result<u32> {
        let mark = self.tree.pending.len();
        self.tree.pending.extend_from_slice(&self.tree.extra[at as usize + 1..]);
        self.tree.extra.truncate(at as usize);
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
                self.want(Tok::BraceClose)?;
                name
            }
            _ => return Err(Bad),
        };
        let node = self.tree.node(name);
        Ok(match node.kind {
            NodeKind::Text if node.b != JOINED => node.a,
            NodeKind::LongText if node.b != JOINED => self.syms.intern(self.tree.text(node.a)),
            _ => DYNAMIC | name,
        })
    }

    #[inline(always)]
    fn simple(&mut self) -> Result<NodeId> {
        let Token { kind, at, end, sym } = self.token;
        match kind {
            Tok::Id if sym == sym::OR => Err(Bad),
            Tok::Id => {
                self.advance();
                let kind = if sym == sym::CUR_POS { NodeKind::CurPos } else { NodeKind::Var };
                Ok(self.node(kind, at, sym, 0))
            }
            Tok::Int => {
                let value = parse_integer(self.source(at, end)).ok_or(Bad)?;
                self.advance();
                Ok(self.node(NodeKind::Int, at, value as u32, (value >> 32) as u32))
            }
            Tok::Float => {
                let value = parse_float(self.source(at, end)).ok_or(Bad)?;
                self.advance();
                self.tree.floats.push(value);
                Ok(self.node(NodeKind::Float, at, self.tree.floats.len() as u32 - 1, 0))
            }
            Tok::Str => self.string(),
            Tok::IndStr => self.indented_string(),
            Tok::Path => self.path_literal(),
            Tok::SearchPath => {
                let name = self.syms.intern(self.source(at + 1, end - 1));
                self.advance();
                Ok(self.node(NodeKind::SearchPath, at, name, 0))
            }
            Tok::Uri => {
                let uri = self.text_node(at, self.source(at, end));
                self.advance();
                Ok(uri)
            }
            Tok::ParenOpen => {
                self.advance();
                let value = self.expr()?;
                self.want(Tok::ParenClose)?;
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
            _ => Err(Bad),
        }
    }

    #[inline(always)]
    fn source(&self, start: u32, end: u32) -> &'t [u8] {
        &self.lexer.text.bytes()[start as usize..end as usize]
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
            && is_late_argument(self.token.at, end)
            && !self.continues_selection(end as usize)
        {
            let start = self.token.at + 1;
            self.lexer.go_on();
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
    #[inline(always)]
    fn binding_value(&mut self) -> Result<NodeId> {
        let start = self.token.at;
        if self.late
            && !self.ends_soon(start)
            && let Some(end) = skip_value(self.lexer.text, start)
            && is_late_value(start, end)
        {
            self.lexer.next = end as usize;
            self.advance();
            return Ok(self.node(NodeKind::Late, start, start, end));
        }
        self.expr()
    }

    /// Whether the value from here on is too short to be late. `let`, `with` and `assert` have a `;` of their own.
    #[inline(always)]
    fn ends_soon(&self, start: u32) -> bool {
        !matches!(self.token.kind, Tok::Let | Tok::With | Tok::Assert)
            && is_short_value(self.lexer.text, start, LATE_VALUE)
    }

    /// Reads a value that `binding_value` left out.
    fn read_now(&mut self, n: NodeId) -> Result<()> {
        let node = self.tree.node(n);
        if node.kind != NodeKind::Late {
            return Ok(());
        }
        let saved = (self.lexer, self.token);
        self.lexer = Lexer::new(self.lexer.text, node.a as usize).asks();
        self.advance();
        let value = self.expr()?;
        if self.token.at != node.b {
            return Err(Bad);
        }
        self.tree.nodes[n as usize] = self.tree.node(value);
        (self.lexer, self.token) = saved;
        Ok(())
    }

    fn new_set(&mut self) -> u32 {
        let number = self.tree.sets.len() as u32;
        self.tree.sets.push(SetLit {
            first: NONE,
            last: NONE,
            count: 0,
            dynamic: 0,
            recursive: false,
            has_braces: false,
            sources: NONE,
            marks: 0,
        });
        number
    }

    fn braces(&mut self) -> Result<u32> {
        self.want(Tok::BraceOpen)?;
        let set = self.bindings(Tok::BraceClose)?;
        self.tree.sets[set as usize].has_braces = true;
        self.advance();
        Ok(set)
    }

    /// Reads `name =`, which is how most bindings start. Otherwise it reads nothing.
    #[inline(always)]
    fn only_name(&mut self) -> Option<Sym> {
        let next = self.lexer.next;
        if self.token.kind != Tok::Id || self.lexer.byte(next) != b'=' || self.lexer.byte(next + 1) == b'=' {
            return None;
        }
        let name = self.token.sym;
        self.lexer.next = next + 1;
        self.advance();
        Some(name)
    }

    /// Bindings up to `end`. The caller reads the end itself.
    fn bindings(&mut self, end: Tok) -> Result<u32> {
        let set = self.new_set();
        while self.token.kind != end {
            self.lexer.go_on();
            if self.token.kind == Tok::Inherit {
                self.inherit(set)?;
                continue;
            }
            let at = self.token.at;
            if let Some(name) = self.only_name() {
                let value = self.binding_value()?;
                self.want(Tok::Semicolon)?;
                self.add_attribute(set, name, value, at, BindingKind::Plain)?;
                continue;
            }
            let path = self.path()?;
            self.want(Tok::Assign)?;
            let value = self.binding_value()?;
            self.want(Tok::Semicolon)?;
            self.bind_path(set, path, value, at)?;
        }
        Ok(set)
    }

    fn inherit(&mut self, set: u32) -> Result<()> {
        self.advance();
        let mut source = NONE;
        if self.token.kind == Tok::ParenOpen {
            self.advance();
            let at = self.token.at;
            let value = self.expr()?;
            self.want(Tok::ParenClose)?;
            source = self.tree.add_source(set, value, at);
        }
        while self.token.kind != Tok::Semicolon {
            self.lexer.go_on();
            let at = self.token.at;
            let name = self.attribute_name()?;
            if name & DYNAMIC != 0 || self.tree.find(set, name).is_some() {
                return Err(Bad);
            }
            let (kind, value) = if source == NONE {
                (BindingKind::Inherited, self.node(NodeKind::Var, at, name, 0))
            } else {
                (BindingKind::InheritedFrom, source)
            };
            self.tree.push_binding(set, name, value, at, kind);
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
            set = self.inner_set(set, name, at)?;
        }
        let name = self.tree.extra[path as usize + count];
        self.add_attribute(set, name, value, at, BindingKind::Plain)
    }

    /// The set that `name` has in `set`, or a new one.
    fn inner_set(&mut self, set: u32, name: u32, at: u32) -> Result<u32> {
        if name & DYNAMIC == 0
            && let Some(old) = self.tree.find(set, name)
        {
            return self.set_of(old)?.ok_or(Bad);
        }
        let inner = self.new_set();
        let value = self.node(NodeKind::Set, at, inner, 0);
        self.tree.push_binding(set, name, value, at, BindingKind::Plain);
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

    /// `ParserState::addAttr`
    #[inline(always)]
    fn add_attribute(&mut self, set: u32, name: u32, value: NodeId, at: u32, kind: BindingKind) -> Result<()> {
        if name & DYNAMIC == 0
            && let Some(old) = self.tree.find(set, name)
        {
            return if kind == BindingKind::Plain { self.merge(old, value) } else { Err(Bad) };
        }
        self.tree.push_binding(set, name, value, at, kind);
        Ok(())
    }

    /// Two set literals for one name become one set, also if one of them is `rec`.
    #[inline(never)]
    fn merge(&mut self, old: u32, value: NodeId) -> Result<()> {
        let inner = self.set_of(old)?.ok_or(Bad)?;
        self.read_now(value)?;
        let added = self.tree.node(value);
        if added.kind != NodeKind::Set {
            return Err(Bad);
        }
        self.tree.move_sources(added.a, inner);
        let mut next = self.tree.sets[added.a as usize].first;
        while next != NONE {
            let Binding { name, value, at, next: after, kind } = self.tree.bindings[next as usize];
            next = after;
            self.add_attribute(inner, name, value, at, kind)?;
        }
        Ok(())
    }

    fn text_node(&mut self, at: u32, text: &[u8]) -> NodeId {
        if text.len() <= SHORT_TEXT {
            let symbol = self.syms.intern(text);
            self.node(NodeKind::Text, at, symbol, 0)
        } else {
            let index = self.tree.texts.add(|to| to.extend_from_slice(text));
            self.node(NodeKind::LongText, at, index, 0)
        }
    }

    /// A node for the text from `mark` on in `Tree::bytes`, which goes away there.
    fn take_text(&mut self, at: u32, mark: usize) -> NodeId {
        let tree = &mut *self.tree;
        let text = &tree.bytes[mark..];
        let (kind, a) = if text.len() <= SHORT_TEXT {
            (NodeKind::Text, self.syms.intern(text))
        } else {
            (NodeKind::LongText, tree.texts.add(|to| to.extend_from_slice(text)))
        };
        tree.bytes.truncate(mark);
        tree.add(kind, at, a, 0)
    }

    /// The same as a part of a string, if there is a text.
    fn push_text(&mut self, at: u32, mark: usize) {
        if self.tree.bytes.len() > mark {
            let part = self.take_text(at, mark);
            self.tree.pending.push(part);
        }
    }

    /// The value in a `${…}`. `at` is the byte after the `{`. The lexer is after the `}` then.
    fn interpolated(&mut self, at: usize) -> Result<NodeId> {
        self.lexer.next = at;
        self.advance();
        let value = self.expr()?;
        if self.token.kind != Tok::BraceClose {
            return Err(Bad);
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
        let (mark, first) = (self.tree.bytes.len(), self.tree.pending.len());
        self.tree.bytes.extend_from_slice(&text[start..next]);
        loop {
            match self.lexer.byte(next) {
                b'"' => break,
                b'\\' if next + 1 < text.len() => {
                    self.tree.bytes.push(unescape(text[next + 1]));
                    next += 2;
                }
                b'$' if self.lexer.byte(next + 1) == b'{' => {
                    self.push_text(at, mark);
                    let value = self.interpolated(next + 2)?;
                    self.tree.pending.push(value);
                    next = self.lexer.next;
                }
                b'$' => {
                    let length = if self.lexer.byte(next + 1) == b'$' { 2 } else { 1 };
                    self.tree.bytes.extend_from_slice(&text[next..next + length]);
                    next += length;
                }
                b'\r' => {
                    self.tree.bytes.push(b'\n');
                    next += if self.lexer.byte(next + 1) == b'\n' { 2 } else { 1 };
                }
                _ => return Err(Bad),
            }
            let end = plain_end(text, next);
            self.tree.bytes.extend_from_slice(&text[next..end]);
            next = end;
        }
        self.lexer.next = next + 1;
        let node = if self.tree.pending.len() == first {
            self.take_text(at, mark)
        } else {
            self.push_text(at, mark);
            self.parts(NodeKind::Interpolation, at, first)
        };
        self.advance();
        Ok(node)
    }

    /// A node with the parts that are pending since `first`.
    fn parts(&mut self, kind: NodeKind, at: u32, first: usize) -> NodeId {
        let count = (self.tree.pending.len() - first) as u32;
        let first = self.take_pending(first, false);
        self.node(kind, at, first, count)
    }

    fn indented_string(&mut self) -> Result<NodeId> {
        let at = self.token.at;
        self.lexer.next = indented_start(&self.lexer, self.lexer.next);
        let (first_piece, first, mark) = (self.tree.pieces.len(), self.tree.pending.len(), self.tree.bytes.len());
        self.indented_pieces()?;
        let mut count = 0;
        // Both go back to the tree, because the next string needs their memory.
        let (pieces, mut bytes) = (take(&mut self.tree.pieces), take(&mut self.tree.bytes));
        strip_indentation(self.lexer.text, &pieces[first_piece..], &mut bytes, |part, bytes| {
            count += 1;
            if matches!(part, Part::Text(_)) && !self.keep_parts {
                return;
            }
            std::mem::swap(bytes, &mut self.tree.bytes);
            self.push_text(at, mark);
            std::mem::swap(bytes, &mut self.tree.bytes);
            if let Part::Value(node) = part {
                self.tree.pending.push(node);
            }
        });
        (self.tree.pieces, self.tree.bytes) = (pieces, bytes);
        self.tree.pieces.truncate(first_piece);
        let node = if self.tree.pending.len() == first {
            let node = self.take_text(at, mark);
            if count > 1 {
                self.tree.nodes[node as usize].b = JOINED;
            }
            node
        } else if count == 1 && self.is_plain_text(self.tree.pending[first]) {
            self.tree.pending.pop().expect("one part")
        } else {
            self.push_text(at, mark);
            self.parts(NodeKind::Interpolation, at, first)
        };
        self.advance();
        Ok(node)
    }

    /// An `ExprString` of Nix.
    fn is_plain_text(&self, node: NodeId) -> bool {
        let node = self.tree.node(node);
        matches!(node.kind, NodeKind::Text | NodeKind::LongText) && node.b != JOINED
    }

    fn indented_pieces(&mut self) -> Result<()> {
        loop {
            let start = self.lexer.next;
            let (token, end) = indented_token(&self.lexer, start);
            self.lexer.next = end;
            let piece = match token {
                Indented::Plain => Piece::Plain(start as u32, end as u32),
                Indented::Escaped(text) => Piece::Escaped(text),
                Indented::Byte(c) => Piece::Byte(c),
                Indented::Open => Piece::Value(self.interpolated(end)?),
                Indented::Close => return Ok(()),
                Indented::End => return Err(Bad),
            };
            self.tree.pieces.push(piece);
        }
    }

    fn path_literal(&mut self) -> Result<NodeId> {
        let Token { at, end, .. } = self.token;
        let text = self.source(at, end);
        let has_values = text.ends_with(b"/") || self.lexer.starts_interpolation(end as usize);
        let dir = match text[0] {
            b'/' | b'~' => &b"/"[..],
            _ if self.dir.is_empty() => return Err(Bad),
            _ => self.dir,
        };
        let index = self.tree.texts.add(|to| {
            if text[0] == b'~' {
                add_path(to, dir, &[&crate::sys::home(), &text[1..]].concat());
            } else {
                add_path(to, dir, text);
            }
            // Before the first value, the slash at the end stays.
            if has_values && text.len() > 1 && text.ends_with(b"/") {
                to.push(b'/');
            }
        });
        if has_values {
            return self.path_with_values(index);
        }
        self.advance();
        Ok(self.node(NodeKind::Path, at, index, 0))
    }

    /// A path with a value in it. `index` is the text of its first token as a full path.
    fn path_with_values(&mut self, index: u32) -> Result<NodeId> {
        let at = self.token.at;
        let first = self.tree.pending.len();
        let part = self.node(NodeKind::RawPath, at, index, 0);
        self.tree.pending.push(part);
        let mut has_value = false;
        loop {
            let start = self.lexer.next;
            if self.lexer.starts_interpolation(start) {
                let value = self.interpolated(start + 2)?;
                self.tree.pending.push(value);
                has_value = true;
                continue;
            }
            let end = self.lexer.path_part_end(start);
            if end == start {
                break;
            }
            // The grammar of Nix has one text at most before the first value, so `./a//b` is an error.
            if !has_value && self.tree.pending.len() > first + 1 {
                return Err(Bad);
            }
            let part = self.text_node(start as u32, self.source(start as u32, end as u32));
            self.tree.pending.push(part);
            self.lexer.next = end;
        }
        if !has_value || self.lexer.text[self.lexer.next - 1] == b'/' {
            return Err(Bad);
        }
        self.advance();
        Ok(self.parts(NodeKind::InterpolatedPath, at, first))
    }
}

fn is_pattern_end(mut lexer: Lexer<Padded>) -> bool {
    matches!(lexer.skip_token(), Tok::Colon | Tok::At)
}

/// `CanonPath`: absolute, without empty parts, `.` and `..`.
pub fn canonical_path(path: &[u8]) -> Vec<u8> {
    if is_canonical(path) { path.to_vec() } else { path_from(b"/", path) }
}

/// Whether a path is canonical. For a name that starts with a dot, it says no.
fn is_canonical(path: &[u8]) -> bool {
    static MARKS: Tables = tables([(b"/", 1), (b"/.", 2)]);
    let (lanes, rest) = path.as_chunks::<32>();
    let mut last = [0; 32];
    last[..rest.len()].copy_from_slice(rest);
    let mut after_slash = 0;
    for lane in lanes.iter().chain([&last]) {
        let (slashes, marks) = two_classes(lane, &MARKS, 1, 2);
        if marks & (slashes << 1 | after_slash) != 0 {
            return false;
        }
        after_slash = slashes >> 31;
    }
    path.starts_with(b"/") && !path.ends_with(b"/")
}

/// `path` as a path that starts at the folder `dir`, which is canonical.
fn path_from(dir: &[u8], path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dir.len() + path.len() + 1);
    add_path(&mut out, dir, path);
    out
}

/// Adds the text of `path_from` to `out`.
fn add_path(out: &mut Vec<u8>, dir: &[u8], path: &[u8]) {
    let start = out.len();
    out.extend_from_slice(if dir == b"/" { b"" } else { dir });
    for part in path.split(|&c| c == b'/') {
        match part {
            b"" | b"." => {}
            b".." => out.truncate(start + out[start..].iter().rposition(|&c| c == b'/').unwrap_or(0)),
            part => {
                out.push(b'/');
                out.extend_from_slice(part);
            }
        }
    }
    if out.len() == start {
        out.push(b'/');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

    #[test]
    fn canonical_paths() {
        let mut random = Random::new(5);
        let mut count = 0;
        for i in 0..20_000 {
            let path: Vec<u8> = (0..i % 70).map(|_| b"/.aaaaaaaaaaaaaaa"[random.below(17) as usize]).collect();
            if is_canonical(&path) {
                assert_eq!(path, path_from(b"/", &path));
                count += 1;
            }
        }
        assert!(count > 100, "{count}");
        for path in ["", "/", "a", "/a/", "//a", "/a/.", "/a/../b", "/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa//b"] {
            assert!(!is_canonical(path.as_bytes()), "{path}");
        }
        assert!(is_canonical(b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a/b.c"));
    }
}
