//! The checks of `flake.lock`. The sources in Nix are lockfile.cc, and `computeLocks` in flake.cc.
//!
//! A lock file is complete if Nix would use it as it is. Nix changes another one, and can need the network for it. This
//! evaluator refuses it. The lock file is the value of its JSON text here.

use std::collections::HashSet;

use super::reference::{Attr, Attrs, Refused, fixed_git_url, parse, text_attr, without_dir_parameter};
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
enum Declared {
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
        self.failed(Class::Unsupported, msg)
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
        for (name, cell) in self.entries(set) {
            let name = shown(self.syms.text(name));
            let value = self.forced(cell)?;
            let attr = match value {
                TRUE => Attr::Flag(true),
                FALSE => Attr::Flag(false),
                _ => match (self.heap.as_int(value), self.heap.is_string(value)) {
                    (Some(number), _) if number >= 0 => Attr::Int(number as u64),
                    (_, true) => Attr::Text(shown(self.text_of(value))),
                    _ if paths && self.heap.as_path(value).is_some() => Attr::Text(shown(self.text_of(value))),
                    _ => return Ok(Err(name)),
                },
            };
            let attr = match attr {
                Attr::Text(url) if values == Values::ForGit && name == "url" => {
                    Attr::Text(fixed_git_url(&url).map_err(|why| self.fail_reference(why))?)
                }
                attr => attr,
            };
            attrs.insert(name, attr);
        }
        Ok(Ok(attrs))
    }

    pub(super) fn read_lock(&mut self, text: &[u8]) -> Result<Lock, Failed> {
        let json = self.from_json(text);
        if json == ERR {
            self.trace("while reading the lock file of a flake", None);
            return Err(Failed);
        }
        let version = self.member_named(json, "version").and_then(|version| self.heap.as_int(version)).unwrap_or(0);
        if !(5..=7).contains(&version) {
            return Err(
                self.failed(Class::Eval, format!("the lock file of the flake has unsupported version {version}"))
            );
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
                return Err(self.fail_lock(&format!("node '{name}' has no 'narHash'")));
            }
            for (_, input) in self.inputs_of_node(node) {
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
        let Ok(locked) = self.attrs_of(locked, Values::NoPaths)? else { return Ok(false) };
        let is_relative = text_attr(&locked, "path").is_some_and(|path| !path.starts_with('/'));
        Ok(match text_attr(&locked, "type") {
            Some("path") if is_relative => true,
            Some(_) => text_attr(&locked, "narHash").is_some(),
            None => false,
        })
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
        for name in self.code.forms[form as usize].names.clone() {
            if name != sym::SELF && self.member(inputs, name).is_none() {
                let msg = format!("the argument '{}' of 'outputs' is not in it", shown(self.syms.text(name)));
                return Err(self.fail_lock(&msg));
            }
        }
        Ok(())
    }

    /// The lock file must have what `flake.nix` says about the inputs of the root.
    pub(super) fn check_inputs(&mut self, lock: &Lock, inputs: Word) -> Result<(), Failed> {
        let root = self.member(lock.nodes, lock.root).unwrap_or(NULL);
        self.check_inputs_of(lock, Some(root), "", inputs)
    }

    /// `node` is `None` below an input that follows another one.
    fn check_inputs_of(&mut self, lock: &Lock, node: Option<Word>, above: &str, inputs: Word) -> Result<(), Failed> {
        for (name, cell) in self.entries(inputs) {
            let place = format!("{above}{}", shown(self.syms.text(name)));
            if name == sym::SELF {
                if above.is_empty() {
                    continue;
                }
                return Err(self.failed(Class::Eval, "'self' input attribute not allowed"));
            }
            let input = self.need_set(cell)?;
            let declared = self.declared(&place, input)?;
            let below = self.member_named(input, "inputs");
            let Some(node) = node else { continue };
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
            if let Some(below) = below {
                let below = self.need_set(below)?;
                let child = if self.heap.is_string(locked) {
                    let key = self.need_name(locked)?;
                    self.member(lock.nodes, key)
                } else {
                    None
                };
                self.check_inputs_of(lock, child, &format!("{place}/"), below)?;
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

    /// `parseFlakeInput` in flake.cc
    fn declared(&mut self, place: &str, input: Word) -> Result<Declared, Failed> {
        let [url, follows, kind, is_flake] =
            ["url", "follows", "type", "flake"].map(|name| self.member_named(input, name));
        let is_flake = match is_flake {
            Some(cell) => self.need_bool(cell)?,
            None => true,
        };
        if let Some(follows) = follows {
            if url.is_some() || kind.is_some() {
                let msg = format!("flake input '{place}' has both a flake reference and a follows attribute");
                return Err(self.failed(Class::Eval, msg));
            }
            let path = self.need_plain_text(follows)?;
            let parts = shown(&path);
            return Ok(Declared::Follows(parts.split('/').filter(|part| !part.is_empty()).map(String::from).collect()));
        }
        if kind.is_some() {
            return self.declared_attrs(input);
        }
        let Some(url) = url else { return Ok(Declared::Unknown) };
        let url = self.forced(url)?;
        if !self.heap.is_string(url) {
            return Ok(Declared::Unknown);
        }
        let url = shown(self.text_of(url));
        match parse(&url, is_flake) {
            Ok(mut reference) => {
                self.read_input(&mut reference.input)?;
                if !reference.dir.is_empty() {
                    reference.input.insert("dir".into(), Attr::Text(reference.dir));
                }
                Ok(Declared::Reference(url, reference.input))
            }
            Err(Refused::Unsupported(_)) => Ok(Declared::Unknown),
            Err(Refused::Wrong(msg)) => Err(self.failed(Class::Eval, msg)),
        }
    }

    fn declared_attrs(&mut self, input: Word) -> Result<Declared, Failed> {
        let mut reference = Vec::new();
        for (name, cell) in self.entries(input) {
            if ![&b"flake"[..], b"inputs", b"follows"].contains(&self.syms.text(name)) {
                reference.push((name, cell));
            }
        }
        let reference = self.set_of(&mut reference, 0);
        let Ok(mut attrs) = self.attrs_of(reference, Values::NoPaths)? else { return Ok(Declared::Unknown) };
        if text_attr(&attrs, "dir") == Some("") {
            attrs.remove("dir");
        }
        let url = text_attr(&attrs, "url").unwrap_or("").to_string();
        let dir = attrs.remove("dir");
        if self.check_input(&mut attrs).is_err() {
            self.trace("while evaluating flake input", None);
            return Err(Failed);
        }
        attrs.extend(dir.map(|dir| ("dir".into(), dir)));
        Ok(Declared::Reference(url, attrs))
    }

    #[cold]
    pub(super) fn fail_reference(&mut self, why: Refused) -> Failed {
        match why {
            Refused::Wrong(msg) => self.failed(Class::Eval, Msg::new(&msg)),
            Refused::Unsupported(what) => self.unsupported(&what),
        }
    }
}
