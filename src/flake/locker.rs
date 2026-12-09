//! flake.cc:computeLocks: the lock of a set of declared inputs. An input
//! whose entry in the old lock still matches what is declared keeps it, with
//! its own inputs read from the old lock, so a lock that is up to date is
//! rebuilt without a fetch or an evaluation. Anything else is resolved,
//! fetched and hashed, and its `flake.nix` is read for its own inputs.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{fmt, fs, io, iter};

use serde_json::{Map, Value};

use crate::builtins::fetch::path_nar_hash;
use crate::builtins::fetch_git;
use crate::compile::ir::ParamIr;
use crate::eval::{Error as EvalError, ErrorKind, EvalConfig, EvalResult, Evaluator, Pos};
use crate::fetch;
use crate::flake::{flakeref, original_of};
use crate::runtime::{AttrsObj, Value as V};
use crate::source::lock::normal;
use crate::source::scm;
use crate::source::{self, AttrVal, Attrs, bool_attr, remote};
use crate::store::path::store_dir;
use crate::trace::Trace;
use crate::{log, sys, treestore};

type Json = Map<String, Value>;
type Path_ = Vec<String>;

/// The attributes of a `git` input that the locker reproduces. The lock
/// keeps them, as git.cc does; any other attribute is unsupported.
const GIT_ATTRS: &[&str] = &[
    "type",
    "url",
    "ref",
    "rev",
    "shallow",
    "submodules",
    "lfs",
    "exportIgnore",
    "allRefs",
    "name",
    "narHash",
    "verifyCommit",
    "keytype",
    "publicKey",
    "publicKeys",
];

/// Why there is no lock. `Unsupported`: Nix locks it and iets does not, so
/// classic mode hands the command to Nix.
#[derive(Debug)]
pub enum LockError {
    Failed(String),
    Unsupported(String),
}

impl LockError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            LockError::Failed(_) => ErrorKind::Eval,
            LockError::Unsupported(_) => ErrorKind::Unsupported,
        }
    }

    pub fn msg(&self) -> &str {
        match self {
            LockError::Failed(m) | LockError::Unsupported(m) => m,
        }
    }

    /// The same error, its message after `what`.
    fn under(self, what: &str) -> LockError {
        match self {
            LockError::Failed(m) => LockError::Failed(format!("{what}: {m}")),
            LockError::Unsupported(m) => LockError::Unsupported(format!("{what}: {m}")),
        }
    }
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.msg())
    }
}

impl From<String> for LockError {
    fn from(m: String) -> LockError {
        LockError::Failed(m)
    }
}

impl From<&str> for LockError {
    fn from(m: &str) -> LockError {
        LockError::Failed(m.to_string())
    }
}

impl From<Box<EvalError>> for LockError {
    fn from(e: Box<EvalError>) -> LockError {
        match e.kind {
            ErrorKind::Unsupported => LockError::Unsupported(e.msg),
            _ => LockError::Failed(e.msg),
        }
    }
}

/// Writes `lock` to `target` when it differs from what is there, with the
/// newline flake.cc ends the file with, and says whether it wrote. A flake
/// without inputs gets no file. `in_git`: the flake is in a Git working
/// tree, where git.cc:putFile makes the new file known to Git, or the
/// tree of the next evaluation would not have it. As in Nix, the file is
/// written in place, and a failed `git add` is an error after the write.
pub fn write(target: &Path, lock: &[u8], in_git: bool) -> io::Result<bool> {
    let mut text = lock.to_vec();
    text.push(b'\n');
    let old = fs::read(target).ok();
    let inputs = serde_json::from_slice::<Value>(lock)
        .ok()
        .and_then(|v| Some(v["nodes"][v["root"].as_str()?]["inputs"].as_object()?.len()));
    if old.as_deref() == Some(&text[..]) || (old.is_none() && inputs.unwrap_or(0) == 0) {
        return Ok(false);
    }
    let verb = ["creating", "updating"][usize::from(old.is_some())];
    log::line(&format!(
        "warning: {verb} lock file \"{}\"",
        target.display()
    ));
    fs::write(target, &text)?;
    if in_git && let (Some(dir), Some(name)) = (target.parent(), target.file_name()) {
        let git = |args: &[&str], errors: Stdio| {
            let mut c = Command::new(sys::program(OsStr::new("git")));
            c.arg("-C").arg(dir).args(args).arg(name);
            c.stdout(Stdio::null()).stderr(errors).status()
        };
        if !git(&["check-ignore", "--quiet", "--"], Stdio::null())?.success() {
            let added = git(&["add", "--intent-to-add", "--"], Stdio::inherit())?;
            if !added.success() {
                return Err(io::Error::other(format!(
                    "'git add --intent-to-add' failed ({added})"
                )));
            }
        }
    }
    Ok(true)
}

/// fetchers.cc:Input::isLocked of a lock's `locked` attributes.
fn is_locked(locked: &Value) -> bool {
    match locked["type"].as_str() {
        Some("git" | "github" | "gitlab" | "sourcehut" | "hg") => locked.get("rev").is_some(),
        _ => locked.get("narHash").is_some(),
    }
}

/// path.cc:isRelative: a `path` input that names no absolute path.
fn is_relative(input: &Json) -> bool {
    input.get("type").and_then(Value::as_str) == Some("path")
        && input
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|p| !p.starts_with('/'))
}

/// lockfile.cc:isUnlocked: the name of an input whose lock does not fix
/// its content, such as a Git working tree with changes. A relative path
/// is part of its parent's tree, which fixes it.
pub fn unlocked_input(lock: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(lock).ok()?;
    let root = v["root"].as_str()?;
    let nodes = v["nodes"].as_object()?;
    let unlocked =
        |locked: &Value| !is_locked(locked) && !locked.as_object().is_some_and(is_relative);
    let mut found = nodes
        .iter()
        .filter(|(name, node)| *name != root && unlocked(&node["locked"]));
    found.next().map(|(name, _)| name.clone())
}

