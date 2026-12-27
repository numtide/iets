//! The parser of Nix 2.36.0, step by step: the tables of its grammar, and what each rule does to names.
//!
//! It gives the errors, their order and the order of the symbols exactly as Nix does. It is slow, so it runs only on a text
//! that a faster parser refuses, and for `--check all`. It has no native recursion, so a deep text cannot fill the stack.

use std::collections::{BTreeMap, HashMap};

use crate::ahead::Pace;
use crate::error::Msg;
use crate::grammar::*;
use crate::json::nul_message;
use crate::lex::{Dialect, Lexer, Tok, comment_end, line_end, parse_float, parse_integer};
use crate::parse::{MAX_FORMALS, SyntaxError};
use crate::print::write_name;
use crate::rank::first_names;
use crate::scan::space_end;
use crate::settings::disabled_feature;
use crate::skip::find_marks;
use crate::strings::{Indented, Part, Piece, indented_start, indented_token, strip_indentation, text_end, unescaped};
use crate::sym::Syms;
use crate::table::Table;
use crate::vm::Lint;
use crate::word::{NONE, Sym};

/// What a token or a node costs, at most.
const NS: usize = 200;

/// The actions of ../grammar/nix.y.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rule {
    Never,
    /// The result is the first or the second symbol.
    First,
    Second,
    Lambda,
    PatternLambda,
    PatternThenName,
    NameThenPattern,
    Assert,
    With,
    LetIn,
    If,
    PipeInto,
    Prefix,
    Operator,
    /// An operator that Nix makes from `__lessThan` with the operands in the other order.
    Swapped,
    Has,
    Apply,
    Head,
    Select,
    SelectOr,
    OldOr,
    Var,
    Leaf,
    Path,
    Uri,
    Text,
    NoText,
    Indented,
    PathParts,
    OldLet,
    RecSet,
    Set,
    EmptySet,
    MorePart,
    Part,
    TextPart,
    HomePath,
    IndentedText,
    IndentedPart,
    NoPieces,
    NoBindings,
    Binding,
    FirstBinding,
    Inherit,
    InheritFrom,
    MoreNames,
    MoreStringNames,
    NoNames,
    MorePath,
    FirstPath,
    MoreItems,
    NoItems,
    NoFormals,
    MoreFormals,
    Formal,
    FormalDefault,
}

/// The tokens, in the order of ../grammar/nix.y.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum Symbol {
    End,
    #[allow(dead_code, reason = "bison needs it")]
    Error,
    Invalid,
    Id,
    Str,
    IndStr,
    Int,
    Float,
    Path,
    HomePath,
    SearchPath,
    PathEnd,
    Uri,
    If,
    Then,
    Else,
    Assert,
    With,
    Let,
    In,
    Rec,
    Inherit,
    Eq,
    Ne,
    Le,
    Ge,
    Update,
    Concat,
    And,
    Or,
    Implies,
    OrWord,
    PipeFrom,
    PipeInto,
    DollarCurly,
    IndOpen,
    IndClose,
    Ellipsis,
    #[allow(dead_code, reason = "only the REPL has it")]
    ReplBindings,
    Lt,
    Gt,
    #[allow(dead_code, reason = "a level, not a token")]
    NotLevel,
    Add,
    Sub,
    Mul,
    Div,
    Question,
    #[allow(dead_code, reason = "a level, not a token")]
    NegateLevel,
    Colon,
    At,
    Semicolon,
    Not,
    Dot,
    Quote,
    ParenOpen,
    ParenClose,
    BraceOpen,
    BraceClose,
    BracketOpen,
    BracketClose,
    Assign,
    Comma,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Warning {
    /// `a or`, which Nix reads as a call.
    OldOr {
        start: u32,
        end: u32,
    },
    Lint {
        at: u32,
        msg: Msg,
    },
}

#[derive(Debug)]
pub struct Reading {
    pub warnings: Vec<Warning>,
    pub result: Result<(), SyntaxError>,
    /// Whether `skip.rs` finds the brackets and quotes of this text. It has a meaning only if there is no error.
    pub skips_are_right: bool,
    /// Each symbol that Nix makes, in this order. A symbol can be here more than once.
    pub made: Vec<Sym>,
}

impl Reading {
    pub fn is_clean(&self) -> bool {
        self.result.is_ok() && self.warnings.is_empty() && self.skips_are_right
    }
}

type NodeId = u32;

/// What the check of names needs to know about an expression.
enum Node {
    /// Its parts, in the order in which Nix looks for free names.
    Parts(Vec<NodeId>),
    /// `a or`: the parts, and its end in the source.
    OldOr {
        start: u32,
        parts: [NodeId; 2],
        end: u32,
    },
    Var {
        name: Sym,
        at: u32,
    },
    /// A string without a value inside: as the name of an attribute, it is not dynamic.
    Text(Vec<u8>),
    Set(Box<Set>),
    /// The set has the names.
    Let {
        set: NodeId,
        body: NodeId,
    },
    With {
        subject: NodeId,
        body: NodeId,
    },
    Lambda {
        formals: Vec<Formal>,
        arg: Option<Sym>,
        body: NodeId,
    },
}

#[derive(Clone, Copy)]
struct Formal {
    name: Sym,
    at: u32,
    default: Option<NodeId>,
}

#[derive(Default)]
struct Set {
    recursive: bool,
    /// In the order of the symbols, as in Nix.
    attributes: BTreeMap<Sym, Attribute>,
    dynamic: Vec<(NodeId, NodeId)>,
    /// The `e` of each `inherit (e)`.
    sources: Vec<NodeId>,
}

#[derive(Clone, Copy)]
struct Attribute {
    value: NodeId,
    at: u32,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Inherited,
    InheritedFrom,
}

#[derive(Clone, Copy)]
enum Name {
    Static(Sym),
    Dynamic(NodeId),
}

/// The value of a symbol on the stack.
#[derive(Default)]
enum Value {
    /// The span of the token says all.
    #[default]
    Token,
    Text(Vec<u8>),
    Node(NodeId),
    /// With their positions.
    Names(Vec<(Name, u32)>),
    Pieces(Vec<Piece>),
    Formals(Vec<Formal>),
}

