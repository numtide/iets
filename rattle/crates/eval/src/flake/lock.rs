//! The checks of `flake.lock`. The sources in Nix are lockfile.cc, and `computeLocks` in flake.cc.
//!
//! A lock file is complete if Nix would use it as it is. Nix changes another one, and can need the network for it. This
//! evaluator refuses it. The lock file is the value of its JSON text here.

use std::collections::HashSet;

use super::reference::{Attr, Attrs, Refused, fixed_git_url, text_attr, to_text, without_dir_parameter};
use super::schema::Input;
use crate::error::{Class, Failed, Msg};
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

/// The lock of a flake without inputs. Nix writes no file for it.
pub(super) const EMPTY: &[u8] = br#"{"nodes":{"root":{}},"root":"root","version":7}"#;
/// More steps from one `follows` to the next are a cycle.
const MAX_FOLLOWS: usize = 64;

pub(super) struct Lock {
    nodes: Word,
    pub root: Sym,
}

/// What `flake.nix` says about an input.
pub(super) enum Declared {
    /// The parts of `follows`. They are empty for the root.
    Follows(Vec<String>),
    /// How to show it, and what the lock file has as `original`.
    Reference(String, Attrs),
    /// The function does not compare it.
    Unknown,
}

fn shown(text: &[u8]) -> String {
    String::from_utf8_lossy(text).into_owned()
}

/// `./sub` and `sub` are the same relative path.
fn normal(mut original: Attrs) -> Attrs {
    if text_attr(&original, "type") == Some("path")
        && let Some(Attr::Text(path)) = original.get_mut("path")
    {
        while let Some(rest) = path.strip_prefix("./") {
            *path = rest.to_string();
        }
    }
    without_dir_parameter(&mut original);
    original
}

/// Which values the attributes of a reference can have.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Values {
    NoPaths,
    Paths,
    /// Nix changes the URL when it reads it, before it reads the other attributes.
    ForGit,
}

impl Vm {
    #[cold]
    fn fail_lock(&mut self, why: &str) -> Failed {
        let msg =
            format!("the lock file of the flake is not complete: {why} (this evaluator does not change lock files)");
        self.fail_unsupported(msg)
    }

    fn member(&mut self, set: Word, name: Sym) -> Option<Word> {
        if self.is_set(set) { self.get(set, name) } else { None }
    }

    pub(crate) fn member_named(&mut self, set: Word, name: &str) -> Option<Word> {
        let name = self.syms.intern(name.as_bytes());
        self.member(set, name)
    }

    /// The names and cells of a set.
    pub(crate) fn entries(&mut self, set: Word) -> Vec<(Sym, Word)> {
        let shape = self.shape_of(set);
        let names = self.shapes.names(shape).to_vec();
        names.into_iter().zip(self.slots(set).iter().copied()).collect()
    }

    /// The attributes of a reference, or the name of one that cannot be a part of a reference.
    pub(super) fn attrs_of(&mut self, set: Word, values: Values) -> Result<Result<Attrs, String>, Failed> {
        let paths = values != Values::NoPaths;
        let mut attrs = Attrs::new();
        let mut other = None;
        self.see_in_order(set, |vm, name, cell| {
            if other.is_some() {
                return Ok(());
            }
            let name = shown(vm.syms.text(name));
            let value = vm.forced(cell)?;
            let attr = match value {
                TRUE => Attr::Flag(true),
                FALSE => Attr::Flag(false),
                _ => match (vm.heap.as_int(value), vm.heap.is_string(value)) {
                    (Some(number), _) if number >= 0 => Attr::Int(number as u64),
                    (_, true) => Attr::Text(shown(vm.text_of(value))),
                    _ if paths && vm.heap.as_path(value).is_some() => Attr::Text(shown(vm.text_of(value))),
                    _ => {
                        other = Some(name);
                        // The result has the first one.
                        return vm.need_order();
                    }
                },
            };
            let attr = match attr {
                Attr::Text(url) if values == Values::ForGit && name == "url" => {
                    Attr::Text(fixed_git_url(&url).map_err(|why| vm.fail_reference(why))?)
                }
                attr => attr,
            };
            attrs.insert(name, attr);
            Ok(())
        })?;
        Ok(other.map_or(Ok(attrs), Err))
    }

