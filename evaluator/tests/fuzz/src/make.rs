//! Makes random programs.
//!
//! Most parts have the type that their place needs, so that a program gives a value and not at once an error. `wild` is how
//! often a part has any other type or fails. A function sees only those functions that are older than itself, so each
//! program ends.

use std::rc::Rc;

use crate::data::*;
use crate::random::Random;
use crate::tree::*;
use crate::types::*;

pub struct Variable {
    pub name: String,
    pub of: Type,
    /// It has a place, but nobody may use it now.
    pub hidden: bool,
    pub from_with: bool,
}

pub struct Maker<'s> {
    pub random: Random,
    pub signatures: &'s [Signature],
    pub scope: Vec<Variable>,
    /// How many more parts the program may have.
    budget: usize,
    /// In thousandths.
    wild: usize,
    traces: usize,
    /// How often a part is a variable that fits, in percent.
    pub variables: usize,
}

/// The program with this number, in the form that the evaluators take: the format, then the text.
pub fn program(seed: u64, number: u64, signatures: &[Signature]) -> (char, Tree) {
    let mut random = Random::new(seed, number);
    let format = *random.pick(&['s', 's', 's', 's', 's', 's', 'l', 'l', 'j', 'x']);
    let wild = *random.pick(&[0, 0, 0, 2, 10, 40, 150]);
    let budget = *random.pick(&[15, 30, 60, 120]);
    let mut maker = Maker::new(random, signatures, budget, wild);
    let tree = maker.root();
    (format, tree)
}

pub fn style(seed: u64, number: u64) -> Option<Random> {
    let mut random = Random::new(seed ^ 0x5EED, number);
    if random.percent(50) { Some(random) } else { None }
}

