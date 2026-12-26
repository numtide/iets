//! What `flake.nix` can have. `readFlake` in flake.cc.
//!
//! Nix reads the inputs from the text and does not evaluate them, so an expression that is no literal is an error.

use super::input::is_flake_id;
use super::lock::Declared;
use super::reference::{Attr, Attrs, Reference, Refused, parse, text_attr, without_fragment};
use crate::error::{Class, Failed, Msg};
use crate::parse::{Binding, BindingKind, DYNAMIC, NodeKind, Tree};
use crate::pos::Pos;
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

/// An input that `flake.nix` declares.
pub(super) struct Input {
    pub name: Sym,
    pub declared: Declared,
    /// `inputs` of the input: what it changes in the inputs of the other flake.
    pub inputs: Vec<Input>,
}

pub(super) struct Schema {
    pub inputs: Vec<Input>,
    /// `inputs.self`
    pub own: Attrs,
}

/// A value that Nix has without an evaluation.
enum Value {
    Text(String),
    Flag(bool),
    Int(i64),
    /// A full path.
    Path(Vec<u8>),
    Set(u32),
    List(Vec<u32>),
    Function,
    /// `null`, a floating-point number or an expression.
    Other(&'static str),
    /// A name from the outside, such as `builtins`.
    Unknown,
}

impl Value {
    fn kind(&self) -> &'static str {
        match self {
            Value::Text(_) => "a string",
            Value::Flag(_) => "a Boolean",
            Value::Int(_) => "an integer",
            Value::Path(_) => "a path",
            Value::Set(_) => "a set",
            Value::List(_) => "a list",
            Value::Function => "a function",
            Value::Other(kind) => kind,
            Value::Unknown => "a thunk",
        }
    }
}

const THUNK: Value = Value::Other("a thunk");

struct Reader<'a> {
    tree: &'a Tree,
    file: u32,
    /// The folder of the file.
    dir: &'a [u8],
    /// The names of the whole set, if the text does not have them all.
    names: Option<&'a [u32]>,
    /// How Nix shows the flake.
    flake: &'a str,
    /// The sets around a value whose names it sees.
    scopes: Vec<u32>,
    /// The last scope is the set of the value itself. Nix makes the values of a set in the order of their names, so a name
    /// that comes later has no value yet.
    is_own: bool,
}

type Result<T> = std::result::Result<T, Failed>;

