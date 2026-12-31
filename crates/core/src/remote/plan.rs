//! The upload plan: the closure of the root derivations, and the sources the daemon lacks
//! hashed the way Nix addresses them.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::Hash as Hashable;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::{fs, io, thread};

use tempfile::TempPath;

use crate::builtins::derivation::DrvInfo;
use crate::error::{Error, Result};
use crate::session;
use crate::store::drv::{Derivation, DrvHash};
use crate::store::hash::{self, Hash, HashAlgo, Hasher};
use crate::store::nar::dump_string;
use crate::store::narinfo::Fetched;
use crate::store::path::{IngestionMethod, StorePath, make_fixed_output_path, store_dir};
use crate::store::source::{SourceKind, SourceOrigin, SrcPath};
use crate::syntax::symbol::FxHashMap;

/// One object the daemon must hold before it can build the root.
#[derive(Clone, Debug)]
pub enum Object {
    /// A source tree plus the NAR hash Nix addresses it by.
    Source {
        path: StorePath,
        at: SrcPath,
        kind: SourceKind,
        nar_hash: Hash,
        nar_size: u64,
    },
    /// A derivation: its ATerm. `references` is inputSrcs plus inputDrvs, what the worker
    /// protocol needs to register the `.drv` as a text path. `hashes` is filled by
    /// `prehash_drvs` before the upload starts, so the connection only writes bytes.
    Drv {
        path: StorePath,
        aterm: Arc<Vec<u8>>,
        references: BTreeSet<StorePath>,
        hashes: OnceLock<DrvHashes>,
    },
    /// A path `builtins.fetchClosure` checked, with its NAR as the cache
    /// served it, compressed (`remote::closure`).
    Closure {
        fetched: Arc<Fetched>,
        nar: Arc<TempPath>,
    },
}

/// What registering a `.drv` needs beyond its bytes: the flat sha256 of the ATerm, which is
/// its `text:sha256:` content address, and the hash and size of its NAR.
#[derive(Clone, Debug)]
pub struct DrvHashes {
    pub text: Hash,
    pub nar_hash: Hash,
    pub nar_size: u64,
}

impl DrvHashes {
    pub fn of(aterm: &[u8]) -> DrvHashes {
        let mut nar = Hasher::new(HashAlgo::Sha256);
        dump_string(aterm, &mut nar).expect("a hasher never fails");
        DrvHashes {
            text: hash::hash_bytes(HashAlgo::Sha256, aterm),
            nar_size: nar.bytes_written(),
            nar_hash: nar.finish(),
        }
    }
}

/// Hashes the ATerm of every `.drv` in `objects` on a thread pool. Without this each ATerm is
/// hashed twice inside the framed upload, one drv at a time, with the daemon waiting.
pub fn prehash_drvs(objects: &[&Object]) {
    let todo: Vec<(&OnceLock<DrvHashes>, &[u8])> = objects
        .iter()
        .filter_map(|o| match o {
            Object::Drv { aterm, hashes, .. } if hashes.get().is_none() => {
                Some((hashes, aterm.as_slice()))
            }
            _ => None,
        })
        .collect();
    if todo.len() < 2 {
        for (cell, aterm) in todo {
            let _ = cell.set(DrvHashes::of(aterm));
        }
        return;
    }
    let threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(todo.len());
    let next = AtomicUsize::new(0);
    thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(session::bind(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= todo.len() {
                        break;
                    }
                    let (cell, aterm) = todo[i];
                    let _ = cell.set(DrvHashes::of(aterm));
                }
            }));
        }
    });
}

impl Object {
    /// A source object, hashing the tree only when evaluation did not already report the
    /// hash under the same filter.
    pub fn source(path: StorePath, o: SourceOrigin) -> io::Result<Object> {
        let (nar_hash, nar_size) = match o.nar {
            Some(h) => h,
            None => hash_source(&o.at)?,
        };
        Ok(Object::Source {
            path,
            at: o.at,
            kind: o.kind,
            nar_hash,
            nar_size,
        })
    }

    pub fn drv(path: StorePath, aterm: Arc<Vec<u8>>, references: BTreeSet<StorePath>) -> Object {
        Object::Drv {
            path,
            aterm,
            references,
            hashes: OnceLock::new(),
        }
    }

    pub fn store_path(&self) -> &StorePath {
        match self {
            Object::Source { path, .. } | Object::Drv { path, .. } => path,
            Object::Closure { fetched, .. } => &fetched.info.path,
        }
    }
}