struct Entry {
    state: u8,
    start: u32,
    end: u32,
    value: Value,
}

struct Token {
    symbol: Symbol,
    start: u32,
    end: u32,
    value: Value,
}

/// What the lexer of Nix is inside of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Code,
    String,
    Indented,
    Path,
}

struct Tokens<'t> {
    lexer: Lexer<'t>,
    modes: Vec<Mode>,
    dialect: Dialect,
    /// The start and the end of the last token, and of the token or the space before it.
    last: (u32, u32),
    before: (u32, u32),
    /// Where Nix sees the end of the text, if a path is before it. Its lexer goes back by one token too many there.
    end_after_path: Option<u32>,
    /// The brackets and quotes that `skip.rs` finds, and the number of those that this lexer found too.
    marks: Table<u32>,
    seen_marks: usize,
    skips_are_right: bool,
    pace: Pace,
}

impl Tokens<'_> {
    fn next(&mut self) -> Result<Token, SyntaxError> {
        self.pace.goes_on(NS).then_some(()).ok_or_else(SyntaxError::nothing)?;
        let token = match self.modes.last().copied().unwrap_or(Mode::Code) {
            Mode::Code => self.code()?,
            Mode::String => self.string()?,
            Mode::Indented => self.indented()?,
            Mode::Path => self.path()?,
        };
        self.before = (self.last.0, token.start);
        self.last = (token.start, token.end);
        self.lexer.next = token.end as usize;
        self.compare_mark(&token);
        Ok(token)
    }

    fn compare_mark(&mut self, token: &Token) {
        let place = match token.symbol {
            Symbol::DollarCurly => token.start + 1,
            Symbol::BraceOpen | Symbol::ParenOpen | Symbol::BracketOpen | Symbol::Quote | Symbol::IndOpen => {
                token.start
            }
            Symbol::BraceClose | Symbol::ParenClose | Symbol::BracketClose | Symbol::IndClose => token.start,
            _ => return,
        };
        self.skips_are_right &= self.marks.all().get(self.seen_marks) == Some(&place);
        self.seen_marks += 1;
    }

    fn raw(&self, start: usize, end: usize) -> &[u8] {
        &self.lexer.text[start..end]
    }

    fn code(&mut self) -> Result<Token, SyntaxError> {
        self.lexer.skip_space();
        let start = self.lexer.next;
        let (kind, end) = self.lexer.scan(start);
        let token = |symbol| Token { symbol, start: start as u32, end: end as u32, value: Value::Token };
        let symbol = match kind {
            Tok::Id => word(self.raw(start, end)),
            Tok::Eof if let Some(at) = self.end_after_path => {
                return Ok(Token { start: at, end: at, symbol: Symbol::End, value: Value::Token });
            }
            Tok::Uri => return Ok(Token { value: Value::Text(self.raw(start, end).to_vec()), ..token(Symbol::Uri) }),
            Tok::Int if parse_integer(self.raw(start, end)).is_none() => {
                return Err(self.bad_number("integer", start, end));
            }
            Tok::Float if parse_float(self.raw(start, end)).is_none() => {
                return Err(self.bad_number("float", start, end));
            }
            Tok::PipeFrom | Tok::PipeInto if !self.dialect.pipes => {
                return Err(error_at(start as u32, disabled_feature("pipe-operators", "")));
            }
            _ => symbol_of(kind),
        };
        match symbol {
            Symbol::BraceOpen | Symbol::DollarCurly => self.modes.push(Mode::Code),
            Symbol::BraceClose => drop(self.modes.pop()),
            Symbol::Quote => self.modes.push(Mode::String),
            Symbol::IndOpen => {
                self.modes.push(Mode::Indented);
                let end = indented_start(&self.lexer, end) as u32;
                return Ok(Token { end, ..token(symbol) });
            }
            Symbol::Path => {
                self.modes.push(Mode::Path);
                let is_home = self.lexer.text[start] == b'~';
                return Ok(token(if is_home { Symbol::HomePath } else { Symbol::Path }));
            }
            _ => {}
        }
        Ok(token(symbol))
    }

    fn bad_number(&self, kind: &str, start: usize, end: usize) -> SyntaxError {
        error_at(start as u32, Msg::new("invalid ").text(kind).text(" '").bytes(self.raw(start, end)).text("'"))
    }

    fn string(&mut self) -> Result<Token, SyntaxError> {
        let start = self.lexer.next;
        let end = text_end(&self.lexer, start);
        if end > start {
            let (text, has_zero) = unescaped(self.raw(start, end));
            if has_zero {
                return Err(zero_error(start, &text));
            }
            return Ok(Token { symbol: Symbol::Str, start: start as u32, end: end as u32, value: Value::Text(text) });
        }
        let (symbol, end) = match self.lexer.byte(start) {
            b'"' => (Symbol::Quote, start + 1),
            b'$' if self.lexer.byte(start + 1) == b'{' => (Symbol::DollarCurly, start + 2),
            // Only `$`, `\` or `$\` can be left.
            _ => (Symbol::End, self.lexer.text.len()),
        };
        Ok(self.string_mark(symbol, start, end))
    }

    /// A token that opens or closes something in a string or a path.
    fn string_mark(&mut self, symbol: Symbol, start: usize, end: usize) -> Token {
        match symbol {
            Symbol::DollarCurly => self.modes.push(Mode::Code),
            Symbol::Quote | Symbol::IndClose => drop(self.modes.pop()),
            _ => {}
        }
        Token { symbol, start: start as u32, end: end as u32, value: Value::Token }
    }

    fn indented(&mut self) -> Result<Token, SyntaxError> {
        let start = self.lexer.next;
        let (kind, mut end) = indented_token(&self.lexer, start);
        let piece = match kind {
            Indented::Open => return Ok(self.string_mark(Symbol::DollarCurly, start, end)),
            Indented::Close => return Ok(self.string_mark(Symbol::IndClose, start, end)),
            Indented::End if start == self.lexer.text.len() => {
                return Ok(self.string_mark(Symbol::End, start, end));
            }
            Indented::Plain | Indented::End => {
                let first_end = end;
                while end < self.lexer.text.len() && self.lexer.text[end] == 0 {
                    end += 1;
                    if let (Indented::Plain, next) = indented_token(&self.lexer, end) {
                        end = next;
                    }
                }
                if end > first_end {
                    return Err(zero_error(start, self.raw(start, end)));
                }
                Piece::Plain(start as u32, end as u32)
            }
            Indented::Escaped(text) => Piece::Escaped(text),
            Indented::Byte(c) => Piece::Byte(c),
        };
        let value = Value::Pieces(vec![piece]);
        Ok(Token { symbol: Symbol::IndStr, start: start as u32, end: end as u32, value })
    }

    /// After the first token of a path, or after a value in it.
    fn path(&mut self) -> Result<Token, SyntaxError> {
        let start = self.lexer.next;
        if self.lexer.starts_interpolation(start) {
            return Ok(self.string_mark(Symbol::DollarCurly, start, start + 2));
        }
        let end = self.lexer.path_part_end(start);
        if end > start {
            let value = Value::Text(self.raw(start, end).to_vec());
            return Ok(Token { symbol: Symbol::Str, start: start as u32, end: end as u32, value });
        }
        if start > 0 && self.lexer.text[start - 1] == b'/' {
            let at = if start == self.lexer.text.len() { self.last.0 } else { start as u32 };
            return Err(error_at(at, "path has a trailing slash"));
        }
        self.modes.pop();
        let is_at_end = start == self.lexer.text.len();
        self.end_after_path = is_at_end.then_some(self.before.1);
        let begin = if is_at_end { self.before.0 } else { self.last.0 };
        Ok(Token { symbol: Symbol::PathEnd, start: begin, end: start as u32, value: Value::Token })
    }
}