    /// `file` is the path of the lock file, for the messages.
    pub(super) fn read_lock(&mut self, text: &[u8], file: &[u8]) -> Result<Lock, Failed> {
        let json = self.aside(|vm| match vm.from_json(text) {
            ERR => Err(vm.error.current.msg.as_bytes().to_vec()),
            json => Ok(json),
        });
        let json = match json {
            Ok(json) => json,
            Err(why) => {
                let msg = Msg::new("Could not parse '").bytes(file).text("': ").bytes(&why);
                return Err(self.failed(Class::Eval, msg));
            }
        };
        let version = self.member_named(json, "version").and_then(|version| self.heap.as_int(version)).unwrap_or(0);
        if !(5..=7).contains(&version) {
            let msg = Msg::new("lock file '").bytes(file).text(&format!("' has unsupported version {version}"));
            return Err(self.failed(Class::Eval, msg));
        }
        let root = self.member_named(json, "root").filter(|&root| self.heap.is_string(root));
        let nodes = self.member_named(json, "nodes").filter(|&nodes| self.is_set(nodes));
        let (Some(root), Some(nodes)) = (root, nodes) else { return Err(self.fail_lock("it has no nodes")) };
        let root = self.need_name(root)?;
        let lock = Lock { nodes, root };
        self.check_nodes(&lock)?;
        Ok(lock)
    }

    /// Each node that the root reaches must exist and have a content that is known.
    fn check_nodes(&mut self, lock: &Lock) -> Result<(), Failed> {
        let (mut open, mut seen) = (vec![lock.root], HashSet::new());
        while let Some(key) = open.pop() {
            if !seen.insert(key) {
                continue;
            }
            let name = shown(self.syms.text(key));
            let Some(node) = self.member(lock.nodes, key) else {
                return Err(self.fail_lock(&format!("it has no node '{name}'")));
            };
            if key != lock.root && !self.is_locked_node(node)? {
                return Err(self.fail_lock(&format!("node '{name}' has no 'narHash' or no 'parent'")));
            }
            // Nix checks a node, then its inputs. The first problem is the message.
            for (_, input) in self.inputs_of_node(node).into_iter().rev() {
                open.push(self.target(lock, input, 0)?);
            }
        }
        Ok(())
    }

    fn inputs_of_node(&mut self, node: Word) -> Vec<(Sym, Word)> {
        match self.member_named(node, "inputs") {
            Some(inputs) if self.is_set(inputs) => self.entries(inputs),
            _ => Vec::new(),
        }
    }

    fn is_locked_node(&mut self, node: Word) -> Result<bool, Failed> {
        let Some(locked) = self.member_named(node, "locked").filter(|&locked| self.is_set(locked)) else {
            return Ok(false);
        };
        let Ok(mut locked) = self.attrs_of(locked, Values::NoPaths)? else { return Ok(false) };
        // `FlakeRef::fromAttrs` takes it away first.
        locked.remove("dir");
        self.check_input(&mut locked)?;
        let is_relative = text_attr(&locked, "path").is_some_and(|path| !path.starts_with('/'));
        let is_locked = match text_attr(&locked, "type") {
            Some("path") if is_relative => self.member_named(node, "parent").is_some(),
            Some(_) => text_attr(&locked, "narHash").is_some(),
            None => false,
        };
        if is_locked {
            to_text(locked).map_err(|why| self.fail_reference(why))?;
        }
        Ok(is_locked)
    }

    /// The node for an input: its key, or a path of `follows` from the root.
    fn target(&mut self, lock: &Lock, input: Word, steps: usize) -> Result<Sym, Failed> {
        if self.heap.is_string(input) {
            return self.need_name(input);
        }
        if !self.heap.is_list(input) || steps > MAX_FOLLOWS {
            return Err(self.fail_lock("an input follows itself, or it is no input"));
        }
        let mut key = lock.root;
        for i in 0..self.length(input) {
            let name = self.need_name(self.heap.item(input, i))?;
            let node = self.member(lock.nodes, key).unwrap_or(NULL);
            let inputs = self.member_named(node, "inputs").unwrap_or(NULL);
            let Some(next) = self.member(inputs, name) else {
                let msg = format!("it has no input '{}' for a 'follows'", shown(self.syms.text(name)));
                return Err(self.fail_lock(&msg));
            };
            key = self.target(lock, next, steps + 1)?;
        }
        Ok(key)
    }