/// The closure of the roots: what the daemon must hold before it can build them. Sources are
/// only named here; `resolve` locates and hashes the ones the daemon lacks.
#[derive(Debug, Default)]
pub struct Plan {
    /// Input sources in registration order: a `toFile` text after the sources it references.
    pub sources: Vec<StorePath>,
    /// The eval-time origin of every source in `sources` that this evaluation added.
    pub origins: HashMap<StorePath, SourceOrigin>,
    /// Derivations in post-order: each after its input drvs.
    pub drvs: Vec<Object>,
    /// Input drvs that were not created by this evaluation and were read from `/nix/store`.
    pub store_drvs: usize,
    /// Every path `builtins.fetchClosure` checked.
    pub fetched: HashMap<StorePath, Arc<Fetched>>,
    /// Parsed derivations retained by the evaluator (`keep_drv`), so backends
    /// that lower typed graphs skip re-parsing ATerm.
    pub parsed: FxHashMap<StorePath, Arc<Derivation>>,
    /// Cached `hashDerivationModulo` results from the evaluator, when known.
    pub modulo: FxHashMap<StorePath, Arc<DrvHash>>,
}

/// The missing sources after `Plan::resolve`: what the client uploads and what it leaves to
/// the daemon.
#[derive(Debug, Default)]
pub struct Resolved {
    /// Hashed sources, in the order they were asked for.
    pub objects: Vec<Object>,
    /// Sources the client cannot produce: not in the local store, or not content-addressed
    /// the way v1 sends (an input-addressed build output pinned with `builtins.storePath`).
    /// The daemon substitutes them.
    pub substitute: Vec<StorePath>,
    /// Sources with no eval-time origin, read from the local store and hashed.
    pub store_sources: usize,
}

/// Levels to check individually before looking ahead over the remaining graph.
const TOP_DOWN_LEVELS: usize = 2;

/// A node and the paths it is wanted for.
pub type Want<N> = (N, Vec<StorePath>);

/// Each query returns store path base names. Only `Substitute` may fetch paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathQuery {
    Valid,
    Substitute,
    /// Paths for which the store knows no substitute.
    Unknown,
}

pub type Query<'a> = &'a mut dyn FnMut(&[StorePath], PathQuery) -> Result<HashSet<String>>;