impl<'a> Reader<'a> {
    /// The reader for a value in the set `scopes[count - 1]`, or in one that is no scope.
    fn outer(&self, count: usize, is_own: bool) -> Reader<'a> {
        Reader { scopes: self.scopes[..count].to_vec(), is_own, ..*self }
    }

    fn bindings(&self, set: u32) -> Vec<Binding> {
        let mut bindings: Vec<Binding> = self.tree.bindings_of(set).collect();
        bindings.sort_by_key(|binding| binding.name);
        bindings
    }

    fn value_of(&self, vm: &Vm, binding: &Binding) -> Value {
        match binding.kind {
            BindingKind::Plain => self.value(vm, binding.value, Some(binding.name)),
            BindingKind::Inherited => {
                let count = self.scopes.len() - self.is_own as usize;
                self.outer(count, false).value(vm, binding.value, None)
            }
            BindingKind::InheritedFrom => THUNK,
        }
    }

    /// `name` is the attribute that has this value.
    fn value(&self, vm: &Vm, n: u32, name: Option<Sym>) -> Value {
        let node = self.tree.node(n);
        let text = |bytes: &[u8]| Value::Text(String::from_utf8_lossy(bytes).into_owned());
        match node.kind {
            _ if node.is_joined_text() => THUNK,
            NodeKind::Text => text(vm.syms.text(node.a)),
            NodeKind::LongText => text(self.tree.text(node.a)),
            NodeKind::Int => Value::Int((node.a as u64 | (node.b as u64) << 32) as i64),
            NodeKind::Float => Value::Other("a float"),
            NodeKind::Path => Value::Path(self.tree.text(node.a).to_vec()),
            NodeKind::Set if self.tree.sets[node.a as usize].dynamic == 0 => Value::Set(node.a),
            NodeKind::List => Value::List(self.tree.extra[node.a as usize..][..node.b as usize].to_vec()),
            NodeKind::Lambda => Value::Function,
            NodeKind::Var => self.variable(vm, node.a, name),
            _ => THUNK,
        }
    }

    fn variable(&self, vm: &Vm, wanted: Sym, name: Option<Sym>) -> Value {
        for (depth, &set) in self.scopes.iter().enumerate().rev() {
            let Some(binding) = self.tree.bindings_of(set).find(|binding| binding.name == wanted) else { continue };
            let is_later = self.is_own && depth + 1 == self.scopes.len() && name.is_some_and(|name| wanted >= name);
            return if is_later { THUNK } else { self.outer(depth + 1, true).value_of(vm, &binding) };
        }
        match vm.syms.text(wanted) {
            b"true" => Value::Flag(true),
            b"false" => Value::Flag(false),
            b"null" => Value::Other("null"),
            _ => Value::Unknown,
        }
    }

    fn inside<T>(&mut self, set: u32, read: impl FnOnce(&mut Self, Vec<Binding>) -> T) -> T {
        let is_scope = self.tree.sets[set as usize].recursive;
        self.scopes.extend(is_scope.then_some(set));
        let was_own = std::mem::replace(&mut self.is_own, is_scope);
        let bindings = self.bindings(set);
        let result = read(self, bindings);
        self.is_own = was_own;
        self.scopes.truncate(self.scopes.len() - is_scope as usize);
        result
    }

    fn pos(&self, binding: &Binding) -> Pos {
        Pos { file: self.file, byte: binding.at }
    }

    #[cold]
    fn fail_kind(&self, vm: &mut Vm, wanted: &str, found: &Value, binding: &Binding) -> Failed {
        let msg = Msg::new(&format!("expected {wanted} but got {} at ", found.kind()));
        let at = vm.place_text(self.pos(binding));
        vm.failed(Class::Eval, msg.bytes(&at))
    }

    /// The set of a binding. `None` if the reader does not know the value.
    fn set_of(&self, vm: &mut Vm, binding: &Binding) -> Result<Option<u32>> {
        match self.value_of(vm, binding) {
            Value::Set(set) => Ok(Some(set)),
            Value::Unknown => Ok(None),
            other => Err(self.fail_kind(vm, "a set", &other, binding)),
        }
    }

    fn read(&mut self, vm: &mut Vm, root: u32) -> Result<Schema> {
        self.inside(root, |reader, bindings| {
            let find = |name: &[u8]| {
                bindings
                    .iter()
                    .find(|binding| binding.name & DYNAMIC == 0 && vm.syms.text(binding.name) == name)
                    .copied()
            };
            let parts = [&b"description"[..], b"inputs", b"outputs", b"nixConfig"].map(find);
            let [description, inputs, outputs, config] = parts;
            if let Some(binding) = description {
                match reader.value_of(vm, &binding) {
                    Value::Text(_) | Value::Unknown => {}
                    other => return Err(reader.fail_kind(vm, "a string", &other, &binding)),
                }
            }
            let mut schema = Schema { inputs: Vec::new(), own: Attrs::new() };
            if let Some(binding) = inputs {
                schema.inputs = reader.inputs(vm, &binding, Some(&mut schema.own))?;
            }
            match outputs.map(|outputs| (outputs, reader.value_of(vm, &outputs))) {
                None if !reader.names.is_some_and(|names| names.contains(&sym::OUTPUTS)) => {
                    let msg = format!("flake '{}' lacks attribute 'outputs'", reader.flake);
                    return Err(vm.failed(Class::Eval, msg));
                }
                None | Some((_, Value::Function | Value::Unknown)) => {}
                Some((outputs, other)) => return Err(reader.fail_kind(vm, "a function", &other, &outputs)),
            }
            if let Some(set) = config.map(|binding| reader.set_of(vm, &binding)).transpose()?.flatten() {
                reader.inside(set, |reader, settings| reader.check_settings(vm, settings))?;
            }
            reader.check_names(vm, &bindings)?;
            Ok(schema)
        })
    }

    fn check_names(&self, vm: &mut Vm, bindings: &[Binding]) -> Result<()> {
        let is_known = |vm: &Vm, name: Sym| {
            [&b"description"[..], b"inputs", b"outputs", b"nixConfig"].contains(&vm.syms.text(name))
        };
        let own: Vec<Sym> = bindings.iter().map(|binding| binding.name).collect();
        let Some(&unknown) = self.names.unwrap_or(&own).iter().find(|&&name| !is_known(vm, name)) else {
            return Ok(());
        };
        let binding = bindings.iter().find(|binding| binding.name == unknown || binding.name & DYNAMIC != 0);
        let at = binding.map_or(Vec::new(), |binding| vm.place_text(self.pos(binding)));
        let msg = Msg::new(&format!("flake '{}' has an unsupported attribute '", self.flake));
        let msg = msg.bytes(vm.syms.text(unknown)).text("', at ").bytes(&at);
        Err(vm.failed(Class::Eval, msg))
    }

    /// `parseFlakeInputs`. `own` gets the attributes of `self`, if this input can be here.
    fn inputs(&mut self, vm: &mut Vm, binding: &Binding, mut own: Option<&mut Attrs>) -> Result<Vec<Input>> {
        let Some(set) = self.set_of(vm, binding)? else { return Ok(Vec::new()) };
        self.inside(set, |reader, bindings| {
            let mut inputs = Vec::new();
            for binding in &bindings {
                if binding.name != sym::SELF {
                    inputs.push(reader.input(vm, binding)?);
                    continue;
                }
                let Some(own) = &mut own else {
                    let msg = Msg::new("'self' input attribute not allowed at ");
                    let at = vm.place_text(reader.pos(binding));
                    return Err(vm.failed(Class::Eval, msg.bytes(&at)));
                };
                let Some(set) = reader.set_of(vm, binding)? else { continue };
                reader.inside(set, |reader, attributes| {
                    attributes.iter().try_for_each(|binding| reader.attribute(vm, binding, own))
                })?;
            }
            Ok(inputs)
        })
    }

    /// `parseFlakeInput`
    fn input(&mut self, vm: &mut Vm, binding: &Binding) -> Result<Input> {
        let mut input = Input { name: binding.name, declared: Declared::Unknown, inputs: Vec::new() };
        let Some(set) = self.set_of(vm, binding)? else { return Ok(input) };
        let (mut attrs, mut is_flake, mut follows) = (Attrs::new(), true, None);
        let mut is_known = true;
        self.inside(set, |reader, bindings| {
            for part in &bindings {
                let read = match vm.syms.text(part.name) {
                    b"url" => reader.url(vm, part, &mut attrs).map(|has_text| is_known = has_text),
                    b"flake" => reader.flag(vm, part).map(|flag| is_flake = flag),
                    b"inputs" => reader.inputs(vm, part, None).map(|inputs| input.inputs = inputs),
                    b"follows" => reader.follows(vm, part).map(|path| follows = path),
                    _ => reader.attribute(vm, part, &mut attrs),
                };
                if let Err(failed) = read {
                    let msg = Msg::new("while evaluating flake attribute '").bytes(vm.syms.text(part.name)).text("'");
                    vm.trace(msg, Some(reader.pos(part)));
                    return Err(failed);
                }
            }
            Ok(())
        })?;
        let reference = self.reference(vm, binding, attrs, is_flake, is_known)?;
        input.declared = match (reference, follows) {
            (Some(_), Some(_)) => {
                let at = vm.place_text(self.pos(binding));
                let msg = Msg::new("flake input has both a flake reference and a follows attribute, at ").bytes(&at);
                return Err(vm.failed(Class::Eval, msg));
            }
            (Some(declared), None) => declared,
            (None, Some(path)) => Declared::Follows(path),
            (None, None) => Declared::Unknown,
        };
        Ok(input)
    }

    /// The reference of an input. The URL is not known if it is a path, from which Nix makes one.
    fn reference(
        &self,
        vm: &mut Vm,
        binding: &Binding,
        mut attrs: Attrs,
        is_flake: bool,
        is_known: bool,
    ) -> Result<Option<Declared>> {
        let url = text_attr(&attrs, "url").unwrap_or_default().to_string();
        if attrs.contains_key("type") {
            if vm.check_reference(&mut attrs).is_err() {
                vm.trace("while evaluating flake input", Some(self.pos(binding)));
                return Err(Failed);
            }
            if text_attr(&attrs, "dir") == Some("") {
                attrs.remove("dir");
            }
            return Ok(Some(Declared::Reference(url, attrs)));
        }
        let has_url = attrs.remove("url").is_some();
        if let Some(name) = attrs.keys().next() {
            let msg = Msg::new(&format!("unexpected flake input attribute '{name}', at "));
            let at = vm.place_text(self.pos(binding));
            return Err(vm.failed(Class::Eval, msg.bytes(&at)));
        }
        if !has_url {
            return Ok(None);
        }
        if !is_known {
            return Ok(Some(Declared::Unknown));
        }
        let read = parse(&url, is_flake).and_then(|mut reference| reference.take_parameters().map(|()| reference));
        let mut reference = match read {
            Ok(reference) => reference,
            Err(Refused::Unsupported(_)) => return Ok(Some(Declared::Unknown)),
            Err(why) => return Err(vm.fail_reference(why)),
        };
        vm.read_input(&mut reference.input)?;
        let reference = without_fragment(&url, reference).map_err(|why| vm.fail_reference(why))?;
        let Reference { mut input, dir, .. } = reference;
        if !dir.is_empty() {
            input.insert("dir".into(), Attr::Text(dir));
        }
        Ok(Some(Declared::Reference(url, input)))
    }

    /// Whether the URL is a text.
    fn url(&self, vm: &mut Vm, binding: &Binding, attrs: &mut Attrs) -> Result<bool> {
        let (url, is_text) = match self.value_of(vm, binding) {
            Value::Text(url) => (url, true),
            Value::Path(path) => match path.strip_prefix(self.dir) {
                Some(b"") => ("path:.".to_string(), true),
                Some([b'/', rest @ ..]) => (format!("path:{}", String::from_utf8_lossy(rest)), true),
                _ => return Err(self.fail_path(vm, &path, binding)),
            },
            Value::Unknown => (String::new(), false),
            other => return Err(self.fail_kind(vm, "a string or a path", &other, binding)),
        };
        attrs.insert("url".into(), Attr::Text(url));
        Ok(is_text)
    }

    #[cold]
    fn fail_path(&self, vm: &mut Vm, path: &[u8], binding: &Binding) -> Failed {
        let msg = Msg::new("input attribute path '").bytes(path).text("' at ");
        let at = vm.place_text(self.pos(binding));
        vm.failed(Class::Eval, msg.bytes(&at).text(" must be in the same source tree as ").bytes(self.dir))
    }

    fn flag(&self, vm: &mut Vm, binding: &Binding) -> Result<bool> {
        match self.value_of(vm, binding) {
            Value::Flag(flag) => Ok(flag),
            Value::Unknown => Ok(true),
            other => Err(self.fail_kind(vm, "a Boolean", &other, binding)),
        }
    }

    /// `parseInputAttrPath`
    fn follows(&self, vm: &mut Vm, binding: &Binding) -> Result<Option<Vec<String>>> {
        let text = match self.value_of(vm, binding) {
            Value::Text(text) => text,
            Value::Unknown => return Ok(None),
            other => return Err(self.fail_kind(vm, "a string", &other, binding)),
        };
        let parts: Vec<String> = text.split('/').filter(|part| !part.is_empty()).map(String::from).collect();
        match parts.iter().find(|part| !is_flake_id(part)) {
            Some(part) => Err(vm.failed(Class::Usage, format!("invalid flake input attribute path element '{part}'"))),
            None => Ok(Some(parts)),
        }
    }

    /// `parseFlakeInputAttr`
    fn attribute(&self, vm: &mut Vm, binding: &Binding, attrs: &mut Attrs) -> Result<()> {
        let name = String::from_utf8_lossy(vm.syms.text(binding.name)).into_owned();
        if name == "publicKeys"
            && !matches!(self.value_of(vm, binding), Value::Text(_) | Value::Flag(_) | Value::Int(_))
        {
            vm.need_feature("verified-fetches", "")?;
            return Err(vm.unsupported("'publicKeys' of a flake input"));
        }
        let attr = match self.value_of(vm, binding) {
            Value::Text(text) => Attr::Text(text),
            Value::Flag(flag) => Attr::Flag(flag),
            Value::Int(number) if number < 0 => {
                let msg = format!("negative value given for flake input attribute {name}: {number}");
                return Err(vm.failed(Class::Eval, msg));
            }
            Value::Int(number) => Attr::Int(number as u64),
            Value::Unknown => return Ok(()),
            other => {
                // Nix does not make a set, a list or a function here.
                let is_made = match &other {
                    Value::Other(_) | Value::Path(_) => true,
                    Value::List(items) => items.is_empty(),
                    _ => false,
                };
                let kind = if is_made { other.kind() } else { THUNK.kind() };
                let what = "while a string, Boolean, or integer is expected";
                return Err(vm.failed(Class::Type, format!("flake input attribute '{name}' is {kind} {what}")));
            }
        };
        attrs.insert(name, attr);
        Ok(())
    }

    /// `nixConfig`
    fn check_settings(&self, vm: &mut Vm, settings: Vec<Binding>) -> Result<()> {
        for binding in &settings {
            let name = String::from_utf8_lossy(vm.syms.text(binding.name)).into_owned();
            let msg = match self.value_of(vm, binding) {
                Value::List(items) => {
                    let is_text = |&item: &u32| matches!(self.value(vm, item, None), Value::Text(_) | Value::Unknown);
                    if items.iter().all(is_text) {
                        continue;
                    }
                    format!("list element in flake configuration setting '{name}' is a list while a string is expected")
                }
                value @ (Value::Set(_) | Value::Function | Value::Other(_)) => {
                    format!("flake configuration setting '{name}' is {}", value.kind())
                }
                _ => continue,
            };
            return Err(vm.failed(Class::Type, msg));
        }
        Ok(())
    }
}

