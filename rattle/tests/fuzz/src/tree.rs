//! Nix programs as trees, and their text.

use crate::random::Random;

#[derive(Clone, PartialEq, Debug)]
pub enum Tree {
    /// A text that needs no parentheses.
    Word(String),
    Text(Vec<Part>),
    Indented(Vec<Part>),
    /// Starts with a text, as `./a${b}`.
    Path(Vec<Part>),
    List(Vec<Tree>),
    Set {
        rec: bool,
        bindings: Vec<Binding>,
    },
    Let(Vec<Binding>, Box<Tree>),
    With(Box<Tree>, Box<Tree>),
    Assert(Box<Tree>, Box<Tree>),
    If(Box<[Tree; 3]>),
    Function(Param, Box<Tree>),
    /// The function, then its arguments.
    Call(Vec<Tree>),
    Select(Box<Tree>, Vec<Name>, Option<Box<Tree>>),
    Has(Box<Tree>, Vec<Name>),
    /// `-` or `!`
    Unary(&'static str, Box<Tree>),
    Binary(&'static str, Box<[Tree; 2]>),
}

/// A part of a string. `Raw` is already in the form that the source needs.
#[derive(Clone, PartialEq, Debug)]
pub enum Part {
    Raw(String),
    Value(Tree),
}

#[derive(Clone, PartialEq, Debug)]
pub enum Name {
    Plain(String),
    Value(Tree),
}

#[derive(Clone, PartialEq, Debug)]
pub enum Binding {
    Value(Vec<Name>, Tree),
    Inherit(Vec<String>),
    InheritFrom(Tree, Vec<String>),
}

#[derive(Clone, PartialEq, Debug)]
pub enum Param {
    Name(String),
    Pattern { all: Option<(String, bool)>, names: Vec<(String, Option<Tree>)>, open: bool },
}

pub fn word(text: impl Into<String>) -> Tree {
    Tree::Word(text.into())
}

pub fn text(raw: impl Into<String>) -> Tree {
    Tree::Text(vec![Part::Raw(raw.into())])
}

pub fn call(function: Tree, args: impl IntoIterator<Item = Tree>) -> Tree {
    Tree::Call(std::iter::once(function).chain(args).collect())
}

pub fn builtin(name: &str) -> Tree {
    word(format!("builtins.{name}"))
}

pub fn plain(name: &str) -> Name {
    Name::Plain(name.to_string())
}

pub fn bind(name: &str, value: Tree) -> Binding {
    Binding::Value(vec![plain(name)], value)
}

pub fn set(bindings: Vec<Binding>) -> Tree {
    Tree::Set { rec: false, bindings }
}

pub fn select(from: Tree, name: &str) -> Tree {
    Tree::Select(Box::new(from), vec![plain(name)], None)
}

pub fn binary(operator: &'static str, left: Tree, right: Tree) -> Tree {
    Tree::Binary(operator, Box::new([left, right]))
}

pub fn function(name: &str, body: Tree) -> Tree {
    Tree::Function(Param::Name(name.to_string()), Box::new(body))
}

fn is_identifier(name: &str) -> bool {
    let is_start = |c: char| c.is_ascii_alphabetic() || c == '_';
    let keywords = ["if", "then", "else", "assert", "with", "let", "in", "rec", "inherit"];
    name.starts_with(is_start)
        && name.chars().all(|c| is_start(c) || c.is_ascii_digit() || c == '\'' || c == '-')
        && !keywords.contains(&name)
}

/// What stands between two tokens. A `Style` without a seed gives single spaces.
pub struct Writer {
    pub out: String,
    random: Option<Random>,
}

impl Writer {
    pub fn new(random: Option<Random>) -> Writer {
        Writer { out: String::new(), random }
    }

    fn space(&mut self) {
        // The evaluator compiles a long value later than a short one.
        const LONG: &str =
            " # a value that is as long as this comment gets its code when somebody needs it, but Nix does not do this\n";
        let spaces =
            ["\n", "\n  ", "  ", "\t", "\r\n", " /* ) */ ", " # ''\n", " # } ]\n", "\n\n", " /* ${ \" */ ", LONG];
        let random = self.random.as_mut();
        let space = random.and_then(|random| random.percent(12).then(|| *random.pick(&spaces)));
        self.out.push_str(space.unwrap_or(" "));
    }

    fn put(&mut self, text: &str) {
        self.out.push_str(text);
    }

    fn token(&mut self, text: &str) {
        self.put(text);
        self.space();
    }

    fn name(&mut self, name: &str) {
        if is_identifier(name) {
            self.put(name);
        } else {
            self.put(&format!("\"{name}\""));
        }
    }

    fn names(&mut self, names: &[Name]) {
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                self.put(".");
            }
            match name {
                Name::Plain(name) => self.name(name),
                Name::Value(Tree::Text(parts)) if parts.iter().any(|part| matches!(part, Part::Value(_))) => {
                    self.parts(parts, "\"");
                }
                Name::Value(value) => self.interpolation(value),
            }
        }
    }

    fn interpolation(&mut self, value: &Tree) {
        self.put("${");
        self.tree(value);
        self.put("}");
    }

    fn parts(&mut self, parts: &[Part], quote: &str) {
        self.put(quote);
        for part in parts {
            match part {
                Part::Raw(text) => self.put(text),
                Part::Value(value) => self.interpolation(value),
            }
        }
        self.put(quote);
    }