/// The nodes reachable from `roots` whose wanted paths the store lacks. A
/// missing node wants what `children` names; a held one answers for its
/// closure. Only reached outputs may be substituted.
/// `answered`: what the store holds of the roots' paths, if already asked.
/// `pathless`: a node whose wanted paths nobody knows before it is built. No
/// store can answer for it, so it is missing as soon as it is reached.
pub fn missing_top_down<N: Copy + Eq + Hashable>(
    roots: Vec<Want<N>>,
    children: &dyn Fn(N) -> Result<Vec<Want<N>>>,
    answered: Option<&HashSet<String>>,
    can_substitute: Option<&dyn Fn(N) -> bool>,
    pathless: &dyn Fn(N) -> bool,
    query: Query<'_>,
) -> Result<HashSet<N>> {
    let mut valid: HashSet<String> = answered.cloned().unwrap_or_default();
    let mut asked: HashSet<StorePath> = HashSet::new();
    if answered.is_some() {
        asked.extend(roots.iter().flat_map(|(_, k)| k.iter().cloned()));
    }
    let mut wanted: HashMap<N, HashSet<StorePath>> = HashMap::new();
    // A shared derivation can have many referrers. Parse its attributes once.
    let mut allowed = HashMap::new();
    let mut eligible =
        |n| can_substitute.is_some_and(|allow| *allowed.entry(n).or_insert_with(|| allow(n)));
    let mut unknown = HashSet::new();
    let mut missing: HashSet<N> = HashSet::new();
    let mut level = roots;
    for depth in 0.. {
        level.retain_mut(|(n, keys)| {
            let w = wanted.entry(*n).or_default();
            keys.retain(|k| w.insert(k.clone()));
            (!keys.is_empty() || pathless(*n)) && !missing.contains(n)
        });
        if level.is_empty() {
            break;
        }
        let mut check = Vec::new();
        let mut fetch = HashSet::new();
        for (n, keys) in &level {
            if eligible(*n) {
                fetch.extend(keys.iter().cloned());
            }
            if depth <= TOP_DOWN_LEVELS {
                check.extend(keys.iter().filter(|k| asked.insert((*k).clone())).cloned());
            }
        }
        let mut probe = HashSet::new();
        if depth == TOP_DOWN_LEVELS {
            let mut walked = HashSet::new();
            let mut stack: Vec<N> = level.iter().map(|(n, _)| *n).collect();
            while let Some(n) = stack.pop() {
                if !walked.insert(n) {
                    continue;
                }
                for (c, keys) in children(n)? {
                    if eligible(c) {
                        probe.extend(keys.iter().cloned());
                    }
                    check.extend(keys.into_iter().filter(|k| asked.insert(k.clone())));
                    stack.push(c);
                }
            }
        }
        // A substitution query also answers validity for the current level.
        if probe.is_empty() {
            check.retain(|p| !fetch.contains(p));
        }
        if !check.is_empty() {
            valid.extend(query(&check, PathQuery::Valid)?);
        }
        // A read-only probe rules out cold paths in one call. Even a
        // positive cache answer still needs a successful substitution.
        if !probe.is_empty() {
            if level.iter().all(|(n, keys)| {
                !pathless(*n) && keys.iter().all(|p| valid.contains(p.base_name()))
            }) {
                break;
            }
            probe.extend(fetch.iter().cloned());
            let paths: Vec<_> = probe
                .into_iter()
                .filter(|p| !valid.contains(p.base_name()))
                .collect();
            if !paths.is_empty() {
                unknown = query(&paths, PathQuery::Unknown)?;
            }
        }
        fetch.retain(|p| !valid.contains(p.base_name()) && !unknown.contains(p.base_name()));
        if !fetch.is_empty() {
            let paths: Vec<_> = fetch.into_iter().collect();
            valid.extend(query(&paths, PathQuery::Substitute)?);
        }
        let mut next = Vec::new();
        for (n, keys) in level {
            if (pathless(n) || keys.iter().any(|k| !valid.contains(k.base_name())))
                && missing.insert(n)
            {
                next.extend(children(n)?);
            }
        }
        level = next;
    }
    Ok(missing)
}