    /// Nix looks for an argument of `outputs` that is no input in its registry.
    pub(super) fn check_arguments(&mut self, lock: &Lock, outputs: Word) -> Result<(), Failed> {
        let Some((body, _)) = self.heap.lambda(outputs) else { return Ok(()) };
        let form = self.code.body(body).form;
        if form == NONE {
            return Ok(());
        }
        let root = self.member(lock.nodes, lock.root).unwrap_or(NULL);
        let inputs = self.member_named(root, "inputs").unwrap_or(NULL);
        for &name in self.code.form(form).names {
            if name != sym::SELF && self.member(inputs, name).is_none() {
                let msg = format!("the argument '{}' of 'outputs' is not in it", shown(self.syms.text(name)));
                return Err(self.fail_lock(&msg));
            }
        }
        Ok(())
    }

    /// The lock file must have what `flake.nix` says about the inputs of the root.
    pub(super) fn check_inputs(&mut self, lock: &Lock, inputs: Vec<Input>) -> Result<(), Failed> {
        let root = self.member(lock.nodes, lock.root).unwrap_or(NULL);
        self.check_inputs_of(lock, root, "", inputs)
    }

    fn check_inputs_of(&mut self, lock: &Lock, node: Word, above: &str, inputs: Vec<Input>) -> Result<(), Failed> {
        for Input { name, declared, inputs } in inputs {
            let place = format!("{above}{}", shown(self.syms.text(name)));
            let locked_inputs = self.member_named(node, "inputs").unwrap_or(NULL);
            let Some(locked) = self.member(locked_inputs, name) else {
                // Nix only warns about an override of an input that does not exist.
                if above.is_empty() {
                    return Err(self.fail_lock(&format!("input '{place}' is not in it")));
                }
                continue;
            };
            if let Some(expected) = self.difference(lock, locked, declared)? {
                return Err(self.fail_lock(&format!("input '{place}' {expected} in flake.nix")));
            }
            // An input that follows another one has no node.
            if self.heap.is_string(locked) {
                let key = self.need_name(locked)?;
                if let Some(child) = self.member(lock.nodes, key) {
                    self.check_inputs_of(lock, child, &format!("{place}/"), inputs)?;
                }
            }
        }
        Ok(())
    }

    /// What `flake.nix` has, if the lock file has another thing.
    fn difference(&mut self, lock: &Lock, locked: Word, declared: Declared) -> Result<Option<String>, Failed> {
        match declared {
            Declared::Unknown => Ok(None),
            Declared::Follows(path) => {
                let is_same = self.heap.items(locked).map(<[Word]>::to_vec).is_some_and(|found| {
                    found.len() == path.len() && found.iter().zip(&path).all(|(&x, y)| self.text_of(x) == y.as_bytes())
                });
                Ok((!is_same).then(|| format!("follows '{}'", path.join("/"))))
            }
            Declared::Reference(url, original) => {
                let expected = Some(format!("is '{url}'"));
                if !self.heap.is_string(locked) {
                    return Ok(expected);
                }
                let key = self.need_name(locked)?;
                let node = self.member(lock.nodes, key).unwrap_or(NULL);
                let Some(found) = self.member_named(node, "original").filter(|&found| self.is_set(found)) else {
                    return Ok(expected);
                };
                let is_same =
                    self.attrs_of(found, Values::NoPaths)?.is_ok_and(|found| normal(found) == normal(original));
                Ok(if is_same { None } else { expected })
            }
        }
    }

    #[cold]
    pub(super) fn fail_reference(&mut self, why: Refused) -> Failed {
        match why {
            Refused::Wrong(msg) => self.failed(Class::Eval, Msg::new(&msg)),
            Refused::Unsupported(what) => self.unsupported(&what),
        }
    }
}
