//! The types that the generator knows. A value can have more attributes than its type.

use std::rc::Rc;

#[derive(Clone, PartialEq, Debug)]
pub enum Type {
    Any,
    Null,
    Int,
    Float,
    /// An integer or a float.
    Number,
    Bool,
    Text,
    Path,
    /// Something that `"${x}"` takes.
    Textual,
    List(Rc<Type>),
    Set(Rc<Vec<(String, Type)>>),
    /// A set with unknown names, and values of one type.
    Attrs(Rc<Type>),
    Function(Rc<Type>, Rc<Type>),
    Derivation,
    /// A variable in the type of a builtin.
    Var(char),
}

pub fn list(of: Type) -> Type {
    Type::List(Rc::new(of))
}

pub fn attrs(of: Type) -> Type {
    Type::Attrs(Rc::new(of))
}

pub fn arrow(from: Type, to: Type) -> Type {
    Type::Function(Rc::new(from), Rc::new(to))
}

pub fn fields(of: &[(&str, Type)]) -> Type {
    Type::Set(Rc::new(of.iter().map(|(name, of)| (name.to_string(), of.clone())).collect()))
}

impl Type {
    /// Whether a value of this type can stand for one of the type `wanted`.
    pub fn fits(&self, wanted: &Type) -> bool {
        match (self, wanted) {
            (_, Type::Any) => true,
            (Type::Int | Type::Float, Type::Number) => true,
            (Type::Text | Type::Path | Type::Derivation, Type::Textual) => true,
            (Type::List(have), Type::List(wanted)) => have.fits(wanted),
            (Type::Set(have), Type::Set(wanted)) => {
                wanted.iter().all(|(name, of)| have.iter().any(|(other, had)| other == name && had.fits(of)))
            }
            (Type::Set(have), Type::Attrs(wanted)) => have.iter().all(|(_, had)| had.fits(wanted)),
            (Type::Attrs(have), Type::Attrs(wanted)) => have.fits(wanted),
            (Type::Derivation, Type::Attrs(wanted)) => **wanted == Type::Any,
            (Type::Function(a, b), Type::Function(c, d)) => c.fits(a) && b.fits(d),
            _ => self == wanted,
        }
    }

    /// Whether a value can have a function in it.
    pub fn has_function(&self) -> bool {
        match self {
            Type::Any | Type::Function(..) | Type::Var(_) => true,
            Type::List(of) | Type::Attrs(of) => of.has_function(),
            Type::Set(fields) => fields.iter().any(|(_, of)| of.has_function()),
            _ => false,
        }
    }

    pub fn with(&self, bound: &[(char, Type)]) -> Type {
        let put = |of: &Rc<Type>| Rc::new(of.with(bound));
        match self {
            Type::Var(name) => bound.iter().find(|(other, _)| other == name).map_or(Type::Any, |(_, of)| of.clone()),
            Type::List(of) => Type::List(put(of)),
            Type::Attrs(of) => Type::Attrs(put(of)),
            Type::Function(from, to) => Type::Function(put(from), put(to)),
            Type::Set(fields) => {
                Type::Set(Rc::new(fields.iter().map(|(name, of)| (name.clone(), of.with(bound))).collect()))
            }
            _ => self.clone(),
        }
    }

    /// Finds the variables that make this type fit.
    pub fn bind(&self, wanted: &Type, bound: &mut Vec<(char, Type)>) -> bool {
        match (self, wanted) {
            (Type::Var(name), _) => {
                bound.push((*name, wanted.clone()));
                true
            }
            (Type::List(of), Type::List(wanted)) | (Type::Attrs(of), Type::Attrs(wanted)) => of.bind(wanted, bound),
            (Type::Function(a, b), Type::Function(c, d)) => a.bind(c, bound) && b.bind(d, bound),
            _ => self.fits(wanted),
        }
    }
}

/// A builtin with its type, such as `(a -> b) -> [a] -> [b]`.
pub struct Signature {
    pub name: &'static str,
    pub args: Vec<Type>,
    pub result: Type,
}

pub fn signatures(text: &'static str) -> Vec<Signature> {
    text.lines()
        .filter_map(|line| line.trim().split_once(" : "))
        .map(|(name, of)| {
            let mut reader = Reader { words: of.split_whitespace().collect(), at: 0 };
            let mut of = reader.function();
            let mut args = Vec::new();
            while let Type::Function(from, to) = of {
                args.push((*from).clone());
                of = (*to).clone();
            }
            Signature { name: name.trim(), args, result: of }
        })
        .collect()
}

/// A type as in the table of the builtins.
pub fn read_type(text: &'static str) -> Type {
    Reader { words: text.split_whitespace().collect(), at: 0 }.function()
}

struct Reader {
    words: Vec<&'static str>,
    at: usize,
}