#[derive(Clone, Debug)]
pub enum Want {
    /// An input path from the root.
    Follows(Path_),
    /// The `original` of the reference.
    Ref(Json),
    None,
}

#[derive(Clone, Debug)]
pub struct Decl {
    pub want: Want,
    pub flake: bool,
    pub inputs: BTreeMap<String, Decl>,
}

#[derive(Clone, Debug)]
pub enum Update {
    Nothing,
    All,
    Only(Vec<Path_>),
}

pub struct Options {
    pub update: Update,
    /// Lock an absolute `path:` input as it is named, without a `narHash`:
    /// the tree is read where it is, so it never goes stale.
    pub unlocked_paths: bool,
    /// The directory a relative `path:` input of the root is relative to.
    pub base: PathBuf,
    /// Resolve an `indirect` input through the flake registries. An
    /// evaluation does not: its answer would follow from this machine.
    pub registry: bool,
}

enum Edge {
    Node(usize),
    Follows(Path_),
}

struct Node {
    original: Json,
    locked: Json,
    flake: bool,
    parent: Option<Value>,
    inputs: BTreeMap<String, Edge>,
}

struct OldLock {
    nodes: Json,
    root: String,
}

impl OldLock {
    /// `unlocked`: a node may name a tree that its lock does not fix.
    fn parse(bytes: &[u8], unlocked: bool) -> Result<OldLock, LockError> {
        let v: Value =
            serde_json::from_slice(bytes).map_err(|e| format!("cannot parse a lock: {e}"))?;
        let lock = OldLock {
            nodes: v["nodes"].as_object().cloned().unwrap_or_default(),
            root: v["root"].as_str().unwrap_or("root").to_string(),
        };
        // lockfile.cc:LockedNode: a NAR hash checks a tree all the same
        let loose = |n: &Value| {
            let l = &n["locked"];
            l.is_object()
                && !is_locked(l)
                && l.get("narHash").is_none()
                && !l.as_object().is_some_and(is_relative)
        };
        let found = lock
            .nodes
            .iter()
            .find(|(k, n)| **k != lock.root && loose(n));
        if let Some((_, n)) = found.filter(|_| !unlocked) {
            return Err(LockError::Failed(format!(
                "Lock file contains unlocked input '{}'. Use '--allow-dirty-locks' to accept this lock file.",
                n["locked"]
            )));
        }
        Ok(lock)
    }

    fn node(&self, key: &str) -> Option<&Json> {
        self.nodes.get(key)?.as_object()
    }
}

/// A node of an old lock: the project's own, or the `flake.lock` of an
/// input that was fetched, whose `follows` are relative to `prefix`.
#[derive(Clone)]
struct OldRef {
    lock: usize,
    key: String,
    prefix: Path_,
}

/// What a flake sets for an input of its inputs (`inputs.a.inputs.b`).
/// `at` is the input path of that flake and `dir` its directory: a
/// relative path is read from there, and `at` is its `parent`.
struct Override {
    want: Want,
    at: Path_,
    dir: Option<PathBuf>,
}

pub struct Locker<'a> {
    opts: &'a Options,
    locks: Vec<OldLock>,
    nodes: Vec<Node>,
    overrides: BTreeMap<Path_, Override>,
    /// `--override-input`: what is fetched in place of an input. The lock
    /// keeps the `original` that `flake.nix` declares.
    cli: BTreeMap<Path_, Json>,
    /// The references of the flakes being locked, from the root down.
    parents: Vec<Json>,
    cfg: EvalConfig,
    ev: Option<Evaluator>,
    registry: Option<Vec<remote::RegistryEntry>>,
    /// Whether anything was fetched: a lock built from the old one alone.
    pub fetched: bool,
}