impl Maker<'_> {
    pub fn new(random: Random, signatures: &[Signature], budget: usize, wild: usize) -> Maker<'_> {
        Maker { random, signatures, scope: Vec::new(), budget, wild, traces: 0, variables: 25 }
    }

    fn root(&mut self) -> Tree {
        let of = match self.random.below(10) {
            0..=2 => list(Type::Any),
            3..=5 => self.some_fields(1),
            _ => self.some_type(2),
        };
        let depth = 3 + self.random.below(5);
        self.make(&of, depth)
    }

    // Types.

    pub fn some_type(&mut self, depth: usize) -> Type {
        let deep = if depth > 0 { 1 } else { 0 };
        let weights = [1, 5, 2, 3, 6, 2, 3 * deep, 5 * deep, 2 * deep, 3 * deep, 1, 1];
        match self.random.weighted(&weights) {
            0 => Type::Null,
            1 => Type::Int,
            2 => Type::Float,
            3 => Type::Bool,
            4 => Type::Text,
            5 => Type::Path,
            6 => list(self.some_type(depth - 1)),
            7 => self.some_fields(depth - 1),
            8 => attrs(self.some_type(depth - 1)),
            9 => {
                let from = self.some_type(depth - 1);
                arrow(from, self.some_type(depth - 1))
            }
            10 => Type::Derivation,
            _ => Type::Any,
        }
    }

    pub fn some_fields(&mut self, depth: usize) -> Type {
        let names = self.some_names(5);
        Type::Set(Rc::new(names.into_iter().map(|name| (name, self.some_type(depth))).collect()))
    }

    pub fn some_names(&mut self, most: usize) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for _ in 0..self.random.below(most + 1) {
            let name = self.some_name();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    pub fn some_name(&mut self) -> String {
        let odd = self.random.percent(4);
        if odd { self.random.pick(&ODD_NAMES).to_string() } else { self.variable_name() }
    }

    fn variable_name(&mut self) -> String {
        self.random.pick(&NAMES).to_string()
    }

    // Variables.

    fn is_usable(&self, index: usize) -> bool {
        let variable = &self.scope[index];
        let same = |other: &Variable| other.name == variable.name;
        let is_plain = !ODD_NAMES.contains(&&*variable.name);
        let is_covered = if variable.from_with {
            self.scope.iter().any(|other| same(other) && !other.from_with) || self.scope[index + 1..].iter().any(same)
        } else {
            self.scope[index + 1..].iter().any(|other| same(other) && !other.from_with)
        };
        is_plain && !variable.hidden && !is_covered
    }

    pub fn variable(&mut self, wanted: &Type) -> Option<Tree> {
        let fitting: Vec<usize> =
            (0..self.scope.len()).filter(|&i| self.scope[i].of.fits(wanted) && self.is_usable(i)).collect();
        if fitting.is_empty() {
            return None;
        }
        let index = *self.random.pick(&fitting);
        Some(word(self.scope[index].name.clone()))
    }

    /// A field of a variable, or a variable that must be called.
    fn part_of_variable(&mut self, wanted: &Type, depth: usize) -> Option<Tree> {
        let mut found = Vec::new();
        for i in (0..self.scope.len()).filter(|&i| self.is_usable(i)) {
            match &self.scope[i].of {
                Type::Set(fields) => {
                    found.extend(
                        fields.iter().filter(|(_, of)| of.fits(wanted)).map(|(name, _)| (i, Some(name.clone()))),
                    );
                }
                Type::Function(_, to) if to.fits(wanted) => found.push((i, None)),
                _ => {}
            }
        }
        if found.is_empty() {
            return None;
        }
        let (index, field) = self.random.pick(&found).clone();
        let base = word(self.scope[index].name.clone());
        if let Some(field) = field {
            return Some(select(base, &field));
        }
        let Type::Function(from, _) = self.scope[index].of.clone() else { unreachable!() };
        Some(call(base, [self.make(&from, depth)]))
    }

    fn within<T>(&mut self, variables: Vec<(String, Type)>, make: impl FnOnce(&mut Self) -> T) -> T {
        let start = self.scope.len();
        let new = variables.into_iter().map(|(name, of)| Variable { name, of, hidden: false, from_with: false });
        self.scope.extend(new);
        let made = make(self);
        self.scope.truncate(start);
        made
    }

    // Any part.

    pub fn make(&mut self, wanted: &Type, depth: usize) -> Tree {
        self.budget = self.budget.saturating_sub(1);
        if self.wild > 0 && self.random.below(1000) < self.wild {
            return self.wrong(depth);
        }
        if depth == 0 || self.budget == 0 {
            return self.small(wanted);
        }
        if self.random.percent(self.variables)
            && let Some(variable) = self.variable(wanted)
        {
            return variable;
        }
        let depth = depth - 1;
        match self.random.below(100) {
            0..=44 => self.typed(wanted, depth),
            45..=56 => self.by_builtin(wanted, depth),
            57..=66 => self.part_of_variable(wanted, depth).unwrap_or_else(|| self.let_in(wanted, depth)),
            67..=76 => self.let_in(wanted, depth),
            77..=79 => self.with(wanted, depth),
            80..=82 => {
                let condition = self.make(&Type::Bool, depth);
                Tree::If(Box::new([condition, self.make(wanted, depth), self.make(wanted, depth)]))
            }
            83 => {
                let condition = if self.random.percent(80) { word("true") } else { self.make(&Type::Bool, depth) };
                Tree::Assert(Box::new(condition), Box::new(self.make(wanted, depth)))
            }
            84..=89 => self.applied(wanted, depth),
            90..=94 => self.selected(wanted, depth),
            _ => self.wrapped(wanted, depth),
        }
    }

    pub fn small(&mut self, wanted: &Type) -> Tree {
        if self.random.percent(70)
            && let Some(variable) = self.variable(wanted)
        {
            return variable;
        }
        match wanted {
            Type::Any | Type::Var(_) => {
                let of = self.some_type(0);
                if of == Type::Any { word("null") } else { self.small(&of) }
            }
            Type::Null => word("null"),
            Type::Int => word(*self.random.pick(&INTS)),
            Type::Float => word(*self.random.pick(&FLOATS)),
            Type::Number => self.small(&Type::Int),
            Type::Bool => word(*self.random.pick(&["true", "false"])),
            Type::Text | Type::Textual => text(*self.random.pick(&TEXTS)),
            Type::Path => word(*self.random.pick(&PATHS)),
            Type::List(_) => Tree::List(vec![]),
            Type::Attrs(_) => set(vec![]),
            Type::Set(fields) => {
                let fields = fields.clone();
                set(fields.iter().map(|(name, of)| bind(name, self.small(of))).collect())
            }
            Type::Function(_, to) => {
                let to = to.clone();
                function("_", self.small(&to))
            }
            Type::Derivation => self.small_derivation(),
        }
    }

    fn small_derivation(&mut self) -> Tree {
        let name = *self.random.pick(&["drv", "x-1.0", "a"]);
        let bindings = [("name", name), ("system", "x"), ("builder", "/b")];
        call(word("derivation"), [set(bindings.into_iter().map(|(name, value)| bind(name, text(value))).collect())])
    }

    /// A part that fails, or has another type.
    fn wrong(&mut self, depth: usize) -> Tree {
        let depth = depth.min(3).saturating_sub(1);
        let of = self.some_type(1);
        match self.random.below(16) {
            0..=4 => self.make(&of, depth),
            5 | 6 => call(word("throw"), [self.make(&Type::Text, depth)]),
            7 => call(word("abort"), [text(*self.random.pick(&TEXTS))]),
            8 => Tree::Assert(Box::new(word("false")), Box::new(self.small(&of))),
            9 => {
                let name = self.some_name();
                select(self.make(&attrs(Type::Any), depth), &name)
            }
            10 => binary(self.any_operator(), self.make(&of, depth), self.small(&Type::Any)),
            11 => word("(let x = x; in x)"),
            12 => {
                let name = self.variable_name();
                let args = self.random.below(3);
                let args: Vec<Tree> = (0..args).map(|_| self.make(&Type::Any, depth)).collect();
                call(self.small(&Type::Any), args.into_iter().chain([word("null"), set(vec![bind(&name, word("1"))])]))
            }
            13 => {
                let signature = &self.signatures[self.random.below(self.signatures.len())];
                let count = self.random.below(signature.args.len() + 1) + 1;
                let args: Vec<Tree> = (0..count).map(|_| self.make(&Type::Any, depth)).collect();
                call(builtin(signature.name), args)
            }
            14 => word("(1 / 0)"),
            _ => word("(removeAttrs builtins [ \"currentTime\" \"builtins\" ])"),
        }
    }

    fn any_operator(&mut self) -> &'static str {
        self.random.pick(&["+", "-", "*", "/", "<", "<=", ">", ">=", "==", "!=", "++", "//", "&&", "||", "->"])
    }

    // Forms that give any type.

    fn let_in(&mut self, wanted: &Type, depth: usize) -> Tree {
        let mut names = Vec::new();
        for name in self.some_names(4) {
            if !ODD_NAMES.contains(&&*name) {
                names.push((name, self.some_type(2)));
            }
        }
        let start = self.scope.len();
        let bindings = self.recursive_bindings(names, depth);
        let body = self.make(wanted, depth);
        self.scope.truncate(start);
        if self.random.percent(3) {
            let mut bindings = bindings;
            bindings.push(bind("body", body));
            return word(format!("(let {})", to_text(&set(bindings), None)));
        }
        Tree::Let(bindings, Box::new(body))
    }

    /// The names stay in the scope.
    fn recursive_bindings(&mut self, names: Vec<(String, Type)>, depth: usize) -> Vec<Binding> {
        let start = self.scope.len();
        let mut bindings = Vec::new();
        for (name, of) in &names {
            let is_outside = self.random.percent(6) && !self.scope[start..].iter().any(|other| other.name == *name);
            if is_outside && self.outer_name(start, name, of) {
                bindings.push(Binding::Inherit(vec![name.clone()]));
            }
        }
        let taken: Vec<String> = bindings
            .iter()
            .flat_map(|binding| match binding {
                Binding::Inherit(names) => names.clone(),
                _ => vec![],
            })
            .collect();
        for (name, of) in &names {
            self.scope.push(Variable { name: name.clone(), of: of.clone(), hidden: false, from_with: false });
        }
        for (i, (name, of)) in names.iter().enumerate().filter(|(_, (name, _))| !taken.contains(name)) {
            // A value may need a later one. A function may not, because a call of it could come back.
            for j in i..names.len() {
                let is_same = i == j && !self.random.percent(2);
                let of_other = &names[j].1;
                self.scope[start + j].hidden = is_same || of.has_function() || of_other.has_function();
            }
            let binding = self.binding(name, of, depth);
            bindings.push(binding);
            for j in i..names.len() {
                self.scope[start + j].hidden = false;
            }
        }
        self.shuffle(&mut bindings);
        bindings
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.random.below(i + 1));
        }
    }

    /// Whether the variable `name` before `end` has this type.
    fn outer_name(&self, end: usize, name: &str, of: &Type) -> bool {
        (0..end).any(|i| self.scope[i].name == name && self.scope[i].of.fits(of) && self.is_usable(i))
    }

    fn binding(&mut self, name: &str, of: &Type, depth: usize) -> Binding {
        match (self.random.below(20), of) {
            (0, _) => {
                let from = Type::Set(Rc::new(vec![(name.to_string(), of.clone())]));
                Binding::InheritFrom(self.make(&from, depth), vec![name.to_string()])
            }
            (1, Type::Set(fields)) if !fields.is_empty() => {
                let index = self.random.below(fields.len());
                let (inner, of) = fields[index].clone();
                if fields.len() == 1 {
                    return Binding::Value(vec![plain(name), plain(&inner)], self.make(&of, depth));
                }
                bind(name, self.make(&Type::Set(fields.clone()), depth))
            }
            _ => bind(name, self.make(of, depth)),
        }
    }

    fn with(&mut self, wanted: &Type, depth: usize) -> Tree {
        if self.random.percent(15) {
            return Tree::With(Box::new(word("builtins")), Box::new(self.make(wanted, depth)));
        }
        let names = self.some_fields(1);
        let from = self.make(&names, depth);
        let Type::Set(fields) = names else { unreachable!() };
        let start = self.scope.len();
        for (name, of) in fields.iter() {
            self.scope.push(Variable { name: name.clone(), of: of.clone(), hidden: false, from_with: true });
        }
        let body = self.make(wanted, depth);
        self.scope.truncate(start);
        Tree::With(Box::new(from), Box::new(body))
    }

    /// The call of a function that is made for it.
    fn applied(&mut self, wanted: &Type, depth: usize) -> Tree {
        let from = self.some_type(2);
        let made = self.function(&from, wanted, depth);
        let argument = self.make(&from, depth);
        match self.random.below(8) {
            0 => {
                // `self` is the set.
                let functor = set(vec![bind("__functor", function("self", made)), bind("a", word("1"))]);
                call(functor, [argument])
            }
            1 => {
                let second = self.some_type(1);
                let inner = function("_y", made);
                call(inner, [self.make(&second, depth), argument])
            }
            2 => {
                let twice = function("f", function("v", call(word("f"), [word("v")])));
                call(twice, [made, argument])
            }
            _ => call(made, [argument]),
        }
    }

    fn selected(&mut self, wanted: &Type, depth: usize) -> Tree {
        let name = self.some_name();
        let of = Type::Set(Rc::new(vec![(name.clone(), wanted.clone())]));
        let from = if self.random.percent(85) { of.clone() } else { attrs(Type::Any) };
        let from_is_sure = from == of;
        let default =
            if from_is_sure && self.random.percent(70) { None } else { Some(Box::new(self.make(wanted, depth))) };
        let from = Box::new(self.make(&from, depth));
        let name = if self.random.percent(20) { Name::Value(self.name_text(&name, depth)) } else { plain(&name) };
        Tree::Select(from, vec![name], default)
    }

    /// An expression that gives a name.
    fn name_text(&mut self, name: &str, depth: usize) -> Tree {
        let known = text(name);
        match self.random.below(6) {
            0 if name.is_ascii() && !name.is_empty() => {
                let (first, rest) = name.split_at(1);
                binary("+", text(first), text(rest))
            }
            1 => Tree::Text(vec![Part::Raw(String::new()), Part::Value(known)]),
            2 => Tree::Let(vec![bind("n", known)], Box::new(word("n"))),
            3 => {
                let of = self.some_type(1);
                call(builtin("seq"), [self.make(&of, depth.min(1)), known])
            }
            _ => known,
        }
    }

    fn wrapped(&mut self, wanted: &Type, depth: usize) -> Tree {
        let value = self.make(wanted, depth);
        let of = self.some_type(1);
        match self.random.below(15) {
            0 | 1 => select(call(builtin("tryEval"), [value]), "value"),
            2 => call(builtin("seq"), [self.make(&of, depth), value]),
            3 => call(builtin("deepSeq"), [self.make(&of, depth), value]),
            4 | 5 => {
                self.traces += 1;
                let mark =
                    if self.random.percent(80) { text(format!("t{}", self.traces)) } else { self.make(&of, depth) };
                call(builtin("trace"), [mark, value])
            }
            6 => call(builtin("addErrorContext"), [text("context"), value]),
            7 => call(builtin("head"), [Tree::List(vec![value, self.make(&of, depth)])]),
            8 => {
                let items = vec![self.make(&of, depth), value];
                call(builtin("elemAt"), [Tree::List(items), word("1")])
            }
            9 => {
                let id = function("x", word("x"));
                call(builtin("foldl'"), [function("a", function("f", word("f a"))), value, Tree::List(vec![id])])
            }
            10 => self.fixed_point(wanted, value),
            11 => self.with_hidden_function(value, depth),
            12 => {
                let fields = vec![bind("a", value), bind("b", self.make(&of, depth))];
                let from = Tree::Set { rec: true, bindings: fields };
                select(from, "a")
            }
            13 => call(builtin("getAttr"), [text("k"), set(vec![bind("k", value)])]),
            _ => Tree::With(Box::new(set(vec![bind("w", value)])), Box::new(word("w"))),
        }
    }

    /// `value` where a name that the parser uses has another meaning.
    fn with_hidden_function(&mut self, value: Tree, depth: usize) -> Tree {
        let name = *self.random.pick(&HIDDEN_FUNCTIONS);
        let function = match name {
            "__nixPath" => word(*self.random.pick(&SEARCH_PATHS)),
            "__findFile" => self.function(&Type::Any, &arrow(Type::Text, Type::Path), depth.min(1)),
            "__lessThan" => self.function(&Type::Number, &arrow(Type::Number, Type::Bool), depth.min(1)),
            _ => self.function(&Type::Number, &arrow(Type::Number, Type::Number), depth.min(1)),
        };
        if self.random.percent(70) {
            Tree::Let(vec![bind(name, function)], Box::new(value))
        } else {
            Tree::With(Box::new(set(vec![bind(name, function)])), Box::new(value))
        }
    }

    /// `value` from a set that knows itself.
    fn fixed_point(&mut self, wanted: &Type, value: Tree) -> Tree {
        let fix = "(f: let x = f x; in x)";
        let extended =
            "(let fix = f: let x = f x; in x; extends = o: f: self: let s = f self; in s // o self s; in fix)";
        let base = function("self", set(vec![bind("v", value), bind("w", word("self.v")), bind("n", word("1"))]));
        if self.random.percent(50) || wanted.has_function() {
            return select(call(word(fix), [base]), "w");
        }
        let over = word("(self: super: { n = super.n + 1; w = super.v; u = self.n; })");
        let extends =
            extended.replace("in fix)", "in g: fix (extends (self: super: { n = super.n + 1; w = super.v; }) g))");
        if self.random.percent(50) {
            return select(call(word(extends), [base]), "w");
        }
        let layered = "(o: f: let s = f (s // o s s); in s // o s s)";
        select(call(word(layered), [over, base]), "w")
    }

    fn by_builtin(&mut self, wanted: &Type, depth: usize) -> Tree {
        let mut found = Vec::new();
        for (i, signature) in self.signatures.iter().enumerate() {
            let mut bound = Vec::new();
            let is_failure = matches!(signature.name, "throw" | "abort");
            if signature.result.bind(wanted, &mut bound) && !is_failure {
                found.push((i, bound));
            }
        }
        if found.is_empty() {
            return self.typed(wanted, depth);
        }
        let (index, mut bound) = self.random.pick(&found).clone();
        let signature = &self.signatures[index];
        for name in ['a', 'b'] {
            if !bound.iter().any(|(other, _)| *other == name) {
                bound.push((name, self.some_type(1)));
            }
        }
        let args: Vec<Tree> = signature.args.iter().map(|of| self.make(&of.with(&bound), depth)).collect();
        call(self.builtin(signature.name), args)
    }

    fn builtin(&mut self, name: &str) -> Tree {
        const GLOBAL: [&str; 8] = ["map", "removeAttrs", "toString", "throw", "abort", "baseNameOf", "dirOf", "isNull"];
        let is_covered = self.scope.iter().any(|variable| variable.name == name);
        match self.random.below(10) {
            0 | 1 if GLOBAL.contains(&name) && !is_covered => word(name),
            0 if !GLOBAL.contains(&name) && !matches!(name, "placeholder") => word(format!("__{name}")),
            1 => word(format!("(with builtins; {name})")),
            _ => builtin(name),
        }
    }

    // Forms for one type.

    fn typed(&mut self, wanted: &Type, depth: usize) -> Tree {
        match wanted {
            Type::Any | Type::Var(_) => self.anything(depth),
            Type::Null => word("null"),
            Type::Int => self.int(depth),
            Type::Float => self.float(depth),
            Type::Number => {
                let of = if self.random.percent(60) { Type::Int } else { Type::Float };
                self.make(&of, depth)
            }
            Type::Bool => self.bool(depth),
            Type::Text => self.text(depth),
            Type::Textual => {
                let of = self.random.pick(&[Type::Text, Type::Text, Type::Text, Type::Path, Type::Derivation]).clone();
                self.make(&of, depth)
            }
            Type::Path => self.path(depth),
            Type::List(of) => self.list(&of.clone(), depth),
            Type::Set(fields) => self.set(&fields.clone(), depth),
            Type::Attrs(of) => self.attrs(&of.clone(), depth),
            Type::Function(from, to) => {
                let (from, to) = (from.clone(), to.clone());
                self.function(&from, &to, depth)
            }
            Type::Derivation => self.derivation(depth),
        }
    }

    fn anything(&mut self, depth: usize) -> Tree {
        let path = *self.random.pick(&NIX_FILES);
        match self.random.below(28) {
            0 => word("(let v = { self = v; n = 1; }; in v)"),
            1 => word("(let v = [ v 1 ]; in v)"),
            2 => word("(rec { a = { b = a; f = x: x; }; c = a; })"),
            3 if self.random.percent(50) => call(word("import"), [word(path)]),
            4 => {
                let names = set(vec![bind("x", self.make(&Type::Any, depth)), bind("import", word("null"))]);
                call(builtin("scopedImport"), [names, word(path)])
            }
            5 => call(builtin("fromJSON"), [text(*self.random.pick(&JSONS))]),
            6 => call(builtin("fromTOML"), [text(*self.random.pick(&TOMLS))]),
            7 => call(builtin("fromJSON"), [call(builtin("toJSON"), [self.make(&Type::Any, depth)])]),
            8 => call(builtin("match"), [text(*self.random.pick(&REGEXES)), self.make(&Type::Text, depth)]),
            9 => call(builtin("split"), [text(*self.random.pick(&REGEXES)), self.make(&Type::Text, depth)]),
            10 => call(builtin("tryEval"), [self.make(&Type::Any, depth)]),
            11 => call(builtin("readDir"), [word(*self.random.pick(&PATHS))]),
            12 => call(builtin("unsafeGetAttrPos"), [text("a"), self.make(&attrs(Type::Any), depth)]),
            13 => self.shared(depth),
            14 => self.closure(depth),
            15 => {
                // The names of a `with` that has more than the generator knows.
                Tree::With(Box::new(self.make(&attrs(Type::Any), depth)), Box::new(self.make(&Type::Any, depth)))
            }
            16 => word(*self.random.pick(&RARE)),
            17 => call(builtin("parseFlakeRef"), [text(*self.random.pick(&FLAKE_REFS))]),
            18 => {
                let parsed = call(builtin("parseFlakeRef"), [text(*self.random.pick(&FLAKE_REFS))]);
                call(builtin("flakeRefToString"), [parsed])
            }
            _ => {
                let of = self.some_type(2);
                let of = if of == Type::Any { list(Type::Any) } else { of };
                self.make(&of, depth)
            }
        }
    }

    /// The same value at two places: the printer and `==` see it.
    fn shared(&mut self, depth: usize) -> Tree {
        let of = self.some_type(2);
        let value = self.make(&of, depth);
        let both = match self.random.below(5) {
            0 => word("[ v v ]"),
            1 => word("{ a = v; b = v; }"),
            2 => word("[ [ v ] { inherit v; } v ]"),
            3 => word("[ (v == v) ([ v ] == [ v ]) ({ inherit v; } == { inherit v; }) ]"),
            _ => word("(let w = v; z = v; in [ ([ w ] == [ z ]) ([ w ] == [ v ]) (w == v) ])"),
        };
        Tree::Let(vec![bind("v", value)], Box::new(both))
    }

    fn closure(&mut self, depth: usize) -> Tree {
        let key = if self.random.percent(70) { Type::Int } else { Type::Text };
        let item = fields(&[("key", key.clone())]);
        let next = match key {
            Type::Int => {
                word("(x: if x.key > 20 || x.key < 0 then [ ] else [ { key = x.key * 2 + 1; } { key = 3; v = 1; } ])")
            }
            _ => self.function(&item, &list(item.clone()), depth.min(1)),
        };
        let next = if key == Type::Int {
            next
        } else {
            function(
                "x",
                Tree::If(Box::new([
                    word("builtins.stringLength x.key > 6"),
                    Tree::List(vec![]),
                    call(next, [word("x")]),
                ])),
            )
        };
        let start = self.make(&list(item), depth);
        let next = if key == Type::Int {
            next
        } else {
            let _ = next;
            word("(x: if builtins.stringLength x.key > 6 then [ ] else [ { key = x.key + \"b\"; } ])")
        };
        call(builtin("genericClosure"), [set(vec![bind("startSet", start), bind("operator", next)])])
    }

    fn int(&mut self, depth: usize) -> Tree {
        match self.random.below(12) {
            0..=2 => word(*self.random.pick(&INTS)),
            3..=6 => {
                let operator = *self.random.pick(&["+", "-", "*", "/", "+", "-"]);
                let left = self.make(&Type::Int, depth);
                binary(operator, left, self.make(&Type::Int, depth))
            }
            7 => Tree::Unary("-", Box::new(self.make(&Type::Int, depth))),
            8 => {
                let start = self.random.below(30);
                let step = self.make(&Type::Int, depth.min(1));
                let recursion = "(let go = n: a: if n == 0 then a else go (n - 1)";
                call(word(format!("{recursion} (a + {}); in go {start})", simple_text(&step))), [word("0")])
            }
            9 => self.sum(depth),
            10 => call(builtin("length"), [self.make(&list(Type::Any), depth)]),
            _ => {
                let names = call(builtin("attrNames"), [self.make(&attrs(Type::Any), depth)]);
                call(builtin("length"), [names])
            }
        }
    }

    fn sum(&mut self, depth: usize) -> Tree {
        let add = self.function(&Type::Int, &arrow(Type::Int, Type::Int), depth);
        let start = self.make(&Type::Int, depth);
        call(builtin("foldl'"), [add, start, self.make(&list(Type::Int), depth)])
    }

    fn float(&mut self, depth: usize) -> Tree {
        match self.random.below(6) {
            0..=2 => word(*self.random.pick(&FLOATS)),
            3 => Tree::Unary("-", Box::new(self.make(&Type::Float, depth))),
            4 => {
                let operator = *self.random.pick(&["+", "-", "*", "/"]);
                binary(operator, self.make(&Type::Number, depth), self.make(&Type::Float, depth))
            }
            _ => {
                let operator = *self.random.pick(&["+", "-", "*", "/"]);
                binary(operator, self.make(&Type::Float, depth), self.make(&Type::Number, depth))
            }
        }
    }

    fn bool(&mut self, depth: usize) -> Tree {
        match self.random.below(16) {
            0 => word(*self.random.pick(&["true", "false"])),
            1..=5 => {
                let of = self.some_type(2);
                let left = self.make(&of, depth);
                let right = match self.random.below(4) {
                    0 => left.clone(),
                    1 => self.make(&Type::Any, depth),
                    _ => self.make(&of, depth),
                };
                binary(*self.random.pick(&["==", "==", "!="]), left, right)
            }
            6..=8 => {
                let of = self
                    .random
                    .pick(&[Type::Number, Type::Text, Type::Path, list(Type::Int), list(Type::Text)])
                    .clone();
                let operator = *self.random.pick(&["<", "<=", ">", ">="]);
                binary(operator, self.make(&of, depth), self.make(&of, depth))
            }
            9 | 10 => {
                let operator = *self.random.pick(&["&&", "||", "->"]);
                binary(operator, self.make(&Type::Bool, depth), self.make(&Type::Bool, depth))
            }
            11 => Tree::Unary("!", Box::new(self.make(&Type::Bool, depth))),
            12 | 13 => {
                let from = self.make(&attrs(Type::Any), depth);
                let count = 1 + self.random.below(2);
                let names = (0..count).map(|_| self.dynamic_name(depth)).collect();
                Tree::Has(Box::new(from), names)
            }
            14 => select(call(builtin("tryEval"), [self.make(&Type::Any, depth)]), "success"),
            _ => {
                let value = self.make(&Type::Any, depth);
                call(builtin("elem"), [value, self.make(&list(Type::Any), depth)])
            }
        }
    }

    fn dynamic_name(&mut self, depth: usize) -> Name {
        let name = self.some_name();
        if self.random.percent(15) { Name::Value(self.name_text(&name, depth)) } else { plain(&name) }
    }

    fn parts(&mut self, raw: &[&str], first: Option<&str>, depth: usize) -> Vec<Part> {
        let mut parts: Vec<Part> = first.map(|text| Part::Raw(text.to_string())).into_iter().collect();
        for _ in 0..1 + self.random.below(3) {
            if self.random.percent(55) {
                parts.push(Part::Value(self.make(&Type::Textual, depth)));
            } else {
                let text = *self.random.pick(raw);
                // A dollar sign would change what comes next.
                let text =
                    if text.ends_with('$') || text.ends_with('\'') { format!("{text} ") } else { text.to_string() };
                parts.push(Part::Raw(text));
            }
        }
        parts
    }

    fn text(&mut self, depth: usize) -> Tree {
        let of = self.some_type(1);
        match self.random.below(24) {
            0..=2 => text(*self.random.pick(&TEXTS)),
            3..=6 => Tree::Text(self.parts(&TEXTS, None, depth)),
            7 | 8 => {
                let lines = self.parts(&LINES, None, depth);
                Tree::Indented(lines)
            }
            9 | 10 => binary("+", self.make(&Type::Text, depth), self.make(&Type::Textual, depth)),
            11 => call(word("toString"), [self.make(&of, depth)]),
            12 => call(builtin("toJSON"), [self.make(&of, depth)]),
            13 => call(builtin("toXML"), [self.make(&of, depth)]),
            14 => {
                let set =
                    set(vec![bind("__toString", word("(self: self.v)")), bind("v", self.make(&Type::Text, depth))]);
                Tree::Text(vec![Part::Value(set)])
            }
            15 => {
                let from = set(vec![bind("outPath", self.make(&Type::Text, depth)), bind("b", self.make(&of, depth))]);
                Tree::Text(vec![Part::Value(from)])
            }
            16 => {
                let field = *self.random.pick(&["outPath", "drvPath", "name", "out"]);
                Tree::Text(vec![Part::Value(select(self.make(&Type::Derivation, depth), field))])
            }
            17 => {
                let name = text(*self.random.pick(&["a", "file.txt", "x-1"]));
                call(builtin("toFile"), [name, self.make(&Type::Text, depth)])
            }
            18 => {
                let kind = *self.random.pick(&["md5", "sha1", "sha256", "sha512"]);
                if self.random.percent(30) {
                    return call(builtin("hashFile"), [text(kind), word(*self.random.pick(&PATHS))]);
                }
                call(builtin("hashString"), [text(kind), self.make(&Type::Text, depth)])
            }
            19 => call(builtin("readFile"), [word(*self.random.pick(&PATHS))]),
            20 => {
                let to = *self.random.pick(&["base16", "nix32", "base64", "sri", "base32"]);
                let hash = text(*self.random.pick(&HASHES));
                let bindings =
                    vec![bind("hash", hash), bind("toHashFormat", text(to)), bind("hashAlgo", text("sha256"))];
                call(builtin("convertHash"), [set(bindings)])
            }
            21 => {
                let from = Tree::List(vec![text("a"), text(""), text("foo")]);
                let to = Tree::List(vec![self.make(&Type::Text, depth), text("-"), self.make(&Type::Text, depth)]);
                call(builtin("replaceStrings"), [from, to, self.make(&Type::Text, depth)])
            }
            22 => {
                let base = self.make(&Type::Text, depth);
                let context = call(builtin("getContext"), [self.make(&Type::Text, depth)]);
                call(builtin("appendContext"), [base, context])
            }
            _ => call(
                builtin("substring"),
                [
                    word(*self.random.pick(&["0", "1", "2", "100", "(-1)"])),
                    word(*self.random.pick(&["0", "1", "3", "(-1)", "9223372036854775807"])),
                    self.make(&Type::Textual, depth),
                ],
            ),
        }
    }

    fn path(&mut self, depth: usize) -> Tree {
        match self.random.below(10) {
            0..=2 => word(*self.random.pick(&PATHS)),
            3 | 4 => {
                let more = *self.random.pick(&["/x", "", "/../y", "z", "/.", "//w"]);
                binary("+", self.make(&Type::Path, depth), text(more))
            }
            5 => {
                let inner = text(*self.random.pick(&["a", "b.txt", "x/y", "..", ""]));
                Tree::Path(vec![Part::Raw("./dir/".to_string()), Part::Value(inner)])
            }
            6 => call(builtin("dirOf"), [self.make(&Type::Path, depth)]),
            7 => {
                let (paths, name) = (*self.random.pick(&SEARCH_PATHS), *self.random.pick(&SEARCHED));
                word(format!("(let __nixPath = {paths}; in <{name}>)"))
            }
            8 => {
                let paths = word(*self.random.pick(&SEARCH_PATHS));
                call(builtin("findFile"), [paths, text(*self.random.pick(&SEARCHED))])
            }
            _ => {
                let filter = self.function(&Type::Text, &arrow(Type::Text, Type::Bool), depth.min(1));
                let path = word(*self.random.pick(&["./dir", "./a.txt", "./dir/b.txt"]));
                match self.random.below(3) {
                    0 => call(builtin("filterSource"), [filter, path]),
                    1 => call(
                        builtin("path"),
                        [set(vec![bind("path", path), bind("name", text("n")), bind("filter", filter)])],
                    ),
                    _ => call(builtin("path"), [set(vec![bind("path", path), bind("recursive", word("false"))])]),
                }
            }
        }
    }

    fn list(&mut self, of: &Type, depth: usize) -> Tree {
        match self.random.below(14) {
            0..=5 => {
                let count = *self.random.pick(&[0, 1, 1, 2, 2, 2, 3, 3, 4, 9]);
                Tree::List((0..count).map(|_| self.make(of, depth)).collect())
            }
            6 | 7 => {
                let left = self.make(&list(of.clone()), depth);
                binary("++", left, self.make(&list(of.clone()), depth))
            }
            8 | 9 => {
                let make = self.function(&Type::Int, of, depth);
                let count = *self.random.pick(&["0", "1", "2", "3", "5", "20"]);
                call(builtin("genList"), [make, word(count)])
            }
            10 | 11 => {
                let from = self.some_type(1);
                let make = self.function(&from, of, depth);
                call(word("map"), [make, self.make(&list(from), depth)])
            }
            12 => {
                let compare = match of {
                    Type::Int | Type::Float | Type::Number | Type::Text | Type::Path => word(*self.random.pick(&[
                        "builtins.lessThan",
                        "(a: b: a > b)",
                        "(a: b: a <= b)",
                        "(a: b: true)",
                    ])),
                    _ => self.function(of, &arrow(of.clone(), Type::Bool), depth),
                };
                call(builtin("sort"), [compare, self.make(&list(of.clone()), depth)])
            }
            _ => {
                let test = self.function(of, &Type::Bool, depth);
                let parts = call(builtin("partition"), [test, self.make(&list(of.clone()), depth)]);
                select(parts, *self.random.pick(&["right", "wrong"]))
            }
        }
    }

    fn set(&mut self, fields: &Rc<Vec<(String, Type)>>, depth: usize) -> Tree {
        match self.random.below(20) {
            0..=8 => self.literal(fields, depth),
            9..=11 => {
                let mut fields = (**fields).clone();
                let extra = self.some_names(3).into_iter().map(|name| (name, self.some_type(1))).collect::<Vec<_>>();
                fields.extend(
                    extra
                        .into_iter()
                        .filter(|(name, _)| !fields.iter().any(|(other, _)| other == name))
                        .collect::<Vec<_>>(),
                );
                let start = self.scope.len();
                let bindings = self.recursive_bindings(fields, depth);
                self.scope.truncate(start);
                Tree::Set { rec: true, bindings }
            }
            12..=15 => {
                let cut = self.random.below(fields.len() + 1);
                let left = Type::Set(Rc::new(fields[..cut].to_vec()));
                let right = Type::Set(Rc::new(fields[cut..].to_vec()));
                // A left side may have names of the right side, too.
                let left = if self.random.percent(30) { Type::Set(fields.clone()) } else { left };
                let left = self.make(&left, depth);
                binary("//", left, self.make(&right, depth))
            }
            16 => {
                let items = fields
                    .iter()
                    .map(|(name, of)| set(vec![bind("name", text(name)), bind("value", self.make(of, depth))]));
                let items = Tree::List(items.collect());
                call(builtin("listToAttrs"), [items])
            }
            17 => {
                let big = self.big_set(&Type::Int);
                binary("//", big, self.literal(fields, depth))
            }
            18 => {
                let from = self.literal(fields, depth);
                let map = *self.random.pick(&["(_: x: x)", "(n: v: v)", "(n: v: builtins.seq n v)"]);
                call(builtin("mapAttrs"), [word(map), from])
            }
            _ => {
                let from = self.literal(fields, depth);
                let names = self.literal(fields, depth.min(1));
                call(builtin("intersectAttrs"), [names, from])
            }
        }
    }

    fn literal(&mut self, fields: &[(String, Type)], depth: usize) -> Tree {
        let mut bindings = Vec::new();
        for (name, of) in fields {
            let is_plain = !ODD_NAMES.contains(&&**name);
            if is_plain && self.random.percent(10) && self.outer_name(self.scope.len(), name, of) {
                bindings.push(Binding::Inherit(vec![name.clone()]));
                continue;
            }
            if self.random.percent(8) {
                let name = self.name_text(name, depth);
                bindings.push(Binding::Value(vec![Name::Value(name)], self.make(of, depth)));
                continue;
            }
            if let Type::Set(inner) = of
                && !inner.is_empty()
                && self.random.percent(30)
            {
                // `a.b = 1; a.c = 2;`
                for (field, of) in inner.iter() {
                    bindings.push(Binding::Value(vec![plain(name), plain(field)], self.make(of, depth)));
                }
                continue;
            }
            bindings.push(self.binding(name, of, depth));
        }
        if self.random.percent(3) {
            bindings.push(Binding::Value(vec![Name::Value(word("null"))], self.make(&Type::Any, depth)));
        }
        self.shuffle(&mut bindings);
        set(bindings)
    }

    /// A set with so many names that `//` makes a layer.
    fn big_set(&mut self, of: &Type) -> Tree {
        let count = *self.random.pick(&["200", "257", "300", "600"]);
        let value = self.function(&Type::Int, of, 1);
        let prefix = *self.random.pick(&["n", "a", "b"]);
        let make = format!(
            "(value: builtins.listToAttrs (builtins.genList (i: {{ name = \"{prefix}${{toString i}}\"; value = value i; }}) {count}))"
        );
        call(word(make), [value])
    }

    fn attrs(&mut self, of: &Type, depth: usize) -> Tree {
        match self.random.below(20) {
            0..=8 => {
                let names = self.some_names(5);
                let fields: Vec<(String, Type)> = names.into_iter().map(|name| (name, of.clone())).collect();
                self.set(&Rc::new(fields), depth)
            }
            9..=11 => {
                let left = self.make(&attrs(of.clone()), depth);
                binary("//", left, self.make(&attrs(of.clone()), depth))
            }
            12 | 13 => {
                let from = self.some_type(1);
                let map = self.function(&Type::Text, &arrow(from.clone(), of.clone()), depth);
                call(builtin("mapAttrs"), [map, self.make(&attrs(from), depth)])
            }
            14 => {
                let names = self.some_names(4).into_iter().map(|name| text(&*name)).collect();
                let from = self.make(&attrs(of.clone()), depth);
                call(word("removeAttrs"), [from, Tree::List(names)])
            }
            15 | 16 => {
                let mut big = self.big_set(of);
                for _ in 0..self.random.below(3) {
                    let other =
                        if self.random.percent(50) { self.big_set(of) } else { self.make(&attrs(of.clone()), depth) };
                    big = if self.random.percent(50) { binary("//", big, other) } else { binary("//", other, big) };
                }
                self.view_of_big(big, of, depth)
            }
            17 => {
                let map = self.function(&Type::Text, &arrow(list(Type::Any), of.clone()), depth);
                let sets = self.make(&list(attrs(Type::Any)), depth);
                call(builtin("zipAttrsWith"), [map, sets])
            }
            _ => {
                let item = fields(&[("name", Type::Text), ("value", of.clone())]);
                call(builtin("listToAttrs"), [self.make(&list(item), depth)])
            }
        }
    }

    /// Most programs should not print all names of a large set.
    fn view_of_big(&mut self, big: Tree, of: &Type, depth: usize) -> Tree {
        let view = match self.random.below(8) {
            0 => return big,
            1 => "(s: builtins.intersectAttrs { n1 = 1; a5 = 1; b7 = 1; x = 1; a = 1; } s)",
            2 => "(s: removeAttrs s (builtins.filter (n: builtins.stringLength n > 2) (builtins.attrNames s)))",
            3 => "(s: { ${if s ? n3 then \"n3\" else null} = s.n3; ${if s ? a then \"a\" else null} = s.a; })",
            4 => {
                "(s: builtins.listToAttrs (map (name: { inherit name; value = s.${name}; }) (builtins.filter (n: s ? ${n}) [ \"a\" \"n1\" \"n299\" \"x\" ])))"
            }
            5 => "(s: builtins.intersectAttrs { n1 = 1; a5 = 1; b = 1; } (builtins.mapAttrs (n: v: v) s))",
            6 => {
                "(s: let t = s // { inherit (s // { zz = 1; }) zz; }; in builtins.intersectAttrs { n2 = 1; b9 = 1; c = 1; } (removeAttrs t [ \"zz\" ]))"
            }
            _ => {
                let map = self.function(&Type::Text, &arrow(of.clone(), of.clone()), depth);
                let view = "(f: s: builtins.intersectAttrs { n9 = 1; b1 = 1; y = 1; z = 1; } (builtins.mapAttrs f s))";
                return call(word(view), [map, big]);
            }
        };
        call(word(view), [big])
    }

    pub fn function(&mut self, from: &Type, to: &Type, depth: usize) -> Tree {
        if let Type::Set(fields) = from
            && self.random.percent(70)
        {
            return self.pattern(&fields.clone(), to, depth);
        }
        if self.random.percent(8)
            && let Some(partial) = self.partial(from, to, depth)
        {
            return partial;
        }
        let name = self.variable_name();
        let body = self.within(vec![(name.clone(), from.clone())], |this| this.make(to, depth));
        function(&name, body)
    }

    /// A builtin that has all its arguments but the last one.
    fn partial(&mut self, from: &Type, to: &Type, depth: usize) -> Option<Tree> {
        let signatures = self.signatures;
        let fitting: Vec<&Signature> = signatures
            .iter()
            .filter(|signature| signature.result == *to && signature.args.last().is_some_and(|last| from.fits(last)))
            .collect();
        if fitting.is_empty() {
            return None;
        }
        let signature = *self.random.pick(&fitting);
        let count = signature.args.len() - 1;
        let args: Vec<Tree> = signature.args[..count].iter().map(|of| self.make(&of.with(&[]), depth)).collect();
        Some(if args.is_empty() { builtin(signature.name) } else { call(builtin(signature.name), args) })
    }

    fn pattern(&mut self, fields: &[(String, Type)], to: &Type, depth: usize) -> Tree {
        let is_plain = |name: &String| !ODD_NAMES.contains(&&**name);
        let mut taken: Vec<(String, Type)> = fields.iter().filter(|(name, _)| is_plain(name)).cloned().collect();
        let mut open = taken.len() < fields.len() || self.random.percent(50);
        if self.random.percent(30) && !taken.is_empty() {
            taken.remove(self.random.below(taken.len()));
            open = true;
        }
        // Names that the argument surely does not have.
        let known = taken.len();
        for name in self.some_names(2) {
            let is_new = is_plain(&name) && !fields.iter().any(|(other, _)| *other == name);
            if is_new {
                taken.push((name, self.some_type(1)));
            }
        }
        let start = self.scope.len();
        let all = if self.random.percent(35) {
            Some((format!("args{}", self.random.below(3)), self.random.percent(50)))
        } else {
            None
        };
        if let Some((name, _)) = &all {
            let of = Type::Set(Rc::new(fields.to_vec()));
            self.scope.push(Variable { name: name.clone(), of, hidden: false, from_with: false });
        }
        let first = self.scope.len();
        for (name, of) in &taken {
            self.scope.push(Variable { name: name.clone(), of: of.clone(), hidden: false, from_with: false });
        }
        let mut names = Vec::new();
        for (i, (name, of)) in taken.iter().enumerate() {
            let default = if i >= known || self.random.percent(15) {
                for j in i..taken.len() {
                    self.scope[first + j].hidden = i == j || of.has_function() || taken[j].1.has_function();
                }
                let default = self.make(of, depth.min(2));
                (i..taken.len()).for_each(|j| self.scope[first + j].hidden = false);
                Some(default)
            } else {
                None
            };
            names.push((name.clone(), default));
        }
        self.shuffle(&mut names);
        let body = self.make(to, depth);
        self.scope.truncate(start);
        Tree::Function(Param::Pattern { all, names, open }, Box::new(body))
    }

    fn derivation(&mut self, depth: usize) -> Tree {
        let mut bindings = vec![
            bind("name", text(*self.random.pick(&["drv", "x-1.0", "foo", "a.b"]))),
            bind("system", text(*self.random.pick(&["x86_64-linux", "x"]))),
            bind("builder", self.make(&Type::Textual, depth)),
        ];
        if self.random.percent(40) {
            bindings.push(bind("args", self.make(&list(Type::Textual), depth)));
        }
        if self.random.percent(30) {
            let outputs =
                *self.random.pick(&["[ \"out\" ]", "[ \"out\" \"dev\" ]", "[ \"lib\" \"out\" ]", "[ \"bin\" ]"]);
            bindings.push(bind("outputs", word(outputs)));
        }
        if self.random.percent(20) {
            bindings.push(bind("outputHash", text(*self.random.pick(&HASHES))));
            bindings.push(bind("outputHashAlgo", text(*self.random.pick(&["sha256", "sha256", "md5"]))));
            bindings.push(bind("outputHashMode", text(*self.random.pick(&["flat", "recursive"]))));
        }
        if self.random.percent(15) {
            bindings.push(bind("__structuredAttrs", word("true")));
        }
        if self.random.percent(10) {
            bindings.push(bind("__ignoreNulls", word("true")));
            bindings.push(bind("nothing", word("null")));
        }
        for &(name, value) in &DERIVATION_OPTIONS {
            if self.random.percent(3) {
                bindings.push(bind(name, word(value)));
            }
        }
        for name in self.some_names(3) {
            let of = self
                .random
                .pick(&[Type::Textual, Type::Int, Type::Bool, list(Type::Textual), Type::Null, Type::Float])
                .clone();
            if !matches!(&*name, "name" | "") {
                bindings.push(bind(&name, self.make(&of, depth)));
            }
        }
        call(word(*self.random.pick(&["derivation", "derivation", "builtins.derivation"])), [set(bindings)])
    }
}

fn simple_text(tree: &Tree) -> String {
    format!("({})", to_text(tree, None))
}