fn word(text: &[u8]) -> Symbol {
    match text {
        b"if" => Symbol::If,
        b"then" => Symbol::Then,
        b"else" => Symbol::Else,
        b"assert" => Symbol::Assert,
        b"with" => Symbol::With,
        b"let" => Symbol::Let,
        b"in" => Symbol::In,
        b"rec" => Symbol::Rec,
        b"inherit" => Symbol::Inherit,
        b"or" => Symbol::OrWord,
        _ => Symbol::Id,
    }
}

fn symbol_of(kind: Tok) -> Symbol {
    match kind {
        Tok::If => Symbol::If,
        Tok::Then => Symbol::Then,
        Tok::Else => Symbol::Else,
        Tok::Assert => Symbol::Assert,
        Tok::With => Symbol::With,
        Tok::Let => Symbol::Let,
        Tok::In => Symbol::In,
        Tok::Rec => Symbol::Rec,
        Tok::Inherit => Symbol::Inherit,
        Tok::Id => Symbol::Id,
        Tok::Int => Symbol::Int,
        Tok::Float => Symbol::Float,
        Tok::Str => Symbol::Quote,
        Tok::IndStr => Symbol::IndOpen,
        Tok::Path => Symbol::Path,
        Tok::SearchPath => Symbol::SearchPath,
        Tok::Uri => Symbol::Uri,
        Tok::DollarCurly => Symbol::DollarCurly,
        Tok::Eof => Symbol::End,
        Tok::Eq => Symbol::Eq,
        Tok::Ne => Symbol::Ne,
        Tok::Le => Symbol::Le,
        Tok::Ge => Symbol::Ge,
        Tok::Lt => Symbol::Lt,
        Tok::Gt => Symbol::Gt,
        Tok::And => Symbol::And,
        Tok::Or => Symbol::Or,
        Tok::Implies => Symbol::Implies,
        Tok::Update => Symbol::Update,
        Tok::Concat => Symbol::Concat,
        Tok::PipeFrom => Symbol::PipeFrom,
        Tok::PipeInto => Symbol::PipeInto,
        Tok::Ellipsis => Symbol::Ellipsis,
        Tok::Not => Symbol::Not,
        Tok::Add => Symbol::Add,
        Tok::Sub => Symbol::Sub,
        Tok::Mul => Symbol::Mul,
        Tok::Div => Symbol::Div,
        Tok::Question => Symbol::Question,
        Tok::Assign => Symbol::Assign,
        Tok::Semicolon => Symbol::Semicolon,
        Tok::Colon => Symbol::Colon,
        Tok::Comma => Symbol::Comma,
        Tok::At => Symbol::At,
        Tok::Dot => Symbol::Dot,
        Tok::ParenOpen => Symbol::ParenOpen,
        Tok::ParenClose => Symbol::ParenClose,
        Tok::BraceOpen => Symbol::BraceOpen,
        Tok::BraceClose => Symbol::BraceClose,
        Tok::BracketOpen => Symbol::BracketOpen,
        Tok::BracketClose => Symbol::BracketClose,
        Tok::Unknown => Symbol::Invalid,
    }
}

fn error_at(byte: u32, msg: impl Into<Msg>) -> SyntaxError {
    SyntaxError { byte, msg: msg.into(), other: None }
}

fn zero_error(start: usize, text: &[u8]) -> SyntaxError {
    error_at(start as u32, nul_message(text))
}

/// Reads a whole text as Nix does. `base` has the names that are defined everywhere, and those of `scopedImport`.
///
/// It interns each name when Nix does it.
pub fn read(text: &[u8], dialect: Dialect, syms: &mut Syms, base: &[Sym]) -> Reading {
    let mut parser = Exact::new(text, dialect, syms);
    find_marks(text, &mut parser.tokens.marks);
    let result = parser.parse().and_then(|root| parser.find_free_names(root, base));
    let skips_are_right = parser.tokens.skips_are_right;
    Reading { warnings: parser.warnings, result, skips_are_right, made: parser.made }
}

/// For the start of each function: the start and the end of its comment `/** … */`, which `:doc` of the REPL shows.
pub fn doc_comments(text: &[u8], dialect: Dialect) -> HashMap<u32, (u32, u32)> {
    let mut syms = Syms::for_text(text);
    let mut parser = Exact::new(text, dialect, &mut syms);
    parser.docs = Some(Docs::default());
    _ = parser.parse();
    parser.docs.take().map(|docs| docs.of_functions).unwrap_or_default()
}