impl<'a> Locker<'a> {
    pub fn new(
        cfg: EvalConfig,
        opts: &'a Options,
        old: Option<&[u8]>,
    ) -> Result<Locker<'a>, LockError> {
        let locks = match old {
            None => Vec::new(),
            Some(bytes) => vec![OldLock::parse(bytes, opts.unlocked_paths)?],
        };
        Ok(Locker {
            opts,
            locks,
            nodes: Vec::new(),
            overrides: BTreeMap::new(),
            cli: BTreeMap::new(),
            parents: Vec::new(),
            cfg,
            ev: None,
            registry: None,
            fetched: false,
        })
    }

    fn ev(&mut self) -> &mut Evaluator {
        let cfg = &self.cfg;
        self.ev.get_or_insert_with(|| cfg.clone().build())
    }

    /// The lock of `inputs`, the root's declared inputs, as Nix writes it.
    pub fn lock(mut self, inputs: BTreeMap<String, Decl>) -> Result<(String, bool), LockError> {
        self.nodes.push(Node {
            original: Json::new(),
            locked: Json::new(),
            flake: true,
            parent: None,
            inputs: BTreeMap::new(),
        });
        // flake.cc:lockFlake: an update of all inputs recreates the lock,
        // but the inputs still come with their own locks
        let recreate = matches!(self.opts.update, Update::All);
        let old_root = self.locks.first().filter(|_| !recreate).map(|o| OldRef {
            lock: 0,
            key: o.root.clone(),
            prefix: Vec::new(),
        });
        let base = Some(self.opts.base.clone());
        self.compute(0, inputs, Vec::new(), old_root, base)?;
        let fetched = self.fetched;
        Ok((render(&self.nodes), fetched))
    }

    /// [`Locker::lock`] of the inputs that the `flake.nix` in `dir` declares.
    /// `overrides` are `--override-input` pairs: an input path and what
    /// stands in for it.
    pub fn lock_flake(
        mut self,
        dir: &Path,
        overrides: Vec<(Path_, Json)>,
    ) -> Result<(String, bool), LockError> {
        let decls = self.flake_inputs(&dir.join("flake.nix"), &Vec::new())?;
        self.cli.extend(overrides);
        self.lock(decls)
    }

    /// flake.cc: an input named for an update is not kept from any old
    /// lock, its parent's or its own.
    fn must_update(&self, path: &[String]) -> bool {
        matches!(&self.opts.update, Update::Only(ps) if ps.iter().any(|p| p == path))
    }

    /// flake.cc:addOverrides of `nested`, the inputs that the flake at `at`,
    /// in `dir`, sets for its input `path`. The first one set stays.
    fn add_overrides(
        &mut self,
        path: &Path_,
        nested: &BTreeMap<String, Decl>,
        at: &Path_,
        dir: Option<&Path>,
    ) {
        for (k, d) in nested {
            let mut p = path.clone();
            p.push(k.clone());
            if !matches!(d.want, Want::None) {
                self.overrides.entry(p.clone()).or_insert_with(|| Override {
                    want: d.want.clone(),
                    at: at.clone(),
                    dir: dir.map(Path::to_path_buf),
                });
            }
            self.add_overrides(&p, &d.inputs, at, dir);
        }
    }

    /// `node`'s inputs from `decls`. `old` is the node's entry in the old
    /// lock, `dir` the directory of its flake, for relative paths: `None`
    /// for a node kept from an old lock, which has no tree here.
    fn compute(
        &mut self,
        node: usize,
        decls: BTreeMap<String, Decl>,
        prefix: Path_,
        old: Option<OldRef>,
        dir: Option<PathBuf>,
    ) -> Result<(), LockError> {
        for (name, d) in &decls {
            let mut p = prefix.clone();
            p.push(name.clone());
            self.add_overrides(&p, &d.inputs, &prefix, dir.as_deref());
        }
        for (name, decl) in decls {
            let mut path = prefix.clone();
            path.push(name.clone());
            let forced = self.cli.get(&path).cloned();
            // flake.cc:computeLocks: an override, the command line's first,
            // stands for the declaration, which keeps its `flake`
            let (want, at, base) = match (&forced, self.overrides.get(&path)) {
                (Some(r), _) => (Want::Ref(r.clone()), None, Some(self.opts.base.clone())),
                (None, Some(o)) => (o.want.clone(), Some(o.at.clone()), o.dir.clone()),
                (None, None) => (decl.want.clone(), Some(prefix.clone()), dir.clone()),
            };
            let flake = decl.flake;
            let target = match want {
                Want::Follows(p) => {
                    self.nodes[node].inputs.insert(name, Edge::Follows(p));
                    continue;
                }
                Want::Ref(o) => o,
                Want::None => indirect(&name),
            };
            let original = match (&forced, decl.want) {
                (Some(_), Want::Ref(o)) => o,
                _ => target.clone(),
            };
            let parent = at.filter(|_| is_relative(&target));
            let old_child = old.as_ref().filter(|_| forced.is_none()).and_then(|r| {
                let o = &self.locks[r.lock];
                let key = o
                    .node(&r.key)?
                    .get("inputs")?
                    .get(&name)?
                    .as_str()?
                    .to_string();
                let child = o.node(&key)?;
                let same = child.get("original").and_then(Value::as_object).map(normal)
                    == Some(normal(&target));
                let same_flake =
                    child.get("flake").and_then(Value::as_bool).unwrap_or(true) == flake;
                // as the old lock has it: an input's own lock names a parent
                // from its own root, so Nix locks that input again
                let old_parent = child.get("parent").and_then(Value::as_array).map(|a| {
                    let names = a.iter().filter_map(Value::as_str);
                    names.map(str::to_owned).collect::<Path_>()
                });
                let same_parent = old_parent == parent;
                (same && same_flake && same_parent && child.get("locked").is_some()).then(|| {
                    OldRef {
                        lock: r.lock,
                        key,
                        prefix: r.prefix.clone(),
                    }
                })
            });
            if let Some(r) = old_child.filter(|_| !self.must_update(&path)) {
                let o = &self.locks[r.lock];
                let child = o.node(&r.key).expect("checked above");
                let mut sub = BTreeMap::new();
                for (k, spec) in child
                    .get("inputs")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                {
                    let d = match spec {
                        Value::Array(p) => Decl {
                            want: Want::Follows(
                                r.prefix
                                    .iter()
                                    .cloned()
                                    .chain(p.iter().filter_map(|s| s.as_str().map(str::to_owned)))
                                    .collect(),
                            ),
                            flake: true,
                            inputs: BTreeMap::new(),
                        },
                        Value::String(n) => match o.node(n) {
                            Some(c) => Decl {
                                want: Want::Ref(
                                    c.get("original")
                                        .and_then(Value::as_object)
                                        .cloned()
                                        .unwrap_or_default(),
                                ),
                                flake: c.get("flake").and_then(Value::as_bool).unwrap_or(true),
                                inputs: BTreeMap::new(),
                            },
                            None => continue,
                        },
                        _ => continue,
                    };
                    sub.insert(k.clone(), d);
                }
                let idx = self.nodes.len();
                self.nodes.push(Node {
                    original: child
                        .get("original")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                    locked: child
                        .get("locked")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                    flake,
                    parent: child.get("parent").cloned(),
                    inputs: BTreeMap::new(),
                });
                self.nodes[node].inputs.insert(name, Edge::Node(idx));
                self.compute(idx, sub, path, Some(r), None)?;
                continue;
            }
            // flake.cc: a flake from the command line may name any registry
            let all = forced.is_some() && flake;
            let (locked, tree) = self.fetch(&target, &path, base.as_deref(), all)?;
            self.fetched = true;
            let subdir = locked.get("dir").and_then(Value::as_str).unwrap_or("");
            let flake_dir = tree.join(subdir);
            if flake && self.parents.contains(&target) {
                return Err(LockError::Failed(format!(
                    "found circular import of flake '{}'",
                    ref_string(&target)
                )));
            }
            let mut deps = None;
            let sub = if flake {
                if let Some(bytes) = read_tree_file(&flake_dir.join("flake.lock")) {
                    let l = OldLock::parse(&bytes, self.opts.unlocked_paths)?;
                    deps = Some(OldRef {
                        lock: self.locks.len(),
                        key: l.root.clone(),
                        prefix: path.clone(),
                    });
                    self.locks.push(l);
                }
                self.flake_inputs(&flake_dir.join("flake.nix"), &path)?
            } else {
                BTreeMap::new()
            };
            let idx = self.nodes.len();
            self.nodes.push(Node {
                original,
                locked,
                flake,
                parent: parent.map(|p| p.into_iter().map(Value::from).collect()),
                inputs: BTreeMap::new(),
            });
            self.nodes[node].inputs.insert(name, Edge::Node(idx));
            self.parents.push(target);
            self.compute(idx, sub, path, deps, Some(flake_dir))?;
            self.parents.pop();
        }
        Ok(())
    }

    fn registry(&mut self) -> &[remote::RegistryEntry] {
        if self.registry.is_none() {
            let r = remote::flake_registry(self.ev());
            self.registry = Some(r);
        }
        self.registry.as_deref().unwrap_or(&[])
    }

    /// registry.cc:lookupInRegistries: the reference an `indirect` one
    /// stands for, with its `ref` and `rev` carried over. `all`: every
    /// registry, else only the global one, as flake.cc reads an input.
    fn resolve(&mut self, original: &Json, all: bool) -> Result<Json, LockError> {
        let id = original.get("id").and_then(Value::as_str).unwrap_or("");
        if !self.opts.registry {
            return Err(LockError::Unsupported(format!(
                "input '{id}' is a flake registry name, which iets does not look up in an evaluation; write a full flake reference, or lock it with nix flake lock"
            )));
        }
        let found = self.registry().iter().find(|e| {
            let from = &e.from;
            (all || e.global)
                && match e.exact {
                    true => from == original,
                    false => {
                        from.get("id").and_then(Value::as_str) == Some(id)
                            && ["ref", "rev"]
                                .iter()
                                .all(|k| from.get(*k).is_none_or(|v| original.get(*k) == Some(v)))
                    }
                }
        });
        let Some(e) = found else {
            return Err(LockError::Failed(format!(
                "cannot find flake 'flake:{id}' in the flake registries"
            )));
        };
        if e.to.get("type").and_then(Value::as_str) == Some("indirect") {
            return Err(LockError::Unsupported(format!(
                "the registry entry of 'flake:{id}' names another registry entry"
            )));
        }
        let mut to = e.to.clone();
        for k in ["ref", "rev"] {
            if !e.exact
                && e.from.get(k).is_none()
                && let Some(v) = original.get(k)
            {
                to.insert(k.into(), v.clone());
            }
        }
        Ok(to)
    }

    /// The `locked` of `original` and the directory its tree is readable
    /// at. `base` is the directory a relative path is read from, and
    /// `all_registries` says where a name is looked up (`resolve`).
    fn fetch(
        &mut self,
        original: &Json,
        path: &[String],
        base: Option<&Path>,
        all_registries: bool,
    ) -> Result<(Json, PathBuf), LockError> {
        let shown = path.join("/");
        let ty = original.get("type").and_then(Value::as_str).unwrap_or("");
        let resolved = if ty == "indirect" {
            self.resolve(original, all_registries)?
        } else {
            original.clone()
        };
        let dir = resolved.get("dir").cloned();
        let mut attrs: Attrs = resolved
            .iter()
            .filter(|(k, _)| *k != "dir")
            .filter_map(|(k, v)| Some((k.clone(), json_attr(v)?)))
            .collect();
        let get = |a: &Attrs, k: &str| match a.get(k) {
            Some(AttrVal::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let pos = Pos::NONE;
        let err =
            |e: Box<EvalError>| LockError::from(e).under(&format!("cannot lock input '{shown}'"));
        let ty = get(&attrs, "type").unwrap_or_default();
        let declared = get(&attrs, "narHash");
        let (mut locked, tree): (Json, PathBuf) = match ty.as_str() {
            "github" | "gitlab" | "sourcehut" => {
                if get(&attrs, "rev").is_none() {
                    let ev = self.ev();
                    let (url, headers) = remote::forge_git_url(ev, &attrs)
                        .map_err(|e| format!("cannot lock input '{shown}': {e}"))?;
                    let refs = remote::ls_remote(ev, &url, &headers)
                        .map_err(|e| format!("cannot lock input '{shown}': {e}"))?;
                    let want = get(&attrs, "ref");
                    let (rev, _) = remote::pick_ref(&refs, want.as_deref()).ok_or_else(|| {
                        format!(
                            "cannot lock input '{shown}': {url} has no ref '{}'",
                            want.as_deref().unwrap_or("HEAD")
                        )
                    })?;
                    attrs.insert("rev".into(), AttrVal::Str(rev));
                }
                attrs.remove("ref");
                let (sp, hash, newest, _) =
                    remote::fetch_unlocked_tarball(self.ev(), &attrs, pos).map_err(err)?;
                let mut l: Json = attrs
                    .iter()
                    .map(|(k, v)| (k.clone(), attr_value(v)))
                    .collect();
                l.insert("narHash".into(), hash.to_sri().into());
                l.insert("lastModified".into(), newest.into());
                (l, PathBuf::from(sp.to_full_string()))
            }
            "file" => {
                let (sp, hash, _, _) =
                    remote::fetch_unlocked_tarball(self.ev(), &attrs, pos).map_err(err)?;
                let mut l: Json = attrs
                    .iter()
                    .map(|(k, v)| (k.clone(), attr_value(v)))
                    .collect();
                l.insert("narHash".into(), hash.to_sri().into());
                (l, PathBuf::from(sp.to_full_string()))
            }
            "tarball" => {
                let (sp, hash, newest, link) =
                    remote::fetch_unlocked_tarball(self.ev(), &attrs, pos).map_err(err)?;
                // tarball.cc:getAccessor: the immutable URL a server names
                // is the input
                let input = match link {
                    Some(u) => remote::immutable_input(&u)
                        .map_err(|e| format!("cannot lock input '{shown}': {e}"))?,
                    None => attrs.clone(),
                };
                let mut l: Json = input
                    .iter()
                    .map(|(k, v)| (k.clone(), attr_value(v)))
                    .collect();
                l.insert("narHash".into(), hash.to_sri().into());
                if newest != 0 {
                    l.entry("lastModified").or_insert(newest.into());
                }
                (l, PathBuf::from(sp.to_full_string()))
            }
            "git" => {
                let url = get(&attrs, "url")
                    .ok_or_else(|| format!("cannot lock input '{shown}': no 'url'"))?;
                if let Some(k) = attrs.keys().find(|k| !GIT_ATTRS.contains(&k.as_str())) {
                    return Err(LockError::Unsupported(format!(
                        "cannot lock input '{shown}': iets does not lock a Git input with '{k}'"
                    )));
                }
                if bool_attr(&attrs, "submodules") == Some(true)
                    && bool_attr(&attrs, "exportIgnore") == Some(true)
                {
                    return Err(LockError::Unsupported(format!(
                        "cannot lock input '{shown}': exportIgnore and submodules are not supported together yet"
                    )));
                }
                let want_rev = get(&attrs, "rev");
                let want_ref = get(&attrs, "ref");
                let git = scm::named("git").ok_or("iets knows no git")?;
                let (root, rev, locked_ref) = match url.strip_prefix("file://") {
                    Some(local) => {
                        let root = PathBuf::from(local);
                        if want_rev.is_none() && want_ref.is_none() && remote::git_dirty(&root) {
                            return Err(LockError::Unsupported(format!(
                                "cannot lock input '{shown}': the Git tree '{local}' is dirty"
                            )));
                        }
                        let rev = match &want_rev {
                            Some(r) => r.clone(),
                            None => git
                                .resolve(
                                    &Trace::default(),
                                    &root,
                                    want_ref.as_deref().unwrap_or("HEAD"),
                                )?
                                .ok_or_else(|| {
                                    format!("cannot lock input '{shown}': no such ref")
                                })?,
                        };
                        // git.cc: a ref is locked as it is written; without
                        // one it is what HEAD names, or `HEAD` beside a rev
                        let locked_ref = match (&want_ref, &want_rev) {
                            (Some(r), _) => r.clone(),
                            (None, Some(_)) => "HEAD".into(),
                            (None, None) => remote::git_head_ref(&root),
                        };
                        (root, rev, locked_ref)
                    }
                    None => {
                        let want = fetch::git::Want {
                            url: &url,
                            rev: want_rev.as_deref(),
                            r#ref: want_ref.as_deref(),
                            all_refs: bool_attr(&attrs, "allRefs").unwrap_or(false),
                            local_ok: false,
                            refresh: true,
                        };
                        let got = fetch::git::open(&want)
                            .map_err(|e| format!("cannot lock input '{shown}': {e}"))?;
                        (got.repo, got.rev, got.r#ref)
                    }
                };
                let mut args = attrs.clone();
                for k in ["type", "url", "narHash"] {
                    args.remove(k);
                }
                args.insert("rev".into(), AttrVal::Str(rev.clone()));
                let tree = fetch_git::from_commit(self.ev(), &args, &url, Some(&root), pos)
                    .map_err(err)?;
                let mut l: Json = attrs
                    .iter()
                    .map(|(k, v)| (k.clone(), attr_value(v)))
                    .collect();
                for k in ["lastModified", "narHash"] {
                    if let Some(v) = tree.attrs.get(k) {
                        l.insert(k.into(), attr_value(v));
                    }
                }
                l.insert("ref".into(), locked_ref.into());
                if bool_attr(&attrs, "shallow") != Some(true) {
                    l.insert("revCount".into(), git.rev_count(&root, &rev)?.into());
                }
                l.insert("rev".into(), rev.into());
                (l, PathBuf::from(tree.path.to_full_string()))
            }
            "path" => {
                let p = get(&attrs, "path")
                    .ok_or_else(|| format!("cannot lock input '{shown}': no 'path'"))?;
                let at = PathBuf::from(&p);
                if is_relative(&resolved) {
                    let Some(base) = base else {
                        return Err(LockError::Unsupported(format!(
                            "cannot lock input '{shown}': it is relative to an input that iets kept from the old lock without its tree"
                        )));
                    };
                    let l = attrs
                        .iter()
                        .map(|(k, v)| (k.clone(), attr_value(v)))
                        .collect();
                    (l, base.join(&p))
                } else if self.opts.unlocked_paths {
                    let l = attrs
                        .iter()
                        .map(|(k, v)| (k.clone(), attr_value(v)))
                        .collect();
                    (l, at)
                } else {
                    let Ok((hash, mtime)) = path_nar_hash(self.ev(), &p, None, pos).map_err(err)?
                    else {
                        unreachable!("no hash was expected")
                    };
                    let mut l: Json = attrs
                        .iter()
                        .map(|(k, v)| (k.clone(), attr_value(v)))
                        .collect();
                    l.insert("narHash".into(), hash.to_sri().into());
                    l.insert("lastModified".into(), mtime.into());
                    (l, at)
                }
            }
            other => {
                return Err(LockError::Unsupported(format!(
                    "cannot lock input '{shown}': iets cannot lock a '{other}' input"
                )));
            }
        };
        // fetchers.cc:Input::checkLocks
        let got = locked.get("narHash").and_then(Value::as_str);
        if let (Some(want), Some(got)) = (declared, got) {
            let want = source::parse_nar_hash(&want)
                .map_err(|e| format!("cannot lock input '{shown}': {e}"))?
                .to_sri();
            if want != got {
                return Err(LockError::Failed(format!(
                    "NAR hash mismatch in input '{shown}', expected '{want}' but got '{got}'"
                )));
            }
        }
        if let Some(d) = dir {
            locked.insert("dir".into(), d);
        }
        Ok((locked, tree))
    }

    /// The inputs `flake.nix` declares, its `outputs` formals included.
    fn flake_inputs(
        &mut self,
        flake_nix: &Path,
        at: &Path_,
    ) -> Result<BTreeMap<String, Decl>, LockError> {
        let at = at.clone();
        let p = flake_nix.as_os_str().as_encoded_bytes().to_vec();
        let ev = self.ev();
        let r = (|| {
            let pos = Pos::NONE;
            let v = ev.eval_file(&p, pos)?;
            let attrs = ev.force_attrs(v, pos, "while evaluating flake.nix")?;
            let mut out = BTreeMap::new();
            if let Some(a) = attrs.get(ev.sym(b"inputs")) {
                let a = ev.force_attrs(
                    a.cell.get(),
                    pos,
                    "while evaluating the 'inputs' of flake.nix",
                )?;
                out = decls_of(ev, a, &at, true)?;
            }
            if let Some(o) = attrs.get(ev.sym(b"outputs")) {
                let o = ev.force(o.cell.get())?;
                if let V::Lambda(l) = o.view()
                    && let ParamIr::Formals { formals, .. } = &l.lam.param
                {
                    for f in formals.iter() {
                        let name = String::from_utf8_lossy(ev.interner.name(f.sym)).into_owned();
                        if name != "self" && !out.contains_key(&name) {
                            // flake.cc:readFlake: a formal is a reference, `flake:NAME`
                            let want = Want::Ref(indirect(&name));
                            let inputs = BTreeMap::new();
                            out.insert(
                                name,
                                Decl {
                                    want,
                                    flake: true,
                                    inputs,
                                },
                            );
                        }
                    }
                }
            }
            Ok::<_, Box<EvalError>>(out)
        })();
        r.map_err(|e| {
            LockError::from(e).under(&format!(
                "cannot read the inputs of '{}'",
                flake_nix.display()
            ))
        })
    }
}

/// flake.cc:parseFlakeInputs. `top`: the `inputs` of `flake.nix`, where
/// `self` sets attributes of the flake's own tree and is no input.
fn decls_of(
    ev: &mut Evaluator,
    a: &'static AttrsObj,
    base: &Path_,
    top: bool,
) -> EvalResult<BTreeMap<String, Decl>> {
    let pos = Pos::NONE;
    let mut out = BTreeMap::new();
    for i in a.iter() {
        let name = String::from_utf8_lossy(ev.interner.name(i.sym)).into_owned();
        if name == "self" {
            if top {
                continue;
            }
            return Err(EvalError::boxed(
                ErrorKind::Eval,
                "'self' input attribute not allowed",
                pos,
            ));
        }
        let d = ev.force_attrs(i.cell.get(), pos, "while evaluating a flake input")?;
        out.insert(name, decl_of(ev, d, base)?);
    }
    Ok(out)
}

fn decl_of(ev: &mut Evaluator, d: &'static AttrsObj, base: &Path_) -> EvalResult<Decl> {
    let pos = Pos::NONE;
    let mut want = Want::None;
    let mut flake = true;
    let mut inputs = BTreeMap::new();
    let mut fields = Json::new();
    let mut url = None;
    for i in d.iter() {
        let k = String::from_utf8_lossy(ev.interner.name(i.sym)).into_owned();
        let v = i.cell.get();
        match k.as_str() {
            "url" => {
                let s = ev.force_string_no_ctx(v, pos, "while evaluating a flake input's url")?;
                url = Some(String::from_utf8_lossy(s).into_owned());
            }
            "follows" => {
                let s = ev.force_string_no_ctx(v, pos, "while evaluating a follows attribute")?;
                let mut p = base.clone();
                p.extend(
                    String::from_utf8_lossy(s)
                        .split('/')
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
                want = Want::Follows(p);
            }
            "flake" => {
                if let V::Bool(b) = ev.force(v)?.view() {
                    flake = b;
                }
            }
            "inputs" => {
                let a = ev.force_attrs(v, pos, "while evaluating the 'inputs' of a flake input")?;
                inputs = decls_of(ev, a, base, false)?;
            }
            _ => {
                let jv = match ev.force(v)?.view() {
                    V::Bool(b) => Value::Bool(b),
                    V::Int(n) => Value::from(n),
                    V::String(s) => Value::String(String::from_utf8_lossy(s.bytes).into_owned()),
                    _ => continue,
                };
                // flakeref.cc:toAttrs leaves out an empty `dir`
                if k == "dir" && jv == "" {
                    continue;
                }
                fields.insert(k, jv);
            }
        }
    }
    // flake.cc:parseFlakeInput: with a `type`, `url` is one of its attributes
    if matches!(want, Want::None) && fields.contains_key("type") {
        // git.cc:inputFromAttrs stores the url that fixGitURL gives
        let url = match fields.get("type").and_then(Value::as_str) {
            Some("git") => url.map(|u| flakeref::fix_git_url(&u).unwrap_or(u)),
            _ => url,
        };
        fields.extend(url.map(|u| ("url".to_string(), Value::String(u))));
        want = Want::Ref(fields);
    } else if matches!(want, Want::None)
        && let Some(o) = url.and_then(|u| original_of(&u, flake).ok())
    {
        want = Want::Ref(o);
    }
    Ok(Decl {
        want,
        flake,
        inputs,
    })
}

/// The `original` of an input named `name` and nothing else: `flake:NAME`.
fn indirect(name: &str) -> Json {
    let mut o = Json::new();
    o.insert("id".into(), name.into());
    o.insert("type".into(), "indirect".into());
    o
}

/// A reference as flakeref.cc:to_string writes it, for messages.
fn ref_string(r: &Json) -> String {
    let attrs: Attrs = r
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), json_attr(v)?)))
        .collect();
    flakeref::attrs_to_string(attrs).unwrap_or_else(|_| Value::Object(r.clone()).to_string())
}