    fn bindings(&mut self, bindings: &[Binding]) {
        for binding in bindings {
            match binding {
                Binding::Value(names, value) => {
                    self.names(names);
                    self.space();
                    self.token("=");
                    self.tree(value);
                }
                Binding::Inherit(names) => self.inherited(names),
                Binding::InheritFrom(from, names) => {
                    self.token("inherit");
                    self.put("(");
                    self.tree(from);
                    self.put(")");
                    names.iter().for_each(|name| {
                        self.space();
                        self.name(name);
                    });
                }
            }
            self.token(";");
        }
    }

    fn inherited(&mut self, names: &[String]) {
        self.put("inherit");
        for name in names {
            self.space();
            self.name(name);
        }
    }

    /// A tree where only a selection or something simpler can stand.
    fn simple(&mut self, tree: &Tree) {
        let is_simple = match tree {
            Tree::Word(text) => !text.starts_with('-'),
            Tree::Text(_) | Tree::Indented(_) | Tree::Path(_) | Tree::List(_) | Tree::Set { .. } => true,
            Tree::Select(_, _, default) => default.is_none(),
            _ => false,
        };
        if is_simple {
            return self.tree(tree);
        }
        self.put("(");
        self.tree(tree);
        self.put(")");
    }

    fn param(&mut self, param: &Param) {
        let Param::Pattern { all, names, open } = param else {
            let Param::Name(name) = param else { unreachable!() };
            return self.put(name);
        };
        if let Some((name, true)) = all {
            self.put(&format!("{name}@"));
        }
        self.token("{");
        for (i, (name, default)) in names.iter().enumerate() {
            if i > 0 {
                self.token(",");
            }
            self.put(name);
            if let Some(default) = default {
                self.space();
                self.token("?");
                self.tree(default);
            }
            self.space();
        }
        if *open {
            self.put(if names.is_empty() { "... " } else { ", ... " });
        }
        self.put("}");
        if let Some((name, false)) = all {
            self.put(&format!("@{name}"));
        }
    }

    pub fn tree(&mut self, tree: &Tree) {
        match tree {
            Tree::Word(text) => self.put(text),
            Tree::Text(parts) => self.parts(parts, "\""),
            Tree::Indented(parts) => self.parts(parts, "''"),
            Tree::Path(parts) => self.parts(parts, ""),
            Tree::List(items) => {
                self.token("[");
                for item in items {
                    self.simple(item);
                    self.space();
                }
                self.put("]");
            }
            Tree::Set { rec, bindings } => {
                if *rec {
                    self.token("rec");
                }
                self.token("{");
                self.bindings(bindings);
                self.put("}");
            }
            Tree::Let(bindings, body) => {
                self.token("let");
                self.bindings(bindings);
                self.token("in");
                self.tree(body);
            }
            Tree::With(names, body) => {
                self.token("with");
                self.tree(names);
                self.token(";");
                self.tree(body);
            }
            Tree::Assert(condition, body) => {
                self.token("assert");
                self.tree(condition);
                self.token(";");
                self.tree(body);
            }
            Tree::If(parts) => {
                for (keyword, part) in ["if", "then", "else"].into_iter().zip(&**parts) {
                    self.token(keyword);
                    self.tree(part);
                    self.space();
                }
            }
            Tree::Function(param, body) => {
                self.param(param);
                self.token(":");
                self.tree(body);
            }
            Tree::Call(items) => {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.space();
                    }
                    self.simple(item);
                }
            }
            Tree::Select(from, names, default) => {
                match &**from {
                    // `1.a` and `./a.b` have another meaning.
                    Tree::Word(text) if !text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') => {
                        self.put(&format!("({text})"));
                    }
                    Tree::Path(_) => {
                        self.put("(");
                        self.tree(from);
                        self.put(")");
                    }
                    _ => self.simple(from),
                }
                self.put(".");
                self.names(names);
                if let Some(default) = default {
                    self.space();
                    self.token("or");
                    self.simple(default);
                }
            }
            Tree::Has(from, names) => {
                self.simple(from);
                self.space();
                self.token("?");
                self.names(names);
            }
            Tree::Unary(operator, operand) => {
                self.put(operator);
                self.simple(operand);
            }
            Tree::Binary(operator, sides) => {
                self.operand(&sides[0], operator, true);
                self.space();
                self.token(operator);
                self.operand(&sides[1], operator, false);
            }
        }
    }

    /// Leaves the parentheses out where the grammar allows it.
    fn operand(&mut self, side: &Tree, operator: &str, is_left: bool) {
        let (outer, takes) = strength(operator);
        let is_plain = match side {
            Tree::Call(_) => true,
            Tree::Has(..) => outer > 2,
            Tree::Binary(inner, _) => {
                let (inner, _) = strength(inner);
                inner < outer || inner == outer && takes == if is_left { Side::Left } else { Side::Right }
            }
            _ => false,
        };
        if is_plain { self.tree(side) } else { self.simple(side) }
    }
}

pub fn to_text(tree: &Tree, random: Option<Random>) -> String {
    let mut writer = Writer::new(random);
    writer.tree(tree);
    writer.out
}

/// The side that needs no parentheses for the same operator.
#[derive(PartialEq)]
enum Side {
    Left,
    Right,
    None,
}

/// The place of an operator in the table of the Nix manual. A small number binds first.
fn strength(operator: &str) -> (u32, Side) {
    match operator {
        "++" => (3, Side::Right),
        "*" | "/" => (4, Side::Left),
        "+" | "-" => (5, Side::Left),
        "//" => (7, Side::Right),
        "<" | "<=" | ">" | ">=" => (8, Side::None),
        "==" | "!=" => (9, Side::None),
        "&&" => (10, Side::Left),
        "||" => (11, Side::Left),
        _ => (12, Side::Right),
    }
}