impl Reader {
    fn next(&mut self) -> &'static str {
        self.at += 1;
        self.words[self.at - 1]
    }

    fn function(&mut self) -> Type {
        let from = self.simple();
        if self.words.get(self.at) != Some(&"->") {
            return from;
        }
        self.at += 1;
        arrow(from, self.function())
    }

    fn inside(&mut self, end: &str) -> Type {
        let of = self.function();
        assert_eq!(self.next(), end);
        of
    }

    fn simple(&mut self) -> Type {
        match self.next() {
            "(" => self.inside(")"),
            "[" => list(self.inside("]")),
            "{" => {
                if self.words.get(self.at + 1) != Some(&"=") {
                    return attrs(self.inside("}"));
                }
                let mut fields = Vec::new();
                while self.words[self.at] != "}" {
                    let name = self.next().to_string();
                    assert_eq!(self.next(), "=");
                    fields.push((name, self.function()));
                    assert_eq!(self.next(), ";");
                }
                self.at += 1;
                Type::Set(Rc::new(fields))
            }
            "any" => Type::Any,
            "null" => Type::Null,
            "int" => Type::Int,
            "float" => Type::Float,
            "num" => Type::Number,
            "bool" => Type::Bool,
            "str" => Type::Text,
            "path" => Type::Path,
            "textual" => Type::Textual,
            "drv" => Type::Derivation,
            name if name.len() == 1 => Type::Var(name.chars().next().expect("a letter")),
            name => panic!("no type {name}"),
        }
    }
}

/// Builtins whose arguments need nothing special.
pub const PLAIN: &str = "
    add : num -> num -> num
    add : int -> int -> int
    sub : num -> num -> num
    sub : int -> int -> int
    mul : num -> num -> num
    mul : int -> int -> int
    div : int -> int -> int
    div : num -> num -> num
    lessThan : num -> num -> bool
    lessThan : str -> str -> bool
    lessThan : [ int ] -> [ int ] -> bool
    bitAnd : int -> int -> int
    bitOr : int -> int -> int
    bitXor : int -> int -> int
    ceil : num -> int
    floor : num -> int
    abort : str -> a
    throw : str -> a
    all : ( a -> bool ) -> [ a ] -> bool
    any : ( a -> bool ) -> [ a ] -> bool
    attrNames : { any } -> [ str ]
    attrValues : { a } -> [ a ]
    baseNameOf : textual -> str
    dirOf : path -> path
    dirOf : str -> str
    catAttrs : str -> [ { a } ] -> [ a ]
    compareVersions : str -> str -> int
    concatLists : [ [ a ] ] -> [ a ]
    concatMap : ( b -> [ a ] ) -> [ b ] -> [ a ]
    concatStringsSep : str -> [ textual ] -> str
    deepSeq : any -> a -> a
    seq : any -> a -> a
    elem : any -> [ any ] -> bool
    elem : a -> [ a ] -> bool
    elemAt : [ a ] -> int -> a
    filter : ( a -> bool ) -> [ a ] -> [ a ]
    foldl' : ( a -> b -> a ) -> a -> [ b ] -> a
    fromJSON : str -> any
    functionArgs : ( { any } -> any ) -> { bool }
    groupBy : ( a -> str ) -> [ a ] -> { [ a ] }
    hasAttr : str -> { any } -> bool
    hasContext : str -> bool
    getContext : str -> { any }
    head : [ a ] -> a
    tail : [ a ] -> [ a ]
    intersectAttrs : { any } -> { a } -> { a }
    isAttrs : any -> bool
    isBool : any -> bool
    isFloat : any -> bool
    isFunction : any -> bool
    isInt : any -> bool
    isList : any -> bool
    isNull : any -> bool
    isPath : any -> bool
    isString : any -> bool
    length : [ any ] -> int
    listToAttrs : [ { name = str ; value = a ; } ] -> { a }
    map : ( b -> a ) -> [ b ] -> [ a ]
    mapAttrs : ( str -> b -> a ) -> { b } -> { a }
    parseDrvName : str -> { str }
    partition : ( a -> bool ) -> [ a ] -> { [ a ] }
    pathExists : path -> bool
    placeholder : str -> str
    removeAttrs : { a } -> [ str ] -> { a }
    replaceStrings : [ str ] -> [ str ] -> str -> str
    sort : ( a -> a -> bool ) -> [ a ] -> [ a ]
    splitVersion : str -> [ str ]
    stringLength : textual -> int
    substring : int -> int -> textual -> str
    toJSON : any -> str
    toString : any -> str
    toString : num -> str
    toString : [ textual ] -> str
    toXML : any -> str
    typeOf : any -> str
    unsafeDiscardStringContext : textual -> str
    unsafeDiscardOutputDependency : str -> str
    unsafeGetAttrPos : str -> { any } -> any
    zipAttrsWith : ( str -> [ b ] -> a ) -> [ { b } ] -> { a }
    trace : any -> a -> a
    getEnv : str -> str
    getAttr : str -> { a } -> a
    addErrorContext : str -> a -> a
    toPath : path -> str
    isNull : any -> bool
    warn : str -> a -> a
    traceVerbose : any -> a -> a
    addDrvOutputDependencies : str -> str
    readFileType : path -> str
    storePath : textual -> str
    derivationStrict : drv -> { any }
";