fn json_attr(v: &Value) -> Option<AttrVal> {
    match v {
        Value::String(s) => Some(AttrVal::Str(s.clone())),
        Value::Bool(b) => Some(AttrVal::Bool(*b)),
        Value::Number(n) => n.as_u64().map(AttrVal::Int),
        _ => None,
    }
}

fn attr_value(v: &AttrVal) -> Value {
    match v {
        AttrVal::Str(s) => Value::String(s.clone()),
        AttrVal::Bool(b) => Value::Bool(*b),
        AttrVal::Int(n) => Value::from(*n),
    }
}

/// lockfile.cc:LockFile::toJSON, printed as nlohmann's `dump(2)`: nodes are
/// named depth first in input order, a taken name gets `_2`, `_3`, ...
fn render(nodes: &[Node]) -> String {
    fn name(
        nodes: &[Node],
        i: usize,
        key: String,
        names: &mut BTreeMap<usize, String>,
        taken: &mut BTreeSet<String>,
        out: &mut Json,
    ) -> String {
        if let Some(k) = names.get(&i) {
            return k.clone();
        }
        let mut key = key;
        if !taken.insert(key.clone()) {
            for n in 2.. {
                let k = format!("{key}_{n}");
                if taken.insert(k.clone()) {
                    key = k;
                    break;
                }
            }
        }
        names.insert(i, key.clone());
        let node = &nodes[i];
        let mut n = Json::new();
        if !node.inputs.is_empty() {
            let mut inputs = Json::new();
            for (k, e) in &node.inputs {
                let v = match e {
                    Edge::Node(c) => Value::String(name(nodes, *c, k.clone(), names, taken, out)),
                    Edge::Follows(p) => Value::Array(p.iter().map(|s| s.clone().into()).collect()),
                };
                inputs.insert(k.clone(), v);
            }
            n.insert("inputs".into(), Value::Object(inputs));
        }
        if i != 0 {
            n.insert("locked".into(), Value::Object(node.locked.clone()));
            n.insert("original".into(), Value::Object(node.original.clone()));
            if !node.flake {
                n.insert("flake".into(), Value::Bool(false));
            }
            if let Some(p) = &node.parent {
                n.insert("parent".into(), p.clone());
            }
        }
        out.insert(key.clone(), Value::Object(n));
        key
    }
    let mut out = Json::new();
    let root = name(
        nodes,
        0,
        "root".into(),
        &mut BTreeMap::new(),
        &mut BTreeSet::new(),
        &mut out,
    );
    let mut top = Json::new();
    top.insert("nodes".into(), Value::Object(out));
    top.insert("root".into(), Value::String(root));
    top.insert("version".into(), Value::from(7));
    let mut s = String::new();
    dump(&Value::Object(top), 0, &mut s);
    s
}

