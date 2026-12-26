//! Programs that show what an operation evaluated: `let v0 = …; v1 = …; in builtins.seq (OPERATION) [ v0 v1 ]`, printed
//! without `--strict`.
//!
//! Each operator, builtin and form of the language comes equally often. An operand is nearly always a variable with a type that
//! fits, so that the end of the program can show it.

use std::rc::Rc;

use crate::data::*;
use crate::make::{Maker, Variable};
use crate::random::Random;
use crate::tree::*;
use crate::types::*;

const OPERATORS: [(&str, [&str; 3]); 20] = [
    ("==", ["a", "a", "bool"]),
    ("==", ["{ a }", "{ a }", "bool"]),
    ("==", ["[ a ]", "[ a ]", "bool"]),
    ("==", ["any", "any", "bool"]),
    ("!=", ["a", "a", "bool"]),
    ("<", ["[ num ]", "[ num ]", "bool"]),
    ("<=", ["str", "str", "bool"]),
    (">", ["num", "num", "bool"]),
    (">=", ["path", "path", "bool"]),
    ("+", ["textual", "textual", "str"]),
    ("+", ["num", "num", "num"]),
    ("+", ["path", "str", "path"]),
    ("-", ["num", "num", "num"]),
    ("*", ["num", "num", "num"]),
    ("/", ["num", "num", "num"]),
    ("++", ["[ a ]", "[ a ]", "[ a ]"]),
    ("//", ["{ a }", "{ a }", "{ a }"]),
    ("&&", ["bool", "bool", "bool"]),
    ("||", ["bool", "bool", "bool"]),
    ("->", ["bool", "bool", "bool"]),
];

/// Builtins that `types::PLAIN` does not have.
pub const MORE: &str = "
    tryEval : a -> { success = bool ; value = a ; }
    match : str -> str -> any
    split : str -> str -> [ any ]
    appendContext : str -> { any } -> str
    toFile : str -> str -> str
    path : { path = path ; name = str ; recursive = bool ; } -> path
    path : { path = path ; filter = ( str -> str -> bool ) ; } -> path
    filterSource : ( str -> str -> bool ) -> path -> path
    scopedImport : { any } -> path -> any
    import : path -> any
    readFile : path -> str
    readDir : path -> { str }
    hashString : str -> str -> str
    hashFile : str -> path -> str
    convertHash : { hash = str ; toHashFormat = str ; hashAlgo = str ; } -> str
    findFile : [ { prefix = str ; path = path ; } ] -> str -> path
    flakeRefToString : { type = str ; owner = str ; repo = str ; } -> str
    parseFlakeRef : str -> { any }
    derivation : { name = str ; system = str ; builder = textual ; args = [ textual ] ; } -> drv
    derivation : { name = str ; system = str ; builder = textual ; a = any ; b = [ any ] ; meta = { any } ; } -> drv
    derivationStrict : { name = str ; system = str ; builder = textual ; outputs = [ str ] ; c = any ; } -> { any }
    sort : ( a -> a -> bool ) -> [ num ] -> [ num ]
    fromJSON : str -> any
    fromTOML : str -> { any }
    foldl' : ( a -> b -> a ) -> a -> [ b ] -> a
    genList : ( int -> a ) -> int -> [ a ]
    replaceStrings : [ str ] -> [ textual ] -> str -> str
    listToAttrs : [ { name = str ; value = a ; b = any ; } ] -> { a }
    toJSON : { a } -> str
    toString : { __toString = ( any -> str ) ; a = any ; } -> str
    toString : { outPath = textual ; a = any ; } -> str
    toXML : [ a ] -> str
    deepSeq : [ a ] -> b -> b
    functionArgs : { __functor = ( any -> { any } -> any ) ; a = any ; } -> { bool }
";