/// The last comment `/** … */` in the space between two tokens, but not `/**/` or `/***`.
fn doc_comment(space: &[u8]) -> Option<(usize, usize)> {
    let (mut found, mut at) = (None, 0);
    loop {
        at = space_end(space, at);
        match space.get(at..)? {
            [b'#', ..] => at = line_end(space, at),
            [b'/', b'*', rest @ ..] => {
                let Some(end) = comment_end(space, at) else { return found };
                if matches!(rest, [b'*', c, ..] if !b"/*".contains(c)) {
                    found = Some((at, end));
                }
                at = end;
            }
            _ => return found,
        }
    }
}

#[derive(Default)]
struct Docs {
    /// For the start of a token: the comment before it.
    before: HashMap<u32, (u32, u32)>,
    /// The start of each function.
    starts: HashMap<NodeId, u32>,
    of_functions: HashMap<u32, (u32, u32)>,
}

/// The symbols of Nix before it reads the first file. Of two free names in a set, Nix reports the older symbol.
pub fn first_symbols() -> Syms {
    let mut syms = Syms::empty(1 << 13);
    for name in first_names() {
        syms.intern(name);
    }
    syms
}

/// The error of a text that is not in the grammar. Settings cannot forbid something here.
#[cold]
pub fn grammar_error(text: &[u8]) -> SyntaxError {
    let (dialect, mut syms) = (Dialect { pipes: true, ..Dialect::default() }, Syms::for_text(text));
    let result = Exact::new(text, dialect, &mut syms).parse();
    result.err().unwrap_or_else(|| error_at(NONE, "internal error: only one of the two parsers accepts this text"))
}

struct Exact<'t> {
    tokens: Tokens<'t>,
    syms: &'t mut Syms,
    nodes: Vec<Node>,
    stack: Vec<Entry>,
    warnings: Vec<Warning>,
    made: Vec<Sym>,
    docs: Option<Docs>,
}

/// The state after a symbol was made, `yy_lr_goto_state_`.
fn next_state(state: u8, symbol: u8) -> u8 {
    let row = symbol as usize - TOKENS;
    let at = GOTO_ROWS[row] as i32 + state as i32;
    match usize::try_from(at) {
        Ok(at) if at < ACTIONS.len() && CHECKS[at] == state as i16 => ACTIONS[at] as u8,
        _ => GOTO_DEFAULTS[row],
    }
}

/// The entry of a token in the row of a state.
fn action(state: u8, symbol: usize) -> Option<i16> {
    let row = ROWS[state as usize];
    if row == NO_ROW {
        return None;
    }
    let at = usize::try_from(row as i32 + symbol as i32).ok()?;
    (at < ACTIONS.len() && CHECKS[at] == symbol as i16).then(|| ACTIONS[at])
}