impl Vm {
    /// Reads `flake.nix`, whose value is `cell`. `flake` is how Nix shows it.
    pub(super) fn read_flake(&mut self, path: &[u8], cell: Word, flake: &str) -> Result<Schema> {
        let file = self.read_source(path)?;
        let source = self.files.file(file);
        let mut tree = Tree::new();
        crate::parse::parse(source.text, &mut self.syms, source.dir, false, &mut tree)
            .map_err(|error| self.fail_syntax(file, error))?;
        let root = tree.node(tree.root);
        if root.kind != NodeKind::Set {
            let msg = Msg::new("file '").bytes(source.shown).text("' must be an attribute set");
            let failed = self.failed(Class::Eval, msg);
            self.trace(Msg::new("while evaluating the file '").bytes(source.shown).text("':"), None);
            return Err(failed);
        }
        let set = self.need_set(cell)?;
        let shape = self.shape_of(set);
        let names = self.shapes.names(shape).to_vec();
        let names = (tree.sets[root.a as usize].dynamic > 0).then_some(&names[..]);
        let mut reader = Reader { tree: &tree, file, dir: source.dir, names, flake, scopes: Vec::new(), is_own: false };
        let schema = reader.read(self, root.a)?;
        // `readFlake` makes these names, also if the file does not have them.
        let of_inputs: &[&[u8]] = if schema.inputs.is_empty() { &[] } else { &[b"url", b"flake", b"follows"] };
        for name in [&b"inputs"[..]].iter().chain(of_inputs).chain(&[&b"outputs"[..], b"nixConfig"]) {
            self.name_of(name);
        }
        Ok(schema)
    }

    /// `FlakeRef::fromAttrs`
    fn check_reference(&mut self, attrs: &mut Attrs) -> Result<()> {
        let dir = attrs.remove("dir");
        self.check_input(attrs)?;
        attrs.extend(dir.map(|dir| ("dir".into(), dir)));
        Ok(())
    }
}