impl Plan {
    /// The plan's paths in the closure of `roots` that the store lacks
    /// (`missing_top_down`). A valid path answers for its references.
    pub fn query_missing<'a>(
        &'a self,
        roots: &[StorePath],
        answered: Option<&HashSet<String>>,
        query: &mut dyn FnMut(&[StorePath]) -> Result<HashSet<String>>,
    ) -> Result<HashSet<&'a StorePath>> {
        let mut planned = HashMap::with_capacity(self.sources.len() + self.drvs.len());
        planned.extend(self.sources.iter().map(|p| (p, None)));
        for object in &self.drvs {
            let refs = planned.entry(object.store_path()).or_default();
            if let Object::Drv { references, .. } = object {
                *refs = Some(references);
            }
        }
        let planned_path = |p: &StorePath| planned.get_key_value(p).map(|(&path, _)| path);
        let roots = roots.iter().filter_map(planned_path);
        let want = |p: &'a StorePath| (p, vec![p.clone()]);
        missing_top_down(
            roots.map(want).collect(),
            &|p| {
                let refs = planned[p].or_else(|| self.origins.get(p)?.text_refs());
                Ok(refs
                    .into_iter()
                    .flatten()
                    .filter_map(planned_path)
                    .map(want)
                    .collect())
            },
            answered,
            None,
            &|_| false,
            &mut |paths, _| query(paths),
        )
    }

    /// Like [`Self::query_missing`], for backends that prune a derivation once
    /// every declared output is already present in the store. Sources reachable
    /// only beneath a pruned derivation are not returned; those deeper than
    /// `TOP_DOWN_LEVELS` are still queried, in one call with the rest of the
    /// graph. With `require_input_drvs`, an input derivation of an unpruned node
    /// is pruned only when its `.drv` is also present in the store; root
    /// targets still prune by output alone.
    pub fn query_missing_by_output<'a>(
        &'a self,
        roots: &[StorePath],
        require_input_drvs: bool,
        query: &mut dyn FnMut(&[StorePath]) -> Result<HashSet<String>>,
    ) -> Result<HashSet<&'a StorePath>> {
        let mut planned = HashMap::with_capacity(self.sources.len() + self.drvs.len());
        planned.extend(self.sources.iter().map(|p| (p, None)));
        let mut aterms: FxHashMap<&'a StorePath, &'a [u8]> = FxHashMap::default();
        aterms.reserve(self.drvs.len());
        for object in &self.drvs {
            let p = object.store_path();
            let refs = planned.entry(p).or_default();
            if let Object::Drv {
                aterm, references, ..
            } = object
            {
                *refs = Some(references);
                aterms.insert(p, aterm.as_slice());
            }
        }
        let planned_path = |p: &StorePath| planned.get_key_value(p).map(|(&path, _)| path);
        let outputs_cache: RefCell<FxHashMap<&'a StorePath, Option<Vec<StorePath>>>> =
            RefCell::default();
        let drv_outputs = |p: &'a StorePath| -> Option<Vec<StorePath>> {
            if let Some(cached) = outputs_cache.borrow().get(p) {
                return cached.clone();
            }
            let outs = (|| {
                let owned;
                let drv = match self.parsed.get(p) {
                    Some(d) => d.as_ref(),
                    None => {
                        let aterm = *aterms.get(p)?;
                        let name = Derivation::name_from_path(p).ok()?;
                        owned = Derivation::parse(aterm, name).ok()?;
                        &owned
                    }
                };
                if drv.outputs.is_empty() {
                    return None;
                }
                let mut out = Vec::with_capacity(drv.outputs.len());
                for (name, o) in &drv.outputs {
                    out.push(o.path(&drv.name, name).ok()??);
                }
                Some(out)
            })();
            outputs_cache.borrow_mut().insert(p, outs.clone());
            outs
        };
        let want = |p: &'a StorePath, as_input: bool| {
            if p.is_derivation() {
                let mut keys = drv_outputs(p).unwrap_or_default();
                if as_input && require_input_drvs && !keys.is_empty() {
                    keys.push(p.clone());
                }
                (p, keys)
            } else {
                (p, vec![p.clone()])
            }
        };
        let roots = roots.iter().filter_map(planned_path);
        missing_top_down(
            roots.map(|p| want(p, false)).collect(),
            &|p| {
                let refs = planned[p].or_else(|| self.origins.get(p)?.text_refs());
                Ok(refs
                    .into_iter()
                    .flatten()
                    .filter_map(planned_path)
                    .map(|c| want(c, true))
                    .collect())
            },
            None,
            None,
            &|p| p.is_derivation() && drv_outputs(p).is_none(),
            &mut |paths, _| query(paths),
        )
    }

    /// Locates and hashes `missing`, a subset of `sources` in plan order: eval-time origins
    /// first, the rest through `locate` in one batch, hashed on a thread pool.
    pub fn resolve(&self, missing: &[StorePath], locate: &Locator<'_>) -> Result<Resolved> {
        let mut infos: Vec<Option<SourceOrigin>> = Vec::with_capacity(missing.len());
        let mut unknown: Vec<StorePath> = Vec::new();
        for p in missing {
            let info = self.origins.get(p).cloned();
            if info.is_none() {
                unknown.push(p.clone());
            }
            infos.push(info);
        }
        let mut substitute = Vec::new();
        if !unknown.is_empty() {
            let found = locate(&unknown)?;
            if found.len() != unknown.len() {
                return Err(Error::Plan(
                    "locator returned the wrong number of sources".into(),
                ));
            }
            let mut found = found.into_iter();
            for (p, slot) in missing.iter().zip(infos.iter_mut()) {
                if slot.is_some() {
                    continue;
                }
                match found.next().expect("one answer per unknown source") {
                    Some(info) => *slot = Some(info),
                    None => substitute.push(p.clone()),
                }
            }
        }
        let (paths, infos): (Vec<&StorePath>, Vec<SourceOrigin>) = missing
            .iter()
            .zip(infos)
            .filter_map(|(p, i)| i.map(|i| (p, i)))
            .unzip();
        let store_sources = unknown.len() - substitute.len();
        Ok(Resolved {
            objects: hash_sources(&paths, &infos)?,
            substitute,
            store_sources,
        })
    }
}