/// The program with this number. The format is `l`, or `n` for JSON or `y` for XML without `--strict`.
pub fn program(seed: u64, number: u64, signatures: &[Signature]) -> (char, Tree) {
    let mut random = Random::new(seed ^ 0x57A7E, number);
    let format = *random.pick(&['l', 'l', 'l', 'l', 'l', 'l', 'l', 'l', 'n', 'y']);
    let wild = *random.pick(&[0, 0, 0, 0, 5, 30]);
    let budget = *random.pick(&[20, 40, 80]);
    let mut maker = Maker::new(random, signatures, budget, wild);
    maker.variables = *maker.random.pick(&[25, 60, 80]);
    let mut state = State { maker, inputs: Vec::new() };
    let tree = state.program();
    (format, tree)
}

struct State<'s> {
    maker: Maker<'s>,
    inputs: Vec<(String, Type, Tree)>,
}

impl State<'_> {
    fn program(&mut self) -> Tree {
        let (of, operation) = self.operation();
        let mut result = operation;
        let more = self.maker.random.below(10);
        if more == 0 {
            let (_, second) = self.operation();
            result = call(builtin("seq"), [second, result]);
        }
        let mut values: Vec<Tree> = self.inputs.iter().map(|(name, ..)| word(name.clone())).collect();
        let shown = |values: Vec<Tree>| Tree::List(values);
        let body = match self.maker.random.below(14) {
            0..=2 => call(builtin("seq"), [result, shown(values)]),
            3 | 4 => {
                values.push(word("r"));
                Tree::Let(vec![bind("r", result)], Box::new(call(builtin("seq"), [word("r"), shown(values)])))
            }
            5 => {
                values.push(word("r"));
                let caught = bind("r", call(builtin("tryEval"), [result]));
                Tree::Let(vec![caught], Box::new(call(builtin("seq"), [word("r"), shown(values)])))
            }
            6 => {
                let caught = call(builtin("tryEval"), [call(builtin("deepSeq"), [result, word("1")])]);
                call(builtin("seq"), [caught, shown(values)])
            }
            7 => {
                values.push(word("r"));
                Tree::Let(vec![bind("r", result)], Box::new(shown(values)))
            }
            8 if !values.is_empty() => {
                let value = self.maker.random.pick(&values).clone();
                values.push(word("r"));
                let body = call(builtin("trace"), [value.clone(), shown(values)]);
                let body = call(builtin("trace"), [value, call(builtin("seq"), [word("r"), body])]);
                Tree::Let(vec![bind("r", result)], Box::new(body))
            }
            9 | 10 => {
                // Whether two results are one object, or have parts that are one.
                let twice = match self.maker.random.below(3) {
                    0 => vec![bind("r", result.clone()), bind("s", result)],
                    1 => vec![bind("f", function("_", result)), bind("r", word("f 1")), bind("s", word("f 2"))],
                    _ => vec![bind("r", result), bind("s", word("r"))],
                };
                let equal = word("(builtins.tryEval ([ r ] == [ s ]))");
                values.insert(0, word("s"));
                values.insert(0, word("r"));
                let shown = shown(values);
                let body = match self.maker.random.below(3) {
                    0 => call(builtin("seq"), [equal, shown]),
                    1 => call(builtin("deepSeq"), [word("[ r s ]"), shown]),
                    _ => call(builtin("deepSeq"), [shown.clone(), shown]),
                };
                Tree::Let(twice, Box::new(body))
            }
            11 => {
                let names = self.inputs.iter().map(|(name, ..)| name.clone()).collect();
                call(builtin("seq"), [result, set(vec![Binding::Inherit(names)])])
            }
            _ => {
                let part = self.part_of(word("r"), &of);
                values.push(word("r"));
                let part = call(builtin("tryEval"), [part]);
                Tree::Let(vec![bind("r", result)], Box::new(call(builtin("seq"), [part, shown(values)])))
            }
        };
        self.with_inputs(body)
    }

    /// Defines the variables in one of the forms that the language has.
    fn with_inputs(&mut self, body: Tree) -> Tree {
        let inputs = std::mem::take(&mut self.inputs);
        let bindings = |inputs: &[(String, Type, Tree)]| -> Vec<Binding> {
            inputs.iter().map(|(name, _, value)| bind(name, value.clone())).collect()
        };
        match self.maker.random.below(10) {
            0..=4 => Tree::Let(bindings(&inputs), Box::new(body)),
            5 => Tree::With(Box::new(Tree::Set { rec: true, bindings: bindings(&inputs) }), Box::new(body)),
            6 => {
                // The later ones are arguments. An argument does not know the other ones.
                let mut tree = body;
                for (name, _, _) in inputs.iter().rev() {
                    tree = function(name, tree);
                }
                let args = inputs.iter().map(|(name, ..)| word(name.clone()));
                Tree::Let(bindings(&inputs), Box::new(call(tree, args)))
            }
            7 => {
                let names = inputs.iter().map(|(name, _, value)| (name.clone(), Some(value.clone()))).collect();
                let all = if self.maker.random.percent(50) { Some(("args".to_string(), true)) } else { None };
                let of = Tree::Function(Param::Pattern { all, names, open: true }, Box::new(body));
                call(of, [set(vec![])])
            }
            8 => {
                let names: Vec<String> = inputs.iter().map(|(name, ..)| name.clone()).collect();
                let from = Tree::Set { rec: true, bindings: bindings(&inputs) };
                Tree::Let(vec![Binding::InheritFrom(from, names)], Box::new(body))
            }
            _ => {
                let names = inputs.iter().map(|(name, ..)| (name.clone(), None)).collect();
                let of = Tree::Function(Param::Pattern { all: None, names, open: false }, Box::new(body));
                call(of, [Tree::Set { rec: true, bindings: bindings(&inputs) }])
            }
        }
    }

    /// Something that uses a part of the result.
    fn part_of(&mut self, from: Tree, of: &Type) -> Tree {
        match of {
            Type::List(_) => match self.maker.random.below(4) {
                0 => call(builtin("head"), [from]),
                1 => call(builtin("elemAt"), [from, word("1")]),
                2 => call(builtin("length"), [from]),
                _ => call(builtin("all"), [word("(x: true)"), from]),
            },
            Type::Set(fields) if !fields.is_empty() => {
                let name = self.maker.random.pick(fields).0.clone();
                let part = select(from, &name);
                if self.maker.random.percent(30) { call(builtin("deepSeq"), [part, word("1")]) } else { part }
            }
            Type::Set(_) | Type::Attrs(_) => match self.maker.random.below(4) {
                0 => call(builtin("attrValues"), [from]),
                1 => call(builtin("deepSeq"), [call(builtin("attrValues"), [from]), word("1")]),
                2 => {
                    let name = self.maker.some_name();
                    select(from, &name)
                }
                _ => call(builtin("mapAttrs"), [word("(n: v: v)"), from]),
            },
            Type::Function(from_type, _) => {
                let argument = self.operand(from_type, 2);
                call(from, [argument])
            }
            Type::Derivation => {
                let field = *self.maker.random.pick(&["outPath", "drvPath", "name", "out", "all", "drvAttrs"]);
                select(from, field)
            }
            _ => from,
        }
    }

    fn operation(&mut self) -> (Type, Tree) {
        match self.maker.random.below(10) {
            0..=2 => self.operator(),
            3..=5 => self.builtin(),
            6..=8 => self.form(),
            _ => {
                let of = self.maker.some_type(2);
                for _ in 0..1 + self.maker.random.below(2) {
                    self.operand(&of, 3);
                }
                let tree = self.maker.make(&of, 4);
                (of, tree)
            }
        }
    }

    fn operator(&mut self) -> (Type, Tree) {
        let bound = self.bound();
        if self.maker.random.percent(8) {
            let is_not = self.maker.random.percent(50);
            let (operator, of) = if is_not { ("!", Type::Bool) } else { ("-", Type::Number) };
            return (of.clone(), Tree::Unary(operator, Box::new(self.operand(&of, 3))));
        }
        let (operator, types) = *self.maker.random.pick(&OPERATORS);
        let [left, right, result] = types.map(|text| read_type(text).with(&bound));
        let a = self.operand(&left, 3);
        // Two values that are nearly equal go further than two that are not.
        let b = match self.inputs.iter().rfind(|(name, ..)| word(name.clone()) == a).cloned() {
            Some((_, of, value)) if self.maker.random.percent(if operator == "==" { 40 } else { 10 }) => {
                let changed = self.nearly(&value);
                self.input(of, changed)
            }
            _ => self.operand(&right, 3),
        };
        let both = if self.maker.random.percent(50) { [a, b] } else { [b, a] };
        (result, Tree::Binary(operator, Box::new(both)))
    }

    fn builtin(&mut self) -> (Type, Tree) {
        let bound = self.bound();
        let signatures = self.maker.signatures;
        let signature = self.maker.random.pick(signatures);
        let mut args: Vec<Tree> = Vec::new();
        for (i, of) in signature.args.iter().enumerate() {
            args.push(match (signature.name, i) {
                ("hashString" | "hashFile", 0) => text(*self.maker.random.pick(&["md5", "sha256"])),
                ("match" | "split", 0) => text(*self.maker.random.pick(&REGEXES)),
                ("fromJSON", 0) => text(*self.maker.random.pick(&JSONS)),
                ("fromTOML", 0) => text(*self.maker.random.pick(&TOMLS)),
                ("parseFlakeRef", 0) => text(*self.maker.random.pick(&FLAKE_REFS)),
                ("scopedImport", 1) | ("import", 0) => word(*self.maker.random.pick(&NIX_FILES)),
                ("readFile" | "hashFile", _) => word(*self.maker.random.pick(&PATHS)),
                ("genList", 1) => word(*self.maker.random.pick(&["0", "1", "2", "4"])),
                _ => self.operand(&of.with(&bound), 3),
            });
        }
        // Sometimes without the last argument.
        if self.maker.random.percent(4) {
            args.pop();
        }
        let mut result = signature.result.with(&bound);
        if args.len() < signature.args.len() {
            result = Type::Any;
        }
        (result, if args.is_empty() { builtin(signature.name) } else { call(builtin(signature.name), args) })
    }

    fn form(&mut self) -> (Type, Tree) {
        let of = self.maker.some_type(2);
        let fields = self.maker.some_fields(2);
        let names = |of: &Type| -> Vec<String> {
            let Type::Set(fields) = of else { unreachable!() };
            fields.iter().map(|(name, _)| name.clone()).filter(|name| !ODD_NAMES.contains(&&**name)).collect()
        };
        let depth = 3;
        let tree = match self.maker.random.below(26) {
            0 => {
                let from = self.operand(&fields, depth);
                let body = self.inside(&fields, true, &of);
                Tree::With(Box::new(from), Box::new(body))
            }
            1 => {
                let from = self.operand(&fields, depth);
                let taken = names(&fields);
                let result = Tree::Set { rec: false, bindings: vec![Binding::InheritFrom(from, taken)] };
                return (fields, result);
            }
            2 => {
                let from = self.operand(&fields, depth);
                let taken = names(&fields);
                let body = self.inside(&fields, false, &of);
                Tree::Let(vec![Binding::InheritFrom(from, taken)], Box::new(body))
            }
            3 => {
                let value = self.operand(&of, depth);
                let Tree::Word(name) = value else { return (of, value) };
                if !name.starts_with('v') {
                    return (of, word(name));
                }
                let result = Tree::Set { rec: false, bindings: vec![Binding::Inherit(vec![name.clone()])] };
                return (Type::Set(Rc::new(vec![(name, of)])), result);
            }
            4 => {
                let value = self.operand(&of, depth);
                let bindings = vec![bind("a", value), bind("b", word("a")), bind("c", Tree::List(vec![word("b")]))];
                let result = Tree::Set { rec: true, bindings };
                return (Type::Set(Rc::new(vec![("b".into(), of.clone()), ("c".into(), list(of))])), result);
            }
            5..=8 => {
                let argument = self.operand(&fields, depth);
                let function = self.maker.function(&fields, &of, depth);
                call(function, [argument])
            }
            9 => {
                let from = self.maker.some_type(2);
                let argument = self.operand(&from, depth);
                let function = self.maker.function(&from, &of, depth);
                call(function, [argument])
            }
            10 => {
                let condition = self.operand(&Type::Bool, depth);
                Tree::Assert(Box::new(condition), Box::new(self.operand(&of, depth)))
            }
            11 => {
                let sides = [self.operand(&of, depth), self.operand(&of, depth)];
                let condition = Tree::Binary("==", Box::new(sides));
                Tree::Assert(Box::new(condition), Box::new(word("1")))
            }
            12 | 13 => {
                let condition = self.operand(&Type::Bool, depth);
                Tree::If(Box::new([condition, self.operand(&of, depth), self.operand(&of, depth)]))
            }
            14 | 15 => {
                let count = 1 + self.maker.random.below(3);
                let mut parts = Vec::new();
                for _ in 0..count {
                    parts.push(Part::Value(self.operand(&Type::Textual, depth)));
                    if self.maker.random.percent(50) {
                        parts.push(Part::Raw("a".to_string()));
                    }
                }
                let is_indented = self.maker.random.percent(20);
                return (Type::Text, if is_indented { Tree::Indented(parts) } else { Tree::Text(parts) });
            }
            16 => {
                let name = self.operand(&Type::Text, depth);
                let value = self.operand(&of, depth);
                let bindings = vec![Binding::Value(vec![Name::Value(name)], value)];
                let result = Tree::Set { rec: self.maker.random.percent(30), bindings };
                return (attrs(of), result);
            }
            17 => {
                let from = self.operand(&attrs(of.clone()), depth);
                let name = self.operand(&Type::Text, depth);
                let default = self.operand(&of, depth);
                Tree::Select(Box::new(from), vec![Name::Value(name)], Some(Box::new(default)))
            }
            18 | 19 => {
                let from = self.operand(&fields, depth);
                let name = self.maker.some_name();
                let is_deep = self.maker.random.percent(40);
                let mut path = vec![plain(&name)];
                if is_deep {
                    path.push(plain(&self.maker.some_name()));
                }
                let default = self.operand(&of, depth);
                Tree::Select(Box::new(from), path, Some(Box::new(default)))
            }
            20 | 21 => {
                let from = self.operand(&fields, depth);
                let mut path = vec![plain(&self.maker.some_name())];
                if self.maker.random.percent(50) {
                    path.push(plain(&self.maker.some_name()));
                }
                if self.maker.random.percent(20) {
                    path.push(Name::Value(self.operand(&Type::Text, depth)));
                }
                return (Type::Bool, Tree::Has(Box::new(from), path));
            }
            22 => {
                let count = self.maker.random.below(4);
                let items = (0..count).map(|_| self.operand(&of, depth)).collect();
                return (list(of), Tree::List(items));
            }
            23 => {
                let functor = set(vec![
                    bind("__functor", function("self", function("x", word("[ self.a x ]")))),
                    bind("a", self.operand(&of, depth)),
                ]);
                let argument = self.operand(&of, depth);
                return (list(of), call(functor, [argument]));
            }
            24 => {
                let value = self.operand(&of, depth);
                Tree::Let(vec![bind("x", value), bind("y", word("x"))], Box::new(word("y")))
            }
            _ => {
                let from = self.operand(&fields, depth);
                let Type::Set(fields) = &fields else { unreachable!() };
                if fields.is_empty() {
                    return (of, from);
                }
                let (name, of) = self.maker.random.pick(fields).clone();
                return (of, select(from, &name));
            }
        };
        (of, tree)
    }

    /// A part that knows the names of a set.
    fn inside(&mut self, fields: &Type, from_with: bool, wanted: &Type) -> Tree {
        let Type::Set(fields) = fields else { unreachable!() };
        let start = self.maker.scope.len();
        for (name, of) in fields.iter() {
            self.maker.scope.push(Variable { name: name.clone(), of: of.clone(), hidden: false, from_with });
        }
        let body = self.maker.make(wanted, 3);
        self.maker.scope.truncate(start);
        body
    }

    /// Types for the variables of a signature.
    fn bound(&mut self) -> Vec<(char, Type)> {
        ['a', 'b'].map(|name| (name, self.maker.some_type(2))).to_vec()
    }

    /// Usually a variable, and often a new one.
    fn operand(&mut self, of: &Type, depth: usize) -> Tree {
        if self.maker.random.percent(20)
            && let Some(variable) = self.maker.variable(of)
        {
            return variable;
        }
        if !self.inputs.is_empty() && self.maker.random.percent(12) || self.inputs.len() > 5 {
            return self.maker.make(of, depth.min(2));
        }
        let of = if *of == Type::Any { self.maker.some_type(2) } else { of.clone() };
        let value = self.value(&of, depth);
        self.input(of, value)
    }

    fn input(&mut self, of: Type, value: Tree) -> Tree {
        let name = format!("v{}", self.inputs.len());
        self.inputs.push((name.clone(), of.clone(), value));
        self.maker.scope.push(Variable { name: name.clone(), of, hidden: false, from_with: false });
        word(name)
    }

    /// Mostly literals in literals, with a few parts that need an evaluation.
    fn value(&mut self, of: &Type, depth: usize) -> Tree {
        if depth == 0 || self.maker.random.percent(12) {
            return self.maker.make(of, 1);
        }
        let depth = depth - 1;
        match of {
            Type::List(item) if self.maker.random.percent(85) => {
                let count = *self.maker.random.pick(&[0, 1, 1, 2, 2, 3, 4]);
                Tree::List((0..count).map(|_| self.value(item, depth)).collect())
            }
            Type::Set(fields) if self.maker.random.percent(85) => {
                let mut bindings: Vec<Binding> =
                    fields.iter().map(|(name, of)| bind(name, self.value(of, depth))).collect();
                // The evaluator has another form for a literal with so many names.
                if self.maker.random.below(400) == 0 {
                    let value = |i: usize| ["0", "[ 1 ]", "{ a = 1; }", "(x: x)", "x1"][i % 5];
                    bindings.extend((0..1100).map(|i| bind(&format!("x{i}"), word(value(i)))));
                    bindings.push(bind("x1_", word("[ ]")));
                    return Tree::Set { rec: true, bindings };
                }
                Tree::Set { rec: self.maker.random.percent(15), bindings }
            }
            Type::Attrs(item) if self.maker.random.percent(85) => {
                let names = self.maker.some_names(4);
                set(names.iter().map(|name| bind(name, self.value(item, depth))).collect())
            }
            Type::Any | Type::Var(_) => {
                let of = self.maker.some_type(1);
                self.value(&of, depth)
            }
            Type::Int
            | Type::Float
            | Type::Number
            | Type::Bool
            | Type::Text
            | Type::Textual
            | Type::Path
            | Type::Null => match self.maker.random.below(12) {
                0..=5 => self.maker.small(of),
                6 | 7 => {
                    let value = self.maker.small(of);
                    call(word("(x: x)"), [value])
                }
                8 => call(word("throw"), [text("x")]),
                9 => {
                    let value = self.maker.small(of);
                    Tree::If(Box::new([word("true"), value, word("null")]))
                }
                _ => self.maker.make(of, depth.min(2)),
            },
            _ => self.maker.make(of, depth),
        }
    }

    /// The same value with a change in one place, or without one.
    fn nearly(&mut self, value: &Tree) -> Tree {
        match value {
            Tree::List(items) if !items.is_empty() => {
                let mut items = items.clone();
                let i = self.maker.random.below(items.len());
                items[i] = self.nearly(&items[i]);
                Tree::List(items)
            }
            Tree::Set { rec, bindings } if !bindings.is_empty() => {
                let mut bindings = bindings.clone();
                let i = self.maker.random.below(bindings.len());
                if let Binding::Value(names, value) = &bindings[i] {
                    let changed = self.nearly(value);
                    bindings[i] = Binding::Value(names.clone(), changed);
                }
                Tree::Set { rec: *rec, bindings }
            }
            _ if self.maker.random.percent(50) => value.clone(),
            _ => word(*self.maker.random.pick(&["1", "\"a\"", "[ ]", "{ }", "((x: x) 1)", "(throw \"y\")"])),
        }
    }
}