impl<'t> Exact<'t> {
    fn new(text: &'t [u8], dialect: Dialect, syms: &'t mut Syms) -> Exact<'t> {
        let tokens = Tokens {
            lexer: Lexer::new(text, 0),
            modes: Vec::new(),
            dialect,
            last: (0, 0),
            before: (0, 0),
            end_after_path: None,
            marks: Table::default(),
            seen_marks: 0,
            skips_are_right: true,
            pace: Pace::default(),
        };
        let (nodes, stack, warnings, made) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        Exact { tokens, syms, nodes, stack, warnings, made, docs: None }
    }

    /// The loop of `BisonParser::parse`. It reads a token only when the state needs one, because the order of the errors
    /// depends on that.
    fn parse(&mut self) -> Result<NodeId, SyntaxError> {
        self.stack.push(Entry { state: 0, start: 0, end: 0, value: Value::Token });
        let mut ahead: Option<Token> = None;
        loop {
            let state = self.top().state;
            if state == FINAL_STATE {
                self.stack.pop();
                return Ok(self.pop_node());
            }
            if ROWS[state as usize] != NO_ROW {
                let token = match ahead.take() {
                    Some(token) => token,
                    None => self.next_token()?,
                };
                match action(state, token.symbol as usize) {
                    Some(NO_ACTION) => return Err(self.unexpected(state, &token)),
                    Some(next) if next > 0 => {
                        let Token { start, end, value, .. } = token;
                        self.stack.push(Entry { state: next as u8, start, end, value });
                        continue;
                    }
                    Some(rule) => {
                        ahead = Some(token);
                        self.reduce(-rule as usize)?;
                        continue;
                    }
                    None if DEFAULTS[state as usize] == 0 => return Err(self.unexpected(state, &token)),
                    None => ahead = Some(token),
                }
            }
            self.reduce(DEFAULTS[state as usize] as usize)?;
        }
    }

    fn next_token(&mut self) -> Result<Token, SyntaxError> {
        let end = self.tokens.last.1;
        let token = self.tokens.next()?;
        if let Some(docs) = &mut self.docs
            && let Some((from, to)) =
                self.tokens.lexer.text.get(end as usize..token.start as usize).and_then(doc_comment)
        {
            docs.before.insert(token.start, (end + from as u32, end + to as u32));
        }
        Ok(token)
    }

    /// `ExprLambda::setDocComment`: the comment before `at` belongs to `node`, if this is a function without a comment, and
    /// then to the function that is its body.
    fn note_doc(&mut self, node: NodeId, at: u32) {
        let Some(docs) = &mut self.docs else { return };
        let (Some(&comment), mut node) = (docs.before.get(&at), node) else { return };
        while let Node::Lambda { body, .. } = &self.nodes[node as usize]
            && let Some(start) = docs.starts.get(&node)
            && !docs.of_functions.contains_key(start)
        {
            docs.of_functions.insert(*start, comment);
            node = *body;
        }
    }

    fn function(&mut self, start: u32, formals: Vec<Formal>, arg: Option<Sym>, body: NodeId) -> NodeId {
        let function = self.add(Node::Lambda { formals, arg, body });
        if let Some(docs) = &mut self.docs {
            docs.starts.insert(function, start);
        }
        self.note_doc(function, start);
        function
    }

    fn top(&self) -> &Entry {
        self.stack.last().expect("an entry")
    }

    /// `yysyntax_error_`: it names the tokens that can follow, if there are at most four.
    fn unexpected(&self, state: u8, token: &Token) -> SyntaxError {
        let wanted: Vec<&str> = (0..TOKENS)
            .filter(|&symbol| symbol != Symbol::Error as usize)
            .filter(|&symbol| action(state, symbol).is_some_and(|action| action != NO_ACTION))
            .map(|symbol| NAMES[symbol])
            .collect();
        let mut msg = Msg::new("syntax error, unexpected ").text(NAMES[token.symbol as usize]);
        if (1..=4).contains(&wanted.len()) {
            msg = msg.text(", expecting ").text(&wanted.join(" or "));
        }
        error_at(if token.symbol == Symbol::End { token.end } else { token.start }, msg)
    }

    fn reduce(&mut self, rule: usize) -> Result<(), SyntaxError> {
        let first = self.stack.len() - LENGTHS[rule] as usize;
        let (start, end) = match self.stack.get(first) {
            Some(entry) => (entry.start, self.top().end),
            None => (self.top().end, self.top().end),
        };
        let mut parts: Vec<Entry> = self.stack.drain(first..).collect();
        let value = self.apply(RULES[rule], start, end, &mut parts)?;
        let state = next_state(self.top().state, RESULTS[rule]);
        self.stack.push(Entry { state, start, end, value });
        Ok(())
    }

    fn apply(&mut self, rule: Rule, start: u32, end: u32, parts: &mut [Entry]) -> Result<Value, SyntaxError> {
        let node = match rule {
            Rule::Never => unreachable!("a rule of the REPL"),
            Rule::First => return Ok(take(parts, 0)),
            Rule::Second => return Ok(take(parts, 1)),
            Rule::Lambda => {
                let body = node(parts, 2);
                let arg = Some(self.name(&parts[0]));
                self.function(start, Vec::new(), arg, body)
            }
            Rule::PatternLambda => self.pattern(start, take(parts, 0), None, node(parts, 2))?,
            Rule::PatternThenName => {
                let arg = self.name(&parts[2]);
                self.pattern(start, take(parts, 0), Some(arg), node(parts, 4))?
            }
            Rule::NameThenPattern => {
                let arg = self.name(&parts[0]);
                self.pattern(start, take(parts, 2), Some(arg), node(parts, 4))?
            }
            Rule::Assert => self.parts(&[node(parts, 1), node(parts, 3)]),
            Rule::With => self.add(Node::With { subject: node(parts, 1), body: node(parts, 3) }),
            Rule::LetIn => {
                let (set, body) = (node(parts, 1), node(parts, 3));
                if !self.set(set).dynamic.is_empty() {
                    return Err(error_at(start, "dynamic attributes not allowed in let"));
                }
                self.add(Node::Let { set, body })
            }
            Rule::If => self.parts(&[node(parts, 1), node(parts, 3), node(parts, 5)]),
            Rule::Prefix => self.parts(&[node(parts, 1)]),
            Rule::Operator => self.parts(&[node(parts, 0), node(parts, 2)]),
            Rule::PipeInto | Rule::Swapped => self.parts(&[node(parts, 2), node(parts, 0)]),
            Rule::Has => self.select(node(parts, 0), None, take(parts, 2)),
            Rule::Apply => {
                let (function, argument) = (node(parts, 0), node(parts, 1));
                let call = self.parts(&[function, argument]);
                self.warn_of_old_or(argument);
                call
            }
            Rule::Head => {
                let head = node(parts, 0);
                if let Node::OldOr { parts, .. } = self.nodes[head as usize] {
                    self.nodes[head as usize] = Node::Parts(parts.to_vec());
                }
                head
            }
            Rule::Select => self.select(node(parts, 0), None, take(parts, 2)),
            Rule::SelectOr => {
                let default = node(parts, 4);
                let select = self.select(node(parts, 0), Some(default), take(parts, 2));
                self.warn_of_old_or(default);
                select
            }
            Rule::OldOr => {
                let name = self.syms.intern(b"or");
                let or = self.add(Node::Var { name, at: start });
                self.add(Node::OldOr { start, parts: [node(parts, 0), or], end })
            }
            Rule::Var if self.text_of(&parts[0]) == b"__curPos" => self.parts(&[]),
            Rule::Var => {
                let name = self.name(&parts[0]);
                self.add(Node::Var { name, at: start })
            }
            Rule::Leaf => self.parts(&[]),
            Rule::Path => {
                self.lint_path(start, end)?;
                self.parts(&[])
            }
            Rule::Uri => {
                self.lint_uri(start, end)?;
                let Value::Text(text) = take(parts, 0) else { unreachable!() };
                self.add(Node::Text(text))
            }
            Rule::Text => {
                let Value::Text(text) = take(parts, 0) else { unreachable!() };
                self.add(Node::Text(text))
            }
            Rule::NoText => self.add(Node::Text(Vec::new())),
            Rule::Indented => self.indented(take(parts, 1)),
            Rule::PathParts => self.parts(&[node(parts, 1)]),
            Rule::OldLet => {
                let set = node(parts, 2);
                self.set(set).recursive = true;
                self.parts(&[set])
            }
            Rule::RecSet => {
                let set = node(parts, 2);
                self.set(set).recursive = true;
                set
            }
            Rule::Set => node(parts, 1),
            Rule::EmptySet | Rule::NoBindings => self.add(Node::Set(Box::default())),
            Rule::MorePart => self.parts(&[node(parts, 0), node(parts, 2)]),
            Rule::Part => self.parts(&[node(parts, 1)]),
            Rule::TextPart => self.parts(&[node(parts, 2)]),
            Rule::HomePath if self.tokens.dialect.pure => {
                let literal = self.text_of(&parts[0]);
                let msg = Msg::new("the path '").bytes(literal).text("' can not be resolved in pure mode");
                return Err(error_at(NONE, msg));
            }
            Rule::HomePath => {
                self.lint_absolute_path("home", start, end)?;
                self.parts(&[])
            }
            Rule::Binding => {
                let set = node(parts, 0);
                self.bind(set, take(parts, 1), parts[1].start, node(parts, 3))?
            }
            Rule::FirstBinding => {
                let set = self.add(Node::Set(Box::default()));
                self.bind(set, take(parts, 0), start, node(parts, 2))?
            }
            Rule::Inherit => self.inherit(node(parts, 0), take(parts, 2), Kind::Inherited)?,
            Rule::InheritFrom => {
                let (set, source) = (node(parts, 0), node(parts, 3));
                self.set(set).sources.push(source);
                self.inherit(set, take(parts, 5), Kind::InheritedFrom)?
            }
            Rule::IndentedText => {
                let (Value::Pieces(mut all), Value::Pieces(piece)) = (take(parts, 0), take(parts, 1)) else {
                    unreachable!()
                };
                all.extend(piece);
                return Ok(Value::Pieces(all));
            }
            Rule::IndentedPart => {
                let Value::Pieces(mut all) = take(parts, 0) else { unreachable!() };
                all.push(Piece::Value(node(parts, 2)));
                return Ok(Value::Pieces(all));
            }
            Rule::NoPieces => return Ok(Value::Pieces(Vec::new())),
            Rule::NoNames => return Ok(Value::Names(Vec::new())),
            Rule::NoItems => return Ok(Value::Node(self.parts(&[]))),
            Rule::NoFormals => return Ok(Value::Formals(Vec::new())),
            Rule::MoreItems => {
                let (list, item) = (node(parts, 0), node(parts, 1));
                let Node::Parts(items) = &mut self.nodes[list as usize] else { unreachable!() };
                items.push(item);
                self.warn_of_old_or(item);
                list
            }
            Rule::MoreNames | Rule::MoreStringNames => {
                let Value::Names(mut names) = take(parts, 0) else { unreachable!() };
                let name = self.attribute_name(&parts[1]);
                if matches!(name, Name::Dynamic(_)) {
                    return Err(error_at(parts[1].start, "dynamic attributes not allowed in inherit"));
                }
                names.push((name, parts[1].start));
                return Ok(Value::Names(names));
            }
            Rule::MorePath => {
                let Value::Names(mut names) = take(parts, 0) else { unreachable!() };
                names.push((self.attribute_name(&parts[2]), start));
                return Ok(Value::Names(names));
            }
            Rule::FirstPath => return Ok(Value::Names(vec![(self.attribute_name(&parts[0]), start)])),
            Rule::MoreFormals => {
                let (Value::Formals(mut all), Value::Formals(formal)) = (take(parts, 0), take(parts, 2)) else {
                    unreachable!()
                };
                all.extend(formal);
                return Ok(Value::Formals(all));
            }
            Rule::Formal => {
                let name = self.name(&parts[0]);
                return Ok(Value::Formals(vec![Formal { name, at: start, default: None }]));
            }
            Rule::FormalDefault => {
                let name = self.name(&parts[0]);
                return Ok(Value::Formals(vec![Formal { name, at: start, default: Some(node(parts, 2)) }]));
            }
        };
        Ok(Value::Node(node))
    }

    /// `diagnose` of Nix
    fn lint(&mut self, level: Lint, setting: &str, at: u32, msg: Msg) -> Result<(), SyntaxError> {
        let msg = msg.text(&format!(" ({setting})"));
        match level {
            Lint::Ignore => {}
            Lint::Warn => self.warnings.push(Warning::Lint { at, msg }),
            Lint::Fatal => return Err(error_at(at, msg)),
        }
        Ok(())
    }

    fn literal(&self, start: u32, end: u32) -> &'t [u8] {
        &self.tokens.lexer.text[start as usize..end as usize]
    }

    fn lint_uri(&mut self, start: u32, end: u32) -> Result<(), SyntaxError> {
        let level = self.tokens.dialect.urls;
        let state = if level == Lint::Fatal { "disallowed" } else { "discouraged" };
        let msg = Msg::new("URL literals are ").shown(state).text(". Consider using a string literal \"");
        let msg = msg.bytes(self.literal(start, end)).text("\" instead");
        self.lint(level, "lint-url-literals", start, msg)
    }

    fn lint_path(&mut self, start: u32, end: u32) -> Result<(), SyntaxError> {
        let literal = self.literal(start, end);
        match literal.first() {
            Some(b'/') => self.lint_absolute_path("absolute", start, end),
            Some(b'.') => Ok(()),
            _ => {
                let msg = Msg::new("relative path literal '").bytes(literal);
                let msg = msg.text("' should be prefixed with '.' for clarity: './").bytes(literal).text("'");
                self.lint(self.tokens.dialect.short_paths, "lint-short-path-literals", start, msg)
            }
        }
    }

    fn lint_absolute_path(&mut self, kind: &str, start: u32, end: u32) -> Result<(), SyntaxError> {
        let msg = Msg::new(kind).text(" path literals are not portable. Consider replacing path literal '");
        let msg = msg.bytes(self.literal(start, end)).text("' by a string, relative path, or parameter");
        self.lint(self.tokens.dialect.absolute_paths, "lint-absolute-path-literals", start, msg)
    }

    fn add(&mut self, node: Node) -> NodeId {
        self.nodes.push(node);
        self.nodes.len() as NodeId - 1
    }

    fn parts(&mut self, parts: &[NodeId]) -> NodeId {
        self.add(Node::Parts(parts.to_vec()))
    }

    fn pop_node(&mut self) -> NodeId {
        match self.stack.pop() {
            Some(Entry { value: Value::Node(node), .. }) => node,
            _ => unreachable!("the start symbol is an expression"),
        }
    }

    fn text_of(&self, entry: &Entry) -> &[u8] {
        &self.tokens.lexer.text[entry.start as usize..entry.end as usize]
    }

    fn name(&mut self, entry: &Entry) -> Sym {
        let name = self.syms.intern(&self.tokens.lexer.text[entry.start as usize..entry.end as usize]);
        self.made.push(name);
        name
    }

    fn attribute_name(&mut self, entry: &Entry) -> Name {
        match entry.value {
            Value::Token => Name::Static(self.name(entry)),
            Value::Node(node) => match &self.nodes[node as usize] {
                Node::Text(text) => {
                    let name = self.syms.intern(text);
                    self.made.push(name);
                    Name::Static(name)
                }
                _ => Name::Dynamic(node),
            },
            _ => unreachable!(),
        }
    }

    fn set(&mut self, node: NodeId) -> &mut Set {
        match &mut self.nodes[node as usize] {
            Node::Set(set) => set,
            _ => unreachable!("bindings are a set"),
        }
    }

    fn is_set(&self, node: NodeId) -> bool {
        matches!(self.nodes[node as usize], Node::Set(_))
    }

    fn select(&mut self, value: NodeId, default: Option<NodeId>, path: Value) -> NodeId {
        let Value::Names(path) = path else { unreachable!() };
        let dynamic = path.iter().filter_map(|(name, _)| match name {
            Name::Dynamic(node) => Some(*node),
            Name::Static(_) => None,
        });
        let parts = std::iter::once(value).chain(default).chain(dynamic).collect();
        self.add(Node::Parts(parts))
    }

    fn warn_of_old_or(&mut self, node: NodeId) {
        if let Node::OldOr { start, end, .. } = self.nodes[node as usize] {
            self.warnings.push(Warning::OldOr { start, end });
        }
    }

    fn indented(&mut self, pieces: Value) -> NodeId {
        let Value::Pieces(pieces) = pieces else { unreachable!() };
        let (mut parts, mut last_text, mut count) = (Vec::new(), None, 0);
        strip_indentation(self.tokens.lexer.text, &pieces, |part| {
            count += 1;
            match part {
                Part::Text(text) => last_text = Some(text.to_vec()),
                Part::Value(node) => parts.push(node),
            }
        });
        match (count, last_text) {
            (0, _) => self.add(Node::Text(Vec::new())),
            (1, Some(text)) => self.add(Node::Text(text)),
            // The string has the value itself, so `''${"a"}''` is as good as `"a"`.
            (1, None) if matches!(self.nodes[parts[0] as usize], Node::Text(_)) => parts[0],
            _ => self.add(Node::Parts(parts)),
        }
    }

    /// `ParserState::validateFormals`
    fn pattern(&mut self, start: u32, formals: Value, arg: Option<Sym>, body: NodeId) -> Result<NodeId, SyntaxError> {
        let Value::Formals(mut formals) = formals else { unreachable!() };
        formals.sort_by_key(|formal| (formal.name, formal.at));
        let double = formals.windows(2).find(|two| two[0].name == two[1].name).map(|two| (two[1].name, two[1].at));
        let double = double.or_else(|| formals.iter().find(|formal| Some(formal.name) == arg).map(|f| (f.name, start)));
        if let Some((name, at)) = double {
            let msg = Msg::new("duplicate formal function argument '").bytes(self.syms.text(name)).text("'");
            return Err(error_at(at, msg));
        }
        if formals.len() > MAX_FORMALS {
            let msg = Msg::new("too many formal arguments, implementation supports at most ").shown(MAX_FORMALS);
            return Err(error_at(start, msg));
        }
        Ok(self.function(start, formals, arg, body))
    }

    fn inherit(&mut self, set: NodeId, names: Value, kind: Kind) -> Result<NodeId, SyntaxError> {
        let Value::Names(names) = names else { unreachable!() };
        for (name, at) in names {
            let Name::Static(name) = name else { unreachable!() };
            if let Some(old) = self.set(set).attributes.get(&name).copied() {
                return Err(self.already_defined(&[Name::Static(name)], at, old.at));
            }
            let value = match kind {
                Kind::Inherited => self.add(Node::Var { name, at }),
                _ => self.parts(&[]),
            };
            self.set(set).attributes.insert(name, Attribute { value, at, kind });
        }
        Ok(set)
    }

    /// `ParserState::addAttr` for `path = value`. The result is the set.
    fn bind(&mut self, set: NodeId, path: Value, at: u32, value: NodeId) -> Result<NodeId, SyntaxError> {
        let Value::Names(path) = path else { unreachable!() };
        let mut names: Vec<Name> = path.into_iter().map(|(name, _)| name).collect();
        let last = names.len() - 1;
        let mut inner = set;
        for i in 0..last {
            inner = match names[i] {
                Name::Static(name) => match self.set(inner).attributes.get(&name).copied() {
                    Some(old) if self.is_set(old.value) => old.value,
                    Some(old) => return Err(self.already_defined(&names[..=i], at, old.at)),
                    None => {
                        let new = self.add(Node::Set(Box::default()));
                        self.set(inner).attributes.insert(name, Attribute { value: new, at, kind: Kind::Plain });
                        new
                    }
                },
                Name::Dynamic(name) => {
                    let new = self.add(Node::Set(Box::default()));
                    self.set(inner).dynamic.push((name, new));
                    new
                }
            };
        }
        match names[last] {
            Name::Static(name) => {
                self.add_attribute(inner, &mut names, name, Attribute { value, at, kind: Kind::Plain })?
            }
            Name::Dynamic(name) => self.set(inner).dynamic.push((name, value)),
        }
        self.note_doc(value, at);
        Ok(set)
    }

    /// Two set literals for one name become one set. `names` is the whole path, for the message.
    fn add_attribute(
        &mut self,
        set: NodeId,
        names: &mut Vec<Name>,
        name: Sym,
        new: Attribute,
    ) -> Result<(), SyntaxError> {
        let Some(old) = self.set(set).attributes.get(&name).copied() else {
            self.set(set).attributes.insert(name, new);
            return Ok(());
        };
        if !self.is_set(old.value) || !self.is_set(new.value) {
            return Err(self.already_defined(names, new.at, old.at));
        }
        let added = std::mem::take(self.set(new.value));
        for (&name, &attribute) in &added.attributes {
            names.push(Name::Static(name));
            self.add_attribute(old.value, names, name, attribute)?;
            names.pop();
        }
        let old = self.set(old.value);
        old.dynamic.extend(added.dynamic);
        old.sources.extend(added.sources);
        Ok(())
    }

    fn already_defined(&self, names: &[Name], at: u32, old: u32) -> SyntaxError {
        let mut path = Vec::new();
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                path.push(b'.');
            }
            let Name::Static(name) = name else { unreachable!("a dynamic name always has a new set") };
            write_name(self.syms.text(*name), &mut path);
        }
        let msg = Msg::new("attribute '").bytes(&path).text("' already defined at ");
        SyntaxError { byte: at, msg, other: Some(old) }
    }

    /// `Expr::bindVars`: finds the first name that nothing defines.
    fn find_free_names(&mut self, root: NodeId, base: &[Sym]) -> Result<(), SyntaxError> {
        let mut defined = vec![0u32; self.syms.len()];
        base.iter().for_each(|&name| defined[name as usize] += 1);
        let mut withs = 0u32;
        let mut steps = vec![Step::Visit(root)];
        let mut pace = Pace::default();
        while let Some(step) = steps.pop() {
            pace.goes_on(NS).then_some(()).ok_or_else(SyntaxError::nothing)?;
            match step {
                Step::Visit(node) => self.visit(node, &mut defined, &mut steps),
                Step::VisitOuter(name, at) if defined[name as usize] < 2 && withs == 0 => {
                    return Err(self.undefined(name, at));
                }
                Step::VisitOuter(..) => {}
                Step::Use(name, at) if defined[name as usize] == 0 && withs == 0 => {
                    return Err(self.undefined(name, at));
                }
                Step::Use(..) => {}
                Step::EnterWith => withs += 1,
                Step::LeaveWith => withs -= 1,
                Step::Leave(node) => self.names_of(node, |name| defined[name as usize] -= 1),
            }
        }
        Ok(())
    }

    fn undefined(&self, name: Sym, at: u32) -> SyntaxError {
        let mut shown = Vec::new();
        write_name(self.syms.text(name), &mut shown);
        error_at(at, Msg::new("undefined variable '").bytes(&shown).text("'"))
    }

    fn names_of(&self, node: NodeId, mut each: impl FnMut(Sym)) {
        match &self.nodes[node as usize] {
            Node::Set(set) => set.attributes.keys().for_each(|&name| each(name)),
            Node::Lambda { formals, arg, .. } => {
                formals.iter().map(|formal| formal.name).chain(*arg).for_each(each);
            }
            _ => unreachable!("no names"),
        }
    }

    /// Puts the parts of a node on the stack of steps, the first one on the top.
    fn visit(&self, node: NodeId, defined: &mut [u32], steps: &mut Vec<Step>) {
        let first = steps.len();
        match &self.nodes[node as usize] {
            Node::Text(_) => {}
            Node::Var { name, at } => steps.push(Step::Use(*name, *at)),
            Node::Parts(parts) => steps.extend(parts.iter().map(|&part| Step::Visit(part))),
            Node::OldOr { parts, .. } => steps.extend(parts.map(Step::Visit)),
            Node::With { subject, body } => {
                steps.extend([Step::Visit(*subject), Step::EnterWith, Step::Visit(*body), Step::LeaveWith]);
            }
            Node::Lambda { formals, body, .. } => {
                self.names_of(node, |name| defined[name as usize] += 1);
                steps.extend(formals.iter().filter_map(|formal| formal.default).map(Step::Visit));
                steps.extend([Step::Visit(*body), Step::Leave(node)]);
            }
            Node::Set(set) => {
                self.visit_bindings(node, set, set.recursive, defined, steps);
                if set.recursive {
                    steps.push(Step::Leave(node));
                }
            }
            Node::Let { set: names, body } => {
                let Node::Set(set) = &self.nodes[*names as usize] else { unreachable!() };
                self.visit_bindings(*names, set, true, defined, steps);
                steps.extend([Step::Visit(*body), Step::Leave(*names)]);
            }
        }
        steps[first..].reverse();
    }

    fn visit_bindings(&self, node: NodeId, set: &Set, recursive: bool, defined: &mut [u32], steps: &mut Vec<Step>) {
        if recursive {
            self.names_of(node, |name| defined[name as usize] += 1);
        }
        steps.extend(set.sources.iter().map(|&source| Step::Visit(source)));
        for (&name, attribute) in &set.attributes {
            steps.push(match attribute.kind {
                Kind::Inherited if recursive => Step::VisitOuter(name, attribute.at),
                _ => Step::Visit(attribute.value),
            });
        }
        steps.extend(set.dynamic.iter().flat_map(|&(name, value)| [Step::Visit(name), Step::Visit(value)]));
    }
}