/// Checks that a planned source still hashes to its store path: the NAR of the original tree
/// must yield the path eval computed, or the daemon rejects it. Only sources the plan hashed
/// itself need this. A tree whose hash comes from evaluation cannot fail it by construction;
/// if such a tree changed on disk after evaluation, the daemon catches it, because
/// `AddMultipleToStore` recomputes the NAR hash of a `fixed:r` path and rejects a mismatch,
/// and `write_object` refuses to send a NAR whose length is not the recorded `nar_size`.
fn check_source_path(path: &StorePath, kind: &SourceKind, nar_hash: &Hash) -> Result<()> {
    if let SourceKind::Source = kind {
        let expected = make_fixed_output_path(
            IngestionMethod::Recursive,
            nar_hash,
            path.name(),
            &BTreeSet::new(),
        )?;
        if &expected != path {
            return Err(Error::Plan(format!(
                "source '{path}' changed since evaluation (now {expected})"
            )));
        }
    }
    Ok(())
}

/// Maps input source store paths that eval did not record, in one batch, to where to read
/// them and how they were addressed; `None` when the local side cannot produce the path and
/// the daemon must substitute it. `iets build` asks the local store.
pub type Locator<'a> = dyn Fn(&[StorePath]) -> Result<Vec<Option<SourceOrigin>>> + 'a;

/// What the evaluation knows: the drv table and the origin of every added source. Both may
/// be empty, in which case everything is read from `/nix/store`.
#[derive(Clone, Copy)]
pub struct Inputs<'a> {
    pub drvs: &'a FxHashMap<StorePath, DrvInfo>,
    pub sources: &'a HashMap<StorePath, SourceOrigin>,
    pub fetched: &'a HashMap<StorePath, Arc<Fetched>>,
}

/// The NAR hash and size of a source, one pass over the bytes.
pub fn hash_source(at: &SrcPath) -> io::Result<(Hash, u64)> {
    let mut nar = Hasher::new(HashAlgo::Sha256);
    at.nar(&mut nar)?;
    let size = nar.bytes_written();
    Ok((nar.finish(), size))
}

/// One derivation of a walk: its ATerm and what it references.
pub type Node = (StorePath, Arc<Vec<u8>>, BTreeSet<StorePath>);

/// A drv's ATerm and references: this evaluation's (`drv`), else
/// `/nix/store`'s. The flag is true for the second.
pub fn load_drv(
    p: &StorePath,
    drv: &dyn Fn(&StorePath) -> Option<DrvInfo>,
) -> Result<(Arc<Vec<u8>>, BTreeSet<StorePath>, bool)> {
    if let Some(info) = drv(p)
        && let Some(aterm) = info.aterm
    {
        return Ok((aterm, info.references, false));
    }
    let full = format!("{}/{}", store_dir(), p.base_name());
    let text =
        fs::read(&full).map_err(|e| Error::io(format!("cannot read derivation '{full}'"), e))?;
    let drv = Derivation::parse(&text, Derivation::name_from_path(p)?)?;
    let mut references = drv.input_srcs;
    references.extend(drv.input_drvs.into_keys());
    Ok((Arc::new(text), references, true))
}

/// The drvs `roots` need, each after every drv it references, and the
/// sources they name, each after the sources its `toFile` text references
/// (`text_refs`): the daemon registers a path only once its references are
/// valid, and a text can point at a copied path no derivation lists. The walk
/// stops at `known`. The count is the drvs read from `/nix/store`.
pub fn walk(
    roots: &[StorePath],
    known: &HashSet<StorePath>,
    drv: &dyn Fn(&StorePath) -> Option<DrvInfo>,
    text_refs: &dyn Fn(&StorePath) -> Option<BTreeSet<StorePath>>,
) -> Result<(Vec<Node>, Vec<StorePath>, usize)> {
    let mut seen: HashSet<StorePath> = HashSet::new();
    let mut drvs: Vec<Node> = Vec::new();
    let mut srcs: Vec<StorePath> = Vec::new();
    let mut source_stack = Vec::new();
    let mut source = |root, seen: &mut HashSet<StorePath>| {
        source_stack.push((root, false));
        while let Some((p, done)) = source_stack.pop() {
            if done {
                srcs.push(p);
            } else if !known.contains(&p) && seen.insert(p.clone()) {
                if let Some(refs) = text_refs(&p) {
                    source_stack.push((p, true));
                    for r in refs.into_iter().rev() {
                        if !r.is_derivation() {
                            source_stack.push((r, false));
                        }
                    }
                } else {
                    srcs.push(p);
                }
            }
        }
    };
    let mut from_store = 0;
    type Pending = Option<(Arc<Vec<u8>>, BTreeSet<StorePath>)>;
    let mut stack: Vec<(StorePath, Pending)> =
        roots.iter().rev().map(|p| (p.clone(), None)).collect();
    while let Some((p, done)) = stack.pop() {
        if let Some((aterm, refs)) = done {
            drvs.push((p, aterm, refs));
            continue;
        }
        if known.contains(&p) || !seen.insert(p.clone()) {
            continue;
        }
        let (aterm, refs, stored) = load_drv(&p, drv)?;
        from_store += usize::from(stored);
        let pending = stack.len();
        stack.push((p, None));
        for r in &refs {
            if r.is_derivation() {
                if !known.contains(r) && !seen.contains(r) {
                    stack.push((r.clone(), None));
                }
            } else {
                source(r.clone(), &mut seen);
            }
        }
        // Only pushes occur above, so this index still names our post-order visit.
        stack[pending].1 = Some((aterm, refs));
    }
    Ok((drvs, srcs, from_store))
}