/// nlohmann's `dump(2)`: keys sorted, two spaces a level, `": "`.
fn dump(v: &Value, level: usize, s: &mut String) {
    let pad = |s: &mut String, l: usize| s.extend(iter::repeat_n(' ', l * 2));
    match v {
        Value::Object(m) if m.is_empty() => s.push_str("{}"),
        Value::Object(m) => {
            s.push_str("{\n");
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            for (i, k) in keys.iter().enumerate() {
                pad(s, level + 1);
                s.push_str(&serde_json::to_string(k).expect("a string"));
                s.push_str(": ");
                dump(&m[*k], level + 1, s);
                if i + 1 < keys.len() {
                    s.push(',');
                }
                s.push('\n');
            }
            pad(s, level);
            s.push('}');
        }
        Value::Array(a) if a.is_empty() => s.push_str("[]"),
        Value::Array(a) => {
            s.push_str("[\n");
            for (i, x) in a.iter().enumerate() {
                pad(s, level + 1);
                dump(x, level + 1, s);
                if i + 1 < a.len() {
                    s.push(',');
                }
                s.push('\n');
            }
            pad(s, level);
            s.push(']');
        }
        other => s.push_str(&serde_json::to_string(other).expect("a scalar")),
    }
}

/// A file of a fetched tree: on disk, or in the input store, which holds a
/// tree that `/nix/store` does not.
fn read_tree_file(p: &Path) -> Option<Vec<u8>> {
    if let Ok(b) = fs::read(p) {
        return Some(b);
    }
    let rel = p.strip_prefix(store_dir()).ok()?;
    let mut parts = rel.components();
    let base = parts.next()?.as_os_str().to_str()?;
    let rest = parts.as_path().as_os_str().as_encoded_bytes();
    treestore::get(base)?.read(rest).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Options {
        Options {
            update: Update::Nothing,
            unlocked_paths: true,
            base: PathBuf::from("/"),
            registry: true,
        }
    }

    fn url(u: &str) -> Decl {
        Decl {
            want: Want::Ref(original_of(u, true).unwrap()),
            flake: true,
            inputs: BTreeMap::new(),
        }
    }

    const LOCK: &str = r#"{
  "nodes": {
    "a": {
      "inputs": {
        "nixpkgs": [
          "nixpkgs"
        ]
      },
      "locked": {
        "lastModified": 1,
        "narHash": "sha256-AAAA",
        "owner": "o",
        "repo": "a",
        "rev": "1111111111111111111111111111111111111111",
        "type": "github"
      },
      "original": {
        "owner": "o",
        "repo": "a",
        "type": "github"
      }
    },
    "b": {
      "flake": false,
      "locked": {
        "path": "/src/b",
        "type": "path"
      },
      "original": {
        "path": "/src/b",
        "type": "path"
      }
    },
    "nixpkgs": {
      "locked": {
        "lastModified": 2,
        "narHash": "sha256-BBBB",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "2222222222222222222222222222222222222222",
        "type": "github"
      },
      "original": {
        "owner": "NixOS",
        "ref": "nixos-unstable",
        "repo": "nixpkgs",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "a": "a",
        "b": "b",
        "nixpkgs": "nixpkgs"
      }
    }
  },
  "root": "root",
  "version": 7
}"#;

    fn decls() -> BTreeMap<String, Decl> {
        let mut a = url("github:o/a");
        a.inputs.insert(
            "nixpkgs".into(),
            Decl {
                want: Want::Follows(vec!["nixpkgs".into()]),
                flake: true,
                inputs: BTreeMap::new(),
            },
        );
        let mut b = url("path:/src/b");
        b.flake = false;
        BTreeMap::from([
            ("a".into(), a),
            ("b".into(), b),
            ("nixpkgs".into(), url("github:NixOS/nixpkgs/nixos-unstable")),
        ])
    }

    #[test]
    fn an_up_to_date_lock_comes_back_byte_for_byte_without_a_fetch() {
        let o = opts();
        let l = Locker::new(EvalConfig::new(), &o, Some(LOCK.as_bytes())).unwrap();
        let (text, fetched) = l.lock(decls()).unwrap();
        assert!(!fetched);
        assert_eq!(text, LOCK);
    }

    #[test]
    fn a_lock_entry_that_fixes_no_tree_is_refused_as_nix_refuses_it() {
        let o = Options {
            unlocked_paths: false,
            ..opts()
        };
        let e = Locker::new(EvalConfig::new(), &o, Some(LOCK.as_bytes())).err();
        assert!(
            matches!(&e, Some(LockError::Failed(m)) if m.starts_with("Lock file contains unlocked input")),
            "{e:?}"
        );
        let hashed = LOCK.replace(
            "\"path\": \"/src/b\",\n        \"type\": \"path\"\n      },\n      \"original\"",
            "\"narHash\": \"sha256-CCCC\",\n        \"path\": \"/src/b\",\n        \"type\": \"path\"\n      },\n      \"original\"",
        );
        assert_ne!(hashed, LOCK);
        assert!(Locker::new(EvalConfig::new(), &o, Some(hashed.as_bytes())).is_ok());
    }

    #[test]
    fn a_relative_path_is_not_an_unlocked_input() {
        let lock = |locked: &str| {
            format!(
                r#"{{"nodes":{{"c":{{"locked":{locked},"original":{locked},"parent":[]}},"root":{{"inputs":{{"c":"c"}}}}}},"root":"root","version":7}}"#
            )
        };
        let relative = lock(r#"{"path":"./c","type":"path"}"#);
        assert_eq!(unlocked_input(relative.as_bytes()), None);
        let absolute = lock(r#"{"path":"/c","type":"path"}"#);
        assert_eq!(unlocked_input(absolute.as_bytes()).as_deref(), Some("c"));
    }

    #[test]
    fn a_removed_input_leaves_the_lock() {
        let o = opts();
        let mut d = decls();
        d.remove("b");
        let l = Locker::new(EvalConfig::new(), &o, Some(LOCK.as_bytes())).unwrap();
        let (text, fetched) = l.lock(d).unwrap();
        assert!(!fetched);
        assert!(!text.contains("\"b\""), "{text}");
    }

    #[test]
    fn an_unlocked_path_is_locked_as_named() {
        let o = opts();
        let mut b = url("path:/src/c");
        b.flake = false;
        let l = Locker::new(EvalConfig::new(), &o, None).unwrap();
        let (text, fetched) = l.lock(BTreeMap::from([("c".into(), b)])).unwrap();
        assert!(fetched);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["nodes"]["c"]["locked"], v["nodes"]["c"]["original"]);
        assert_eq!(v["nodes"]["c"]["flake"], Value::Bool(false));
    }

    #[test]
    fn a_taken_node_name_gets_a_suffix() {
        let leaf = |i: usize| Node {
            original: Json::from_iter([("type".to_string(), Value::from("path"))]),
            locked: Json::from_iter([("n".to_string(), Value::from(i))]),
            flake: true,
            parent: None,
            inputs: BTreeMap::new(),
        };
        let mut root = leaf(0);
        let mut a = leaf(1);
        a.inputs.insert("x".into(), Edge::Node(3));
        root.inputs.insert("a".into(), Edge::Node(1));
        root.inputs.insert("x".into(), Edge::Node(2));
        let text = render(&[root, a, leaf(2), leaf(3)]);
        let v: Value = serde_json::from_str(&text).unwrap();
        // depth first: a's x is named before the root's
        assert_eq!(v["nodes"]["a"]["inputs"]["x"], "x");
        assert_eq!(v["nodes"]["root"]["inputs"]["x"], "x_2");
        assert_eq!(v["nodes"]["x"]["locked"]["n"], 3);
    }
}