/// The work that is left. The names of a scope count from the visit of its node to `Leave`.
enum Step {
    Visit(NodeId),
    Use(Sym, u32),
    /// `inherit x` in a scope that defines `x` itself.
    VisitOuter(Sym, u32),
    EnterWith,
    LeaveWith,
    Leave(NodeId),
}

fn take(parts: &mut [Entry], i: usize) -> Value {
    std::mem::take(&mut parts[i].value)
}

fn node(parts: &[Entry], i: usize) -> NodeId {
    match parts[i].value {
        Value::Node(node) => node,
        _ => unreachable!("no expression"),
    }
}

#[cfg(test)]
mod tests {
    use super::doc_comments;
    use crate::lex::Dialect;

    fn docs(text: &str) -> Vec<(u32, &str)> {
        let docs = doc_comments(text.as_bytes(), Dialect::default());
        let mut docs: Vec<_> = docs.iter().map(|(&at, &(from, to))| (at, &text[from as usize..to as usize])).collect();
        docs.sort_unstable();
        docs
    }

    #[test]
    fn comments_of_functions() {
        assert_eq!(docs("/** a */ x: y: x"), [(9, "/** a */"), (12, "/** a */")]);
        assert_eq!(docs("/** a */ x: /** b */ y: x"), [(9, "/** a */"), (21, "/** b */")]);
        assert_eq!(docs("{ /** a */ # b\n /* c */ x.y = { z }: z; }"), [(30, "/** a */")]);
        assert_eq!(docs("{ /** a */ x = /** b */ (y: z: y); }"), [(25, "/** a */"), (28, "/** a */")]);
        assert_eq!(docs("{ /** a */ x = /** b */ y: z: y; }"), [(24, "/** b */"), (27, "/** b */")]);
        assert_eq!(
            docs("[ (/** a */ x: with x; y: y) (/***/ x: 1) (/**/ x: 1) (/*** a */ x: 1) ]"),
            [(12, "/** a */")]
        );
        assert_eq!(docs("\"/** a */\" + ''/** b */ ${/** c */ x: x}''"), [(35, "/** c */")]);
    }
}