/// Computes the closure of `roots`: input drvs recursively and every input source, without
/// reading or hashing a source. Every drv comes from `inputs`; what is not there is read from
/// `/nix/store` and counted in the plan. Fixed-output drvs are ordinary drvs here; the builder
/// fetches them.
pub fn plan(roots: &[StorePath], inputs: Inputs<'_>) -> Result<Plan> {
    let (drvs, sources, store_drvs) = walk(
        roots,
        &HashSet::new(),
        &|p| inputs.drvs.get(p).cloned(),
        &|p| inputs.sources.get(p)?.text_refs().cloned(),
    )?;
    let origins = sources
        .iter()
        .filter_map(|p| inputs.sources.get(p).map(|o| (p.clone(), o.clone())))
        .collect();
    Ok(Plan {
        sources,
        origins,
        drvs: drvs
            .into_iter()
            .map(|(p, aterm, refs)| Object::drv(p, aterm, refs))
            .collect(),
        store_drvs,
        fetched: inputs.fetched.clone(),
        ..Plan::default()
    })
}

/// Dumps and hashes every source on a thread pool; results keep the input order.
fn hash_sources(sources: &[&StorePath], infos: &[SourceOrigin]) -> Result<Vec<Object>> {
    let threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(sources.len().max(1));
    let next = Mutex::new(0usize);
    let results: Vec<Mutex<Option<Result<Object>>>> =
        sources.iter().map(|_| Mutex::new(None)).collect();
    thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(session::bind(|| {
                loop {
                    let i = {
                        let mut n = next.lock().unwrap();
                        let i = *n;
                        *n += 1;
                        i
                    };
                    if i >= sources.len() {
                        break;
                    }
                    let path = sources[i];
                    let info = &infos[i];
                    let from_eval = info.nar.is_some();
                    let r = Object::source(path.clone(), info.clone())
                        .map_err(|e| Error::io(format!("cannot dump '{path}'"), e))
                        .and_then(|o| {
                            if let Object::Source { nar_hash, kind, .. } = &o
                                && !from_eval
                            {
                                check_source_path(path, kind, nar_hash)?;
                            }
                            Ok(o)
                        });
                    *results[i].lock().unwrap() = Some(r);
                }
            }));
        }
    });
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap().expect("every source hashed"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::build;
    use crate::eval::Evaluator;
    use crate::store::nar::tests::{Tree, tree};
    use crate::store::nar::{nar_hash, nar_size};
    use rstest::rstest;

    #[rstest]
    fn hash_source_matches_nar_hash(tree: Tree) {
        let (h, size) = hash_source(&SrcPath::fs(tree.clone(), None)).unwrap();
        assert_eq!(h, nar_hash(&tree).unwrap());
        assert_eq!(size, nar_size(&tree).unwrap());
    }

    fn sp(name: &str) -> StorePath {
        StorePath::parse(&format!("/nix/store/{:0>32}-{name}", name.len())).unwrap()
    }

    fn node(name: &str, refs: &[&StorePath]) -> Object {
        Object::Drv {
            path: sp(name),
            aterm: Arc::new(Vec::new()),
            references: refs.iter().map(|&r| r.clone()).collect(),
            hashes: OnceLock::new(),
        }
    }

    /// root -> a -> b -> src_b, root -> src
    fn chain() -> Plan {
        let (src, src_b) = (sp("src"), sp("src-b"));
        let b = node("b.drv", &[&src_b]);
        let a = node("a.drv", &[b.store_path()]);
        let root = node("root.drv", &[a.store_path(), &src]);
        Plan {
            sources: vec![src_b, src],
            origins: HashMap::new(),
            drvs: vec![b, a, root],
            store_drvs: 0,
            fetched: HashMap::new(),
            ..Plan::default()
        }
    }

    /// The calls made and the names found missing, both sorted per call.
    fn calls(
        plan: &Plan,
        held: &[&str],
        answered: Option<&HashSet<String>>,
    ) -> (Vec<Vec<String>>, Vec<String>) {
        let held: HashSet<String> = held.iter().map(|n| sp(n).base_name().to_string()).collect();
        let mut seen = Vec::new();
        let missing = plan
            .query_missing(&[sp("root.drv")], answered, &mut |ps| {
                let mut names: Vec<String> = ps.iter().map(|p| p.name().to_string()).collect();
                names.sort();
                seen.push(names);
                Ok(ps
                    .iter()
                    .map(|p| p.base_name().to_string())
                    .filter(|b| held.contains(b))
                    .collect())
            })
            .unwrap();
        let mut missing: Vec<String> = missing.iter().map(|p| p.name().to_string()).collect();
        missing.sort();
        (seen, missing)
    }

    #[test]
    fn a_held_root_answers_for_its_closure() {
        let (seen, missing) = calls(&chain(), &["root.drv"], None);
        assert_eq!(seen, [["root.drv"]]);
        assert!(missing.is_empty());
    }

    #[test]
    fn a_held_input_answers_for_its_closure() {
        let (seen, missing) = calls(&chain(), &["a.drv", "src"], None);
        assert_eq!(seen, vec![vec!["root.drv"], vec!["a.drv", "src"]]);
        assert_eq!(missing, ["root.drv"]);
    }

    #[test]
    fn a_cold_store_is_asked_the_rest_in_one_call() {
        let (seen, missing) = calls(&chain(), &[], None);
        assert_eq!(
            seen,
            vec![
                vec!["root.drv"],
                vec!["a.drv", "src"],
                vec!["b.drv", "src-b"]
            ]
        );
        assert_eq!(missing, ["a.drv", "b.drv", "root.drv", "src", "src-b"]);
    }

    #[test]
    fn an_answered_root_is_not_asked_again() {
        let (seen, missing) = calls(&chain(), &["a.drv", "src"], Some(&HashSet::new()));
        assert_eq!(seen, [["a.drv", "src"]]);
        assert_eq!(missing, ["root.drv"]);
    }

    #[test]
    fn memory_source_matches_dump_string() {
        let o = SourceOrigin::text(b"hello\n".to_vec(), BTreeSet::new());
        let (h, size) = hash_source(&o.at).unwrap();
        assert_eq!(h, crate::store::nar::nar_hash_of_string(b"hello\n"));
        assert!(size > 0);
    }

    #[test]
    fn plan_deep_to_file_chain_on_a_small_stack() {
        let mut ev = Evaluator::new();
        let value = ev.eval_string(
            r#"let text = builtins.foldl' (prev: i: builtins.toFile "item" "${toString i} ${prev}")
                 (builtins.toFile "item" "start") (builtins.genList (i: i) 2048);
               in (derivation { name = "deep-source-walk"; system = "x86_64-linux";
                 builder = "/bin/sh"; inherit text; }).drvPath"#,
            b"/",
        ).unwrap();
        let value = ev.force(value).unwrap();
        let root =
            StorePath::parse(str::from_utf8(value.as_string().unwrap().bytes).unwrap()).unwrap();
        let drvs = ev.drv.drvs.lock();
        let sources = ev.known.origins();
        thread::scope(|scope| {
            thread::Builder::new()
                .stack_size(256 << 10)
                .spawn_scoped(scope, || {
                    let plan = build::plan_with(
                        &[root],
                        Inputs {
                            drvs: &drvs,
                            sources: &sources,
                            fetched: &HashMap::new(),
                        },
                    )
                    .unwrap();
                    assert_eq!(plan.sources.len(), 2049);
                    for pair in plan.sources.windows(2) {
                        assert_eq!(
                            sources[&pair[1]].text_refs().unwrap().first(),
                            Some(&pair[0])
                        );
                    }
                })
                .unwrap()
                .join()
                .unwrap();
        });
    }
}
