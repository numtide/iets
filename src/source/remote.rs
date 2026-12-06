//! A locked reference's tree: read from `/nix/store` when it is there, else
//! from the user-level input store (`crate::treestore`), else substituted by
//! a daemon if one is reachable, else fetched by iets itself (`github`,
//! `gitlab`, `sourcehut`, `tarball`, `file`, and `git`).
//!
//! The `narHash` is known before the fetch, so the tree names itself and the
//! input store refuses anything that does not hash to it. A forge input with
//! only a `rev` is hashed after the download instead (`by_rev`).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::{result, slice};

use super::scm::{Commit, Entry};
use super::{
    AttrVal, Attrs, Tree, keyed, parse_nar_hash, refs, revs, str_attr, to_url, valid_paths,
};
use crate::builtins::{fetch_git, store_hooks};
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::fetch::http::{self, Limits};
use crate::fetch::spool;
use crate::flake::flakeref;
use crate::log;
use crate::remote::event;
use crate::remote::worker::{Connection, Transport};
use crate::session::Session;
use crate::store::hash::{Hash, HashAlgo, HashFormat, Hasher};
use crate::store::nar;
use crate::store::path::{IngestionMethod, StorePath};
use crate::store::source::{SourceOrigin, SrcPath};
use crate::treestore::{self, Rejected, StoredTree};
use crate::{cachefs, config, trace};

/// Checks an input against `allowed-uris`, in the URL form Nix prints for
/// it. A local Git path becomes a `file:` URL (url.cc:fixGitURL).
pub(crate) fn check_input_uri(ev: &Evaluator, attrs: &Attrs, pos: Pos) -> EvalResult<()> {
    if !ev.restrict_eval() {
        return Ok(());
    }
    check_uri(ev, &input_uri(attrs), pos)
}

fn input_uri(attrs: &Attrs) -> String {
    let mut input = attrs.clone();
    if str_attr(attrs, "type") == Some("git")
        && let Some(fixed) = str_attr(attrs, "url").and_then(|u| flakeref::fix_git_url(u).ok())
    {
        input.insert("url".into(), AttrVal::Str(fixed));
    }
    flakeref::attrs_to_string(input).unwrap_or_else(|_| to_url(attrs))
}

/// Whether `allowed-uris` permits `uri`, so that no path check is needed.
/// Nix checks the list before the path (eval.cc:EvalState::checkURI). Never
/// true in a pure evaluation, which always checks the path.
pub(crate) fn allowed_uris_permits(ev: &Evaluator, uri: &str) -> bool {
    ev.restrict_eval() && !ev.pure() && is_allowed_uri(uri, ev.allowed_uris())
}

/// eval.cc:isAllowedURI. `uri` matches an entry when it equals it, continues
/// it at a `/`, or the entry is only a scheme (`https:`).
fn is_allowed_uri(uri: &str, allowed_uris: &[String]) -> bool {
    allowed_uris.iter().any(|prefix| {
        uri == prefix
            || (!prefix.is_empty()
                && uri.len() > prefix.len()
                && uri.starts_with(prefix.as_str())
                && (prefix.ends_with('/')
                    || uri.as_bytes()[prefix.len()] == b'/'
                    || prefix.strip_suffix(':').is_some_and(flakeref::is_scheme)))
    })
}

/// eval.cc:EvalState::checkURI. Under `restrict-eval`, `allowed-uris` must
/// permit `uri`, or `uri` must be a local path the evaluation may read.
pub(crate) fn check_uri(ev: &Evaluator, uri: &str, pos: Pos) -> EvalResult<()> {
    if !ev.restrict_eval() || is_allowed_uri(uri, ev.allowed_uris()) {
        return Ok(());
    }
    let plain = uri.strip_prefix("git+").unwrap_or(uri);
    // the fetcher resolves a relative `file:` path against its working
    // directory, so it cannot be checked against the allowed roots
    let local = (plain.starts_with('/').then(|| plain.to_owned()))
        .or_else(|| http::local_path(plain))
        .filter(|p| p.starts_with('/'));
    if let Some(path) = local {
        return store_hooks::local_source(ev, path.as_bytes(), pos).map(drop);
    }
    bail!(
        ErrorKind::Eval,
        pos,
        "access to URI '{uri}' is forbidden in restricted mode"
    )
}

/// A locked input's tree, named by the lock's `narHash` and readable at that
/// store path when this returns. The `fetchTree` builtin and `nix flake
/// prefetch-inputs` are the callers, and they must agree on the name.
pub fn locked(ev: &mut Evaluator, attrs: &Attrs, pos: Pos) -> EvalResult<Tree> {
    check_input_uri(ev, attrs, pos)?;
    locked_unchecked(ev, attrs, pos)
}

/// [`locked`] for an input whose URI was checked already.
pub(crate) fn locked_unchecked(ev: &mut Evaluator, attrs: &Attrs, pos: Pos) -> EvalResult<Tree> {
    let Some(nar_hash) = str_attr(attrs, "narHash") else {
        if is_forge_type(attrs) && str_attr(attrs, "rev").is_some_and(flakeref::is_rev) {
            return by_rev(ev, attrs, pos);
        }
        if !ev.pure() && str_attr(attrs, "type") == Some("tarball") {
            return unlocked_tarball(ev, attrs, pos);
        }
        let msg = format!(
            "cannot fetch unlocked input '{}' (no narHash); run nix flake lock",
            to_url(attrs)
        );
        let mut e = Error::new(ErrorKind::Unsupported, msg, pos);
        e.hint = Some(
            "iets needs the 'narHash' to know the store path: pass it to fetchTree, \
             or run 'nix flake update' to write it into flake.lock"
                .into(),
        );
        return Err(Box::new(e));
    };
    let hash =
        parse_nar_hash(nar_hash).map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    let mut attrs = attrs.clone();
    attrs.insert("narHash".into(), AttrVal::Str(hash.to_sri()));
    let path = treestore::store_path("source", &hash)
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    ensure_readable(ev, &path, &hash, &attrs, pos)?;
    Ok(Tree {
        path,
        attrs,
        subdir: String::new(),
        counter: None,
    })
}

/// A forge input with a `rev` and no `narHash`: the archive is downloaded and
/// its tree named by its own hash. `revs` keeps the hash for the next run.
fn by_rev(ev: &mut Evaluator, attrs: &Attrs, pos: Pos) -> EvalResult<Tree> {
    let name = to_url(attrs);
    let fail = |e: String| {
        Error::boxed(
            ErrorKind::Eval,
            format!("iets: cannot fetch input '{name}': {e}"),
            pos,
        )
    };
    let (url, headers) = tarball_url(nix_conf(ev.session()), attrs).map_err(fail)?;
    let dir = revs::dir(None);
    let known = |dir: &Option<_>| dir.as_deref().and_then(|d| revs::get(d, &url, ev.trace()));
    let (hash, last_modified) = match known(&dir) {
        Some(known) => known,
        None => {
            let tag = format!("rev-{}", keyed::file_name(&url));
            let _fetching = treestore::fetch_lock(&tag, || {
                log::evaluation_message(&format!(
                    "iets: waiting for another process to fetch input '{name}'"
                ))
            });
            match known(&dir) {
                Some(known) => known,
                None => {
                    // This run had to acquire the mapping and publish the fetched tree.
                    ev.trace().mark_uncacheable();
                    log::evaluation_message(&format!("iets: fetching input '{name}'"));
                    let (_, hash, date, _) =
                        fetch_unnamed(ev, &url, None, &headers, &tag, "source").map_err(fail)?;
                    if let Some(dir) = &dir {
                        revs::put(dir, &url, &hash, date);
                    }
                    (hash, date)
                }
            }
        }
    };
    named(ev, attrs, &hash, Some(last_modified), pos)
}

/// A `tarball` input without a `narHash`, in an impure evaluation: what the
/// URL serves now. The evaluation is not cached, since the next download may
/// differ. When the server names an immutable URL (the lockable tarball
/// protocol), the tree is the input of that URL.
fn unlocked_tarball(ev: &mut Evaluator, attrs: &Attrs, pos: Pos) -> EvalResult<Tree> {
    let name = to_url(attrs);
    let fail = |e: String| {
        Error::boxed(
            ErrorKind::Eval,
            format!("iets: cannot fetch input '{name}': {e}"),
            pos,
        )
    };
    ev.trace().mark_uncacheable();
    let (url, headers) = tarball_url(nix_conf(ev.session()), attrs).map_err(fail)?;
    fetchable(&url, pos)?;
    let local = local_file(ev, &url, pos)?;
    log::evaluation_message(&format!("iets: fetching input '{name}'"));
    let (_, hash, date, link) =
        fetch_unnamed(ev, &url, local, &headers, &url_tag(&url), "source").map_err(fail)?;
    let immutable = link
        .map(|l| immutable_input(&l))
        .transpose()
        .map_err(fail)?;
    // tarball.cc: an archive without a date has no `lastModified`
    named(
        ev,
        immutable.as_ref().unwrap_or(attrs),
        &hash,
        Some(date).filter(|d| *d != 0),
        pos,
    )
}

/// tarball.cc:getAccessor: the input that the `Link: <URL>; rel="immutable"`
/// header of a download names. Its `rev`, `revCount` and `lastModified`
/// describe the tree; its `narHash` gives way to the hash of the download.
fn immutable_input(link: &str) -> result::Result<Attrs, String> {
    let mut input = flakeref::parse(link).map_err(|e| e.to_string())?.input;
    if str_attr(&input, "type") != Some("tarball") {
        return Err(
            "tarball 'Link' headers that redirect to non-tarball URLs are not supported".into(),
        );
    }
    if let Some(rev) = str_attr(&input, "rev").filter(|r| !flakeref::is_rev(r)) {
        return Err(format!("'{rev}' in the 'Link' header is not a revision"));
    }
    input.remove("narHash");
    Ok(input)
}

/// The tree of an input that was fetched without a `narHash`, now that the
/// download gave one.
fn named(
    ev: &mut Evaluator,
    attrs: &Attrs,
    hash: &Hash,
    last_modified: Option<u64>,
    pos: Pos,
) -> EvalResult<Tree> {
    let mut attrs = attrs.clone();
    attrs.insert("narHash".into(), AttrVal::Str(hash.to_sri()));
    if let Some(at) = last_modified {
        attrs
            .entry("lastModified".into())
            .or_insert(AttrVal::Int(at));
    }
    // the added `narHash` would no longer match an exact `allowed-uris` entry
    locked_unchecked(ev, &attrs, pos)
}

/// An unhashed fetch of a URL that only Nix can fetch is unsupported, so
/// that classic mode falls back.
fn fetchable(url: &str, pos: Pos) -> EvalResult<()> {
    let scheme = url.split_once(':').map_or("", |(s, _)| s);
    if ["http", "https", "file"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s))
    {
        return Ok(());
    }
    bail!(
        ErrorKind::Unsupported,
        pos,
        "iets does not fetch '{scheme}' URLs without a hash"
    )
}

/// The temporary directory of a download whose store path is not known yet.
fn url_tag(url: &str) -> String {
    format!("url-{}", keyed::file_name(url))
}

/// `builtins.fetchTarball` without a `sha256`, in an impure evaluation: the
/// tree the archive at `url` unpacks to, under `name`.
pub fn fetch_tarball_unhashed(
    ev: &mut Evaluator,
    url: &str,
    name: &str,
    pos: Pos,
) -> EvalResult<StorePath> {
    let local = check_fetch_url(ev, url, pos)?;
    ev.trace().mark_uncacheable();
    fetchable(url, pos)?;
    let shown = http::shown(url);
    fetch_unnamed(ev, url, local, &[], &url_tag(url), name)
        .map(|(sp, ..)| sp)
        .map_err(|e| {
            Error::boxed(
                ErrorKind::Eval,
                format!("unable to download '{shown}': {e}"),
                pos,
            )
        })
}

/// Downloads the archive at `url` (or reads the [`local_file`] it names)
/// into the input store as the tree `name`. Returns its store path, its NAR
/// hash, the newest member time, and the immutable URL the server named, if
/// any. `tag` names the temporary directory.
fn fetch_unnamed(
    ev: &mut Evaluator,
    url: &str,
    local: Option<SrcPath>,
    headers: &[(String, String)],
    tag: &str,
    name: &str,
) -> result::Result<(StorePath, Hash, u64, Option<String>), String> {
    let staged = treestore::stage(tag).ok_or("no cache directory to hold it")?;
    let mut spool = spool::Spool::create_in(staged.dir()).map_err(|e| e.to_string())?;
    let limits = Limits::new(nix_conf(ev.session())).map_err(|e| e.to_string())?;
    let link = match local {
        Some(at) => download(ev, url, Some(at), headers, limits, true, &mut spool).map(|_| None)?,
        None => {
            (http::get_or_read_linked(url, headers, limits, true, &mut spool))
                .map_err(|e| e.to_string())?
                .1
        }
    };
    let (tree, last_modified) =
        spool::Tree::index_dated(spool, limits.max_size).map_err(|e| e.to_string())?;
    let (sp, hash) = store_tree(ev, name, tree)?;
    Ok((sp, hash, last_modified, link))
}

/// The lock file's name for a locked input, else its attrs as a URL.
fn input_name(ev: &Evaluator, attrs: &Attrs) -> String {
    str_attr(attrs, "narHash")
        .and_then(|h| ev.input_names.get(h))
        .unwrap_or_else(|| to_url(attrs))
}

/// The evaluator's connection to the eval store, opened on the first input
/// that is missing from it and kept for the rest of the evaluation. The eval
/// store is nix.conf's `store`, never the `builder` setting: a remote builder
/// has no say in what `import` reads. A `grpc://` store is not a
/// worker-protocol daemon, so there is nothing to open and nothing to
/// substitute with.
#[derive(Default)]
pub struct LazyStore {
    conn: Option<Connection>,
    tried: bool,
    validity: Arc<Mutex<Validity>>,
}

impl Clone for LazyStore {
    /// A fiber's evaluator starts without one: the worker protocol is one
    /// request at a time, so a connection is never shared. The fibers share
    /// the one that answers `valid_in_store`, since each open costs the
    /// daemon a fork (7-9 ms) and each query 60 µs.
    fn clone(&self) -> LazyStore {
        LazyStore {
            validity: self.validity.clone(),
            ..LazyStore::default()
        }
    }
}

impl LazyStore {
    fn get(&mut self, session: &Session) -> Option<&mut Connection> {
        if !self.tried {
            self.tried = true;
            // A missing daemon is not an error: the input store holds the
            // fetched inputs and evaluation writes no store.
            self.conn = eval_store(session).and_then(|t| Connection::open(&t, &mut |_| {}).ok());
        }
        self.conn.as_mut()
    }
}

/// The eval store's answers about what in `/nix/store` is valid, when it is a
/// daemon on this machine: a remote store's database says nothing about the
/// files here.
#[derive(Default)]
struct Validity {
    conn: Option<Connection>,
    tried: bool,
    valid: HashSet<String>,
}

impl Validity {
    /// `None` when there is no local daemon to ask. The first query also asks
    /// about `more`, which the evaluation is likely to ask about next.
    fn registered(
        &mut self,
        session: &Session,
        path: &str,
        more: impl FnOnce() -> Vec<String>,
    ) -> Option<bool> {
        if self.valid.contains(path) {
            return Some(true);
        }
        let mut ask = vec![path.to_string()];
        if !self.tried {
            self.tried = true;
            self.conn = local_daemon(session);
            if self.conn.is_some() {
                ask.extend(more());
            }
        }
        match self.conn.as_mut()?.query_valid_paths(&ask, &mut |_| {}) {
            Ok(v) => {
                self.valid.extend(v);
                Some(self.valid.contains(path))
            }
            Err(_) => {
                self.conn = None;
                None
            }
        }
    }
}

fn eval_store(session: &Session) -> Option<Transport> {
    Transport::parse_worker(&nix_conf(session).store(), &session.env).ok()?
}

pub(crate) fn local_daemon(session: &Session) -> Option<Connection> {
    match eval_store(session)? {
        t @ Transport::Unix(_) => Connection::open(&t, &mut |_| {}).ok(),
        _ => None,
    }
}

/// store-api.cc:isValidPath for a store path whose content `method` and `hash`
/// name. A file or directory there may be what an interrupted build or copy
/// left, which the store never registered. The local daemon answers; without
/// one the bytes must hash to `hash`. Only a valid path's kind is recorded:
/// it cannot change while the path stays valid, and the garbage collector
/// removes what it invalidates.
pub fn valid_in_store(
    ev: &mut Evaluator,
    sp: &StorePath,
    method: IngestionMethod,
    hash: &Hash,
) -> bool {
    let full = sp.to_full_string();
    let validity = ev.store.validity.clone();
    let names = ev.input_names.clone();
    // the lock's other inputs that are on disk, in the same query
    let locked = || {
        names
            .iter()
            .filter_map(|(h, _)| treestore::store_path("source", &parse_nar_hash(&h).ok()?).ok())
            .map(|sp| sp.to_full_string())
            .filter(|p| trace::stat_kind(Path::new(p), true) != trace::Kind::Missing)
            .collect()
    };
    let registered = || {
        validity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .registered(ev.session(), &full, locked)
    };
    match valid_kind(Path::new(&full), method, hash, registered, valid_paths::dir) {
        Some(kind) => {
            ev.trace().stat(full.as_bytes(), true, kind);
            true
        }
        None => false,
    }
}

/// The kind of `path` when it holds a valid store path. `registered` is the
/// store's answer, `None` when there is no store to ask. In that case the
/// content is hashed, unless the cache in `cache_dir` has the path.
fn valid_kind(
    path: &Path,
    method: IngestionMethod,
    hash: &Hash,
    registered: impl FnOnce() -> Option<bool>,
    cache_dir: impl FnOnce() -> Option<PathBuf>,
) -> Option<trace::Kind> {
    let kind = trace::stat_kind(path, true);
    if kind == trace::Kind::Missing {
        return None;
    }
    let valid = match registered() {
        Some(v) => v,
        None => {
            // not followed: the hash of a symlink covers the link, not its target
            let cache = cache_dir().zip(fs::symlink_metadata(path).ok());
            let cached = cache
                .as_ref()
                .is_some_and(|(dir, md)| valid_paths::contains(dir, path, md, method, hash));
            cached || {
                let ok = hashes_to(path, method, hash);
                if let (true, Some((dir, md))) = (ok, &cache) {
                    valid_paths::insert(dir, path, md, method, hash);
                }
                ok
            }
        }
    };
    valid.then_some(kind)
}

fn hashes_to(path: &Path, method: IngestionMethod, hash: &Hash) -> bool {
    let got = match method {
        IngestionMethod::Recursive => {
            nar::nar_hash_filtered(path, hash.algo, &mut |_, _| true).map(|(h, _)| h)
        }
        IngestionMethod::Flat | IngestionMethod::Text => {
            if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
                return false;
            }
            nar::flat_hash(path, hash.algo)
        }
    };
    got.is_ok_and(|g| g == *hash)
}

/// fetchers.cc:getAccessorUnchecked: a locked input carries `__final`, so Nix
/// substitutes its store path before it runs any fetcher. An expression cannot
/// mark an input final, so iets substitutes the tree itself before it fetches.
/// One `QueryValidPaths` with the substitute flag does it: the daemon runs
/// `Store::substitutePaths` and answers with the paths it now has
/// (daemon.cc:performOp, >= 1.27). Nothing is evaluated or built.
fn substitute(ev: &mut Evaluator, store_path: &str) -> bool {
    let session = ev.session().clone();
    let Some(conn) = ev.store.get(&session) else {
        return false;
    };
    // the daemon's own lines, such as a substituter it retries
    let mut said = |e: event::Event| {
        if let event::Event::Log(l) = e {
            log::evaluation_message(&String::from_utf8_lossy(&l.line));
        }
    };
    match conn.substitute_paths(slice::from_ref(&store_path.to_string()), &mut said) {
        Ok(valid) => valid.iter().any(|p| p == store_path),
        Err(e) => {
            log::evaluation_message(&format!("iets: cannot substitute '{store_path}': {e}"));
            false
        }
    }
}

/// A remote input's tree must be readable at its store path so `import` reads
/// exactly what Nix reads. `/nix/store` is used when it has the tree, then the
/// user-level input store; archives and files in neither are downloaded into
/// that, and reads come out of the spool by offset (`crate::treestore`). A
/// reachable daemon is asked to substitute first, since a local copy beats a
/// download. Git inputs use their local checkout or a clone.
/// Never called for the root tree or a `path` input.
pub fn ensure_readable(
    ev: &mut Evaluator,
    sp: &StorePath,
    nar_hash: &Hash,
    attrs: &Attrs,
    pos: Pos,
) -> EvalResult<()> {
    check_local(ev, attrs, pos)?;
    ev.known.lock().entry(sp.clone()).or_default();
    let full = sp.to_full_string();
    if valid_in_store(ev, sp, IngestionMethod::Recursive, nar_hash) {
        return Ok(());
    }
    if let Some(entry) = treestore::get(sp.base_name()) {
        adopt(ev, sp, &entry);
        return Ok(());
    }
    let name = input_name(ev, attrs);
    log::evaluation_message(&format!(
        "iets: input '{name}' is not in the store ({full}), fetching it"
    ));
    let plain_file = str_attr(attrs, "type") == Some("file");
    if substitute(ev, &full) {
        let kind = if plain_file {
            trace::Kind::Regular
        } else {
            trace::Kind::Directory
        };
        ev.trace().stat(full.as_bytes(), true, kind);
        return Ok(());
    }
    if plain_file || is_tarball_type(attrs) {
        let entry = fetch_locked_download(ev, sp, attrs, plain_file, pos)?;
        adopt(ev, sp, &entry);
        return Ok(());
    }
    if str_attr(attrs, "type") == Some("git") {
        return fetch_git_input(ev, sp, nar_hash, &name, attrs, pos);
    }
    bail!(
        ErrorKind::Unsupported,
        pos,
        "iets: input '{name}' of type '{}' is not supported",
        str_attr(attrs, "type").unwrap_or("?")
    )
}

/// Points every read of `sp` at the input store entry, and records the entry in
/// the read set (`crate::treestore::record`).
fn adopt(ev: &mut Evaluator, sp: &StorePath, entry: &StoredTree) {
    ev.known.add(
        sp.clone(),
        SourceOrigin::tree(
            SrcPath::spool(sp.base_name(), b""),
            entry.nar_hash(),
            entry.nar_size(),
        ),
    );
    treestore::record(ev, entry, sp.base_name());
}

/// A directory being built from a revision's entries.
#[derive(Default)]
struct Building(BTreeMap<Vec<u8>, Built>);

enum Built {
    Dir(Building),
    Leaf(spool::Node),
}

impl Building {
    fn dir(&mut self, parts: &[&[u8]]) -> &mut Building {
        let Some((first, rest)) = parts.split_first() else {
            return self;
        };
        let next = self
            .0
            .entry(first.to_vec())
            .or_insert_with(|| Built::Dir(Building::default()));
        if let Built::Leaf(_) = next {
            *next = Built::Dir(Building::default());
        }
        let Built::Dir(d) = next else { unreachable!() };
        d.dir(rest)
    }

    fn node(self) -> spool::Node {
        let entries = self.0.into_iter().map(|(name, b)| match b {
            Built::Dir(d) => (name, d.node()),
            Built::Leaf(n) => (name, n),
        });
        spool::Node::Dir(entries.collect())
    }
}

/// The tree of a revision, readable at the store path `name` and its NAR
/// hash give when this returns (`store_tree`).
pub fn store_commit(
    ev: &mut Evaluator,
    name: &str,
    commit: Commit,
    pos: Pos,
) -> EvalResult<(StorePath, Hash)> {
    let fail = |e: String| Error::boxed(ErrorKind::Io, e, pos);
    let mut file = spool::scratch().map_err(|e| fail(e.to_string()))?;
    let mut offset = 0;
    let mut root = Building::default();
    for (path, entry) in commit.entries {
        let parts: Vec<&[u8]> = path.split(|&b| b == b'/').collect();
        let (last, dirs) = parts.split_last().expect("a path has a part");
        let node = match entry {
            Entry::Empty => {
                root.dir(&parts);
                continue;
            }
            Entry::Symlink(target) => spool::Node::Symlink(target),
            Entry::File { bytes, exec } => {
                file.write_all(&bytes).map_err(|e| fail(e.to_string()))?;
                let size = bytes.len() as u64;
                let at = spool::Blob::Spool {
                    offset,
                    size,
                    sparse: false,
                };
                offset += size;
                spool::Node::File { at, exec }
            }
        };
        root.dir(dirs).0.insert(last.to_vec(), Built::Leaf(node));
    }
    let tree = spool::Tree::spooled(file, root.node());
    store_tree(ev, name, tree).map_err(fail)
}

/// Makes `tree` readable at the store path its NAR hash and `name` give:
/// `/nix/store` when it holds the tree, else the input store, which takes it
/// in when it does not have it.
fn store_tree(
    ev: &mut Evaluator,
    name: &str,
    tree: spool::Tree,
) -> result::Result<(StorePath, Hash), String> {
    let mut h = Hasher::new(HashAlgo::Sha256);
    tree.dump(&mut h).map_err(|e| e.to_string())?;
    let hash = h.finish();
    let sp = treestore::store_path(name, &hash).map_err(|e| e.to_string())?;
    ev.known.lock().entry(sp.clone()).or_default();
    if valid_in_store(ev, &sp, IngestionMethod::Recursive, &hash) {
        return Ok((sp, hash));
    }
    let entry = match treestore::get(sp.base_name()) {
        Some(entry) => entry,
        None => {
            let staged = treestore::stage(sp.base_name())
                .ok_or("iets has no cache directory to hold the tree")?;
            treestore::put(name, IngestionMethod::Recursive, &hash, staged, tree).map_err(|e| {
                match e {
                    Rejected::Io(e) => e.to_string(),
                    _ => "iets cannot keep the tree in the input store".into(),
                }
            })?
        }
    };
    adopt(ev, &sp, &entry);
    Ok((sp, hash))
}

/// tarball.cc:downloadFile for `builtins.fetchurl`: the bytes `url` serves, as
/// the flat fixed output `name` whose bytes hash to `expected`. With it the
/// path is known before the download, so `/nix/store` or the input store may
/// hold it already, as primops/fetchTree.cc:fetch checks first. Without it
/// the download gives the hash. Not substituted, as in Nix (NixOS/nix#4313).
pub fn fetch_file(
    ev: &mut Evaluator,
    url: &str,
    name: &str,
    expected: Option<Hash>,
    pos: Pos,
) -> EvalResult<StorePath> {
    let fail = |e: String| Error::boxed(ErrorKind::Eval, e, pos);
    // before any cache answers, so that what is allowed does not depend on one
    let local = check_fetch_url(ev, url, pos)?;
    let shown = http::shown(url);
    let waiting = || {
        log::evaluation_message(&format!(
            "iets: waiting for another process to download '{shown}'"
        ))
    };
    let (tag, _fetching) = match &expected {
        Some(expected) => {
            let sp = treestore::file_path(name, expected).map_err(|e| fail(e.to_string()))?;
            ev.known.lock().entry(sp.clone()).or_default();
            if valid_in_store(ev, &sp, IngestionMethod::Flat, expected) {
                return Ok(sp);
            }
            if let Some(entry) = treestore::get(sp.base_name()) {
                adopt_file(ev, &sp, &entry, *expected);
                return Ok(sp);
            }
            let fetching = treestore::fetch_lock(sp.base_name(), waiting);
            if let Some(entry) = treestore::reopen(sp.base_name()) {
                adopt_file(ev, &sp, &entry, *expected);
                return Ok(sp);
            }
            (sp.base_name().to_string(), fetching)
        }
        // an impure fetch of what the URL serves now
        None => {
            ev.trace().mark_uncacheable();
            fetchable(url, pos)?;
            let tag = url_tag(url);
            let fetching = treestore::fetch_lock(&tag, waiting);
            (tag, fetching)
        }
    };
    let cannot = |e: String| fail(format!("unable to download '{shown}': {e}"));
    let staged = treestore::stage(&tag)
        .ok_or_else(|| cannot("iets has no cache directory to hold it".into()))?;
    let mut spool = spool::Spool::create_in(staged.dir()).map_err(|e| cannot(e.to_string()))?;
    let limits = Limits::new(nix_conf(ev.session())).map_err(|e| cannot(e.to_string()))?;
    download(ev, url, local, &[], limits, false, &mut spool).map_err(cannot)?;
    let tree = spool::Tree::file(spool).map_err(|e| cannot(e.to_string()))?;
    let expected = match expected {
        Some(expected) => expected,
        None => tree
            .file_hash(HashAlgo::Sha256)
            .map_err(|e| cannot(e.to_string()))?
            .ok_or_else(|| cannot("the download is not one file".into()))?,
    };
    let sp = treestore::file_path(name, &expected).map_err(|e| fail(e.to_string()))?;
    ev.known.lock().entry(sp.clone()).or_default();
    let entry = treestore::put(name, IngestionMethod::Flat, &expected, staged, tree).map_err(
        |e| match e {
            Rejected::Mismatch(got) => {
                // primops/fetchTree.cc:fetch
                let msg = format!(
                    "hash mismatch in file downloaded from '{shown}':\n  specified: {}\n  got:       {}",
                    expected.to_string_with(HashFormat::Nix32, true),
                    got.to_string_with(HashFormat::Nix32, true)
                );
                let mut e = Error::new(ErrorKind::HashMismatch, msg, pos);
                e.hint = Some(format!("set sha256 to '{}'", got.to_sri()));
                Box::new(e)
            }
            Rejected::Io(e) => cannot(e.to_string()),
            Rejected::Unstorable => cannot("iets cannot keep it in the input store".into()),
        },
    )?;
    adopt_file(ev, &sp, &entry, expected);
    Ok(sp)
}

/// The file a `file:` URL names, when a confined evaluation fetches it. The
/// path must pass the allow list, and the bytes are read like `readFile`
/// reads them, so no link leads out
/// (docs/explanation/pure-eval-and-local-sources.md). `None` when the
/// fetcher reads the URL itself: any other URL, an unconfined evaluation,
/// and a URL that `allowed-uris` permits.
fn local_file(ev: &Evaluator, url: &str, pos: Pos) -> EvalResult<Option<SrcPath>> {
    if !ev.confined() || allowed_uris_permits(ev, url) {
        return Ok(None);
    }
    let Some(path) = http::local_path(url) else {
        return Ok(None);
    };
    // the fetcher would resolve it against the working directory, not `/`
    if !path.starts_with('/') {
        bail!(
            ErrorKind::Eval,
            pos,
            "access to URI '{url}' is forbidden in {}",
            store_hooks::mode_name(ev)
        );
    }
    let (_, at) = store_hooks::local_source(ev, path.as_bytes(), pos)?;
    Ok(Some(at))
}

/// Checks a URL that an expression fetches. Returns its [`local_file`], if
/// any. Under `restrict-eval` any other URL needs `allowed-uris`.
fn check_fetch_url(ev: &Evaluator, url: &str, pos: Pos) -> EvalResult<Option<SrcPath>> {
    let local = local_file(ev, url, pos)?;
    if local.is_none() {
        check_uri(ev, url, pos)?;
    }
    Ok(local)
}

/// [`http::get_or_read`], or the read of the [`local_file`] the URL names.
fn download(
    ev: &Evaluator,
    url: &str,
    local: Option<SrcPath>,
    headers: &[(String, String)],
    limits: Limits,
    decompress: bool,
    sink: &mut dyn Write,
) -> result::Result<u64, String> {
    let Some(at) = local else {
        return http::get_or_read(url, headers, limits, decompress, sink)
            .map_err(|e| e.to_string());
    };
    let bytes = at.read(ev, false).map_err(|(_, e)| {
        let path = http::local_path(url).unwrap_or_default();
        format!("cannot read '{path}': {}", crate::error::io_text(&e))
    })?;
    http::put(url, bytes, limits, decompress, sink).map_err(|e| e.to_string())
}

/// In pure evaluation, the source of a locked input that is on this machine
/// passes the allow list before a cache or a fetcher answers for it: the file
/// of a `file:` URL, the repository of a `git` input.
fn check_local(ev: &Evaluator, attrs: &Attrs, pos: Pos) -> EvalResult<()> {
    if !ev.confined() || allowed_uris_permits(ev, &input_uri(attrs)) {
        return Ok(());
    }
    let Some(url) = str_attr(attrs, "url") else {
        return Ok(());
    };
    if str_attr(attrs, "type") == Some("git") {
        if let Some(dir) = fetch_git::local_git_path(url) {
            store_hooks::local_dir(ev, dir.as_bytes(), pos)?;
        }
        return Ok(());
    }
    local_file(ev, url, pos).map(drop)
}

/// [`adopt`] for a flat file, which is addressed by the hash of its bytes and
/// not by its NAR hash.
fn adopt_file(ev: &mut Evaluator, sp: &StorePath, entry: &StoredTree, flat: Hash) {
    ev.known.add(
        sp.clone(),
        SourceOrigin::flat(
            SrcPath::spool(sp.base_name(), b""),
            flat,
            entry.nar_hash(),
            entry.nar_size(),
        ),
    );
    treestore::record(ev, entry, sp.base_name());
}

/// nix.conf, read once: `store` for the eval store and `access-tokens` for the
/// forge headers. The file cannot change under a running evaluation.
pub fn nix_conf(s: &Session) -> &config::Config {
    s.nix_conf
        .get_or_init(|| config::Config::read_in(&s.env, &[]).unwrap_or_default())
}

/// The types whose fetch is "download one archive and unpack it"
/// (github.cc:GitArchiveInputScheme, tarball.cc:TarballInputScheme). `git` is
/// not here: it needs a repository (`fetch_git_input`).
/// `file` is downloaded as-is, without unpacking.
fn is_tarball_type(attrs: &Attrs) -> bool {
    matches!(
        str_attr(attrs, "type").unwrap_or(""),
        "github" | "gitlab" | "sourcehut" | "tarball"
    )
}

/// The types that name a commit of a repository on a forge.
fn is_forge_type(attrs: &Attrs) -> bool {
    matches!(
        str_attr(attrs, "type").unwrap_or(""),
        "github" | "gitlab" | "sourcehut"
    )
}

/// github.cc:getAccessToken: the longest `access-tokens` key that is a prefix of
/// `host/owner/repo` and ends on a path segment, else the entry for the host.
fn access_token(cfg: &config::Config, host: &str, host_and_path: &str) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    let mut for_host = None;
    for entry in cfg.list("access-tokens") {
        let Some((key, value)) = entry.split_once('=') else {
            continue;
        };
        if key == host {
            for_host = Some(value.to_string());
        }
        if host_and_path.starts_with(key)
            && (host_and_path.len() == key.len() || host_and_path.as_bytes()[key.len()] == b'/')
            && best.as_ref().is_none_or(|(len, _)| key.len() > *len)
        {
            best = Some((key.len(), value.to_string()));
        }
    }
    best.map(|(_, v)| v).or(for_host)
}

/// The `Authorization`-style header each forge wants for its token
/// (github.cc:accessHeaderFromToken, one override per scheme).
fn access_header(ty: &str, token: &str) -> (String, String) {
    match ty {
        "sourcehut" => ("Authorization".into(), format!("Bearer {token}")),
        "gitlab" => match token.split_once(':') {
            Some(("OAuth2", t)) => ("Authorization".into(), format!("Bearer {t}")),
            Some(("PAT", t)) => ("Private-token".into(), t.into()),
            Some((name, value)) => (name.into(), value.into()),
            None => (token.into(), token.into()),
        },
        _ => ("Authorization".into(), format!("token {token}")),
    }
}

struct Forge<'a> {
    host: &'a str,
    owner: &'a str,
    repo: &'a str,
    headers: Vec<(String, String)>,
}

fn forge<'a>(cfg: &config::Config, attrs: &'a Attrs) -> result::Result<Forge<'a>, String> {
    let ty = str_attr(attrs, "type").unwrap_or("");
    let owner = str_attr(attrs, "owner").ok_or("the lock has no 'owner'")?;
    let repo = str_attr(attrs, "repo").ok_or("the lock has no 'repo'")?;
    let default_host = match ty {
        "gitlab" => "gitlab.com",
        "sourcehut" => "git.sr.ht",
        _ => "github.com",
    };
    let host = str_attr(attrs, "host").unwrap_or(default_host);
    let headers = access_token(cfg, host, &format!("{host}/{owner}/{repo}"))
        .map(|t| vec![access_header(ty, &t)])
        .unwrap_or_default();
    Ok(Forge {
        host,
        owner,
        repo,
        headers,
    })
}

/// github.cc:getRevFromRef for `github` and `gitlab`: the request that asks
/// the forge which commit `ref` names, `HEAD` without one.
fn ref_url(
    cfg: &config::Config,
    attrs: &Attrs,
) -> result::Result<(String, Vec<(String, String)>), String> {
    let Forge {
        host,
        owner,
        repo,
        headers,
    } = forge(cfg, attrs)?;
    let r#ref = flakeref::encode(str_attr(attrs, "ref").unwrap_or("HEAD"), "/");
    let url = match str_attr(attrs, "type").unwrap_or("") {
        "gitlab" => format!(
            "https://{host}/api/v4/projects/{owner}%2F{repo}/repository/commits?ref_name={ref}"
        ),
        "github" if host == "github.com" => {
            format!("https://api.{host}/repos/{owner}/{repo}/commits/{ref}")
        }
        "github" => format!("https://{host}/api/v3/repos/{owner}/{repo}/commits/{ref}"),
        ty => return Err(format!("iets cannot resolve the ref of a '{ty}' input")),
    };
    Ok((url, headers))
}

/// The `rev` in a forge's answer to [`ref_url`].
fn rev_in(ty: &str, body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let rev = match ty {
        "gitlab" => v.get(0)?.get("id")?,
        _ => v.get("sha")?,
    };
    rev.as_str()
        .filter(|r| flakeref::is_rev(r))
        .map(str::to_owned)
}

/// The commit an unlocked `github` or `gitlab` reference names now. The
/// answer changes with time, so the run is not cached.
pub fn resolve_ref(ev: &mut Evaluator, attrs: &Attrs, pos: Pos) -> EvalResult<String> {
    let name = to_url(attrs);
    let fail = |e: String| {
        Error::boxed(
            ErrorKind::Eval,
            format!("iets: cannot resolve the ref of input '{name}': {e}"),
            pos,
        )
    };
    let cfg = nix_conf(ev.session());
    let (url, headers) = ref_url(cfg, attrs).map_err(fail)?;
    let ttl = cfg.int("tarball-ttl").ok().flatten().unwrap_or(3600);
    let limits = Limits::new(cfg).map_err(|e| fail(e.to_string()))?;
    ev.trace().mark_uncacheable();
    let dir = refs::dir(None);
    if let Some(rev) = dir
        .as_deref()
        .and_then(|d| refs::get(d, &url, Duration::from_secs(ttl)))
    {
        return Ok(rev);
    }
    let mut body = Vec::new();
    http::get(&url, &headers, limits, false, &mut body).map_err(|e| fail(e.to_string()))?;
    let ty = str_attr(attrs, "type").unwrap_or("");
    let rev = rev_in(ty, &body).ok_or_else(|| fail("the forge named no commit".into()))?;
    if let Some(dir) = &dir {
        refs::put(dir, &url, &rev);
    }
    Ok(rev)
}

/// github.cc:getDownloadUrl and tarball.cc: the URL and headers Nix downloads a
/// locked archive input from. The `rev` is the 40 hex digits the lock holds.
fn tarball_url(
    cfg: &config::Config,
    attrs: &Attrs,
) -> result::Result<(String, Vec<(String, String)>), String> {
    let ty = str_attr(attrs, "type").unwrap_or("");
    if ty == "tarball" {
        let url = str_attr(attrs, "url").ok_or("the lock has no 'url'")?;
        return Ok((url.to_string(), Vec::new()));
    }
    let Forge {
        host,
        owner,
        repo,
        headers,
    } = forge(cfg, attrs)?;
    let rev = str_attr(attrs, "rev").ok_or("the lock has no 'rev'")?;
    let url = match ty {
        "gitlab" => format!(
            "https://{host}/api/v4/projects/{owner}%2F{repo}/repository/archive.tar.gz?sha={rev}"
        ),
        "sourcehut" => format!("https://{host}/{owner}/{repo}/archive/{rev}.tar.gz"),
        // With a token the API endpoint; without one the public archive, which
        // has the looser rate limit.
        _ if host != "github.com" => {
            format!("https://{host}/api/v3/repos/{owner}/{repo}/tarball/{rev}")
        }
        _ if headers.is_empty() => {
            format!("https://{host}/{owner}/{repo}/archive/{rev}.tar.gz")
        }
        _ => format!("https://api.{host}/repos/{owner}/{repo}/tarball/{rev}"),
    };
    Ok((url, headers))
}

/// Downloads a file or archive into the input store and checks its NAR
/// against the lock. Nix may download a file into a flat store path first,
/// but fetchTree exposes the recursive store path of the single-file NAR.
fn fetch_locked_download(
    ev: &mut Evaluator,
    sp: &StorePath,
    attrs: &Attrs,
    plain_file: bool,
    pos: Pos,
) -> EvalResult<Arc<StoredTree>> {
    let name = input_name(ev, attrs);
    let fail = |e: String| Error::boxed(ErrorKind::Eval, e, pos);
    let request = if plain_file {
        str_attr(attrs, "url")
            .map(|url| (url.to_string(), Vec::new()))
            .ok_or_else(|| "the lock has no 'url'".to_string())
    } else {
        tarball_url(nix_conf(ev.session()), attrs)
    };
    let (url, headers) =
        request.map_err(|e| fail(format!("iets: cannot fetch input '{name}': {e}")))?;
    let expected = str_attr(attrs, "narHash")
        .and_then(|h| parse_nar_hash(h).ok())
        .ok_or_else(|| fail(format!("iets: input '{name}' has no usable 'narHash'")))?;

    let _fetching = treestore::fetch_lock(sp.base_name(), || {
        log::evaluation_message(&format!(
            "iets: waiting for another process to fetch input '{name}'"
        ))
    });
    if let Some(entry) = treestore::reopen(sp.base_name()) {
        return Ok(entry);
    }
    let staged = treestore::stage(sp.base_name()).ok_or_else(|| {
        fail(format!(
            "iets: cannot fetch input '{name}': no cache directory to hold it"
        ))
    })?;
    let mut spool = spool::Spool::create_in(staged.dir())
        .map_err(|e| fail(format!("iets: cannot fetch input '{name}': {e}")))?;
    let limits = Limits::new(nix_conf(ev.session()))
        .map_err(|e| fail(format!("iets: cannot fetch input '{name}': {e}")))?;
    let local = local_file(ev, &url, pos)?;
    download(ev, &url, local, &headers, limits, !plain_file, &mut spool)
        .map_err(|e| fail(format!("iets: cannot fetch input '{name}': {e}")))?;
    let tree = if plain_file {
        spool::Tree::file(spool)
            .map_err(|e| fail(format!("iets: cannot read input '{name}': {e}")))?
    } else {
        spool::Tree::index(spool, limits.max_size)
            .map_err(|e| fail(format!("iets: cannot unpack input '{name}': {e}")))?
    };

    // the store verifies the tree against the lock's hash and names it by
    // what it hashes to, so a wrong tree is never named, read or uploaded
    treestore::put(
        sp.name(),
        IngestionMethod::Recursive,
        &expected,
        staged,
        tree,
    )
    .map_err(|e| match e {
        Rejected::Mismatch(got) => {
            let msg = format!(
                "iets: NAR hash mismatch in input '{name}' ({}): expected '{}' \
                 but the tree iets fetched hashes to '{}'",
                crate::fetch::http::shown(&url),
                expected.to_sri(),
                got.to_sri()
            );
            Error::hash_mismatch(msg, &got, None, pos)
        }
        Rejected::Io(e) => Error::boxed(
            ErrorKind::Io,
            format!("iets: cannot hash the tree of input '{name}': {e}"),
            pos,
        ),
        Rejected::Unstorable => fail(format!(
            "iets: cannot keep the fetched input '{name}' in the input store"
        )),
    })
}

/// A Git input must hash to the tree named by the lock.
fn fetch_git_input(
    ev: &mut Evaluator,
    sp: &StorePath,
    nar_hash: &Hash,
    name: &str,
    attrs: &Attrs,
    pos: Pos,
) -> EvalResult<()> {
    let url = str_attr(attrs, "url").unwrap_or("");
    // older locks keep a flake's `dir` in the URL (git.cc:getRepoInfo)
    let url = match url.split_once('?') {
        Some((base, q)) => {
            let rest: Vec<&str> = q.split('&').filter(|p| !p.starts_with("dir=")).collect();
            match rest.is_empty() {
                true => base.to_string(),
                false => format!("{base}?{}", rest.join("&")),
            }
        }
        None => url.to_string(),
    };
    let tree = fetch_git::tree(ev, attrs, &url, name, pos)?;
    if tree.path != *sp {
        let got = str_attr(&tree.attrs, "narHash").unwrap_or("");
        let mut e = Error::new(
            ErrorKind::HashMismatch,
            format!(
                "NAR hash mismatch in input '{name}' ({}), expected '{}' but got '{got}'",
                to_url(attrs),
                nar_hash.to_sri()
            ),
            pos,
        );
        e.hint = Some(
            "git gave a different tree than the lock names. A .gitattributes filter, \
             'export-subst' or a submodule can cause that. Run 'nix flake update' \
             to lock the tree git gives."
                .into(),
        );
        return Err(Box::new(e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Env;
    use crate::eval::EvalConfig;
    use crate::sys;
    #[cfg(unix)]
    use crate::sys::fs::symlink;
    use rstest::rstest;
    use tempfile::tempdir;

    use IngestionMethod::{Flat, Recursive};
    use trace::Kind::{Directory, Regular};

    #[test]
    fn nix_conf_reads_its_own_sessions_environment() {
        let ambient = Session::with_env(Env::isolated());
        let _entered = ambient.enter();
        let owner = Session::with_env(Env::isolated().with([
            ("NIX_CONFIG", "cores = 3"),
            ("NIX_DAEMON_SOCKET_PATH", "/owner/socket"),
        ]));
        assert_eq!(
            eval_store(&owner),
            Some(Transport::Unix("/owner/socket".into()))
        );
        assert_eq!(nix_conf(&owner).str("cores"), Some("3"));
        assert!(Arc::ptr_eq(&Session::current(), &ambient));
    }

    #[test]
    fn an_archive_is_stored_under_the_hash_of_its_tree() {
        let dir = tempdir().unwrap();
        let session = Session::with_env(Env::isolated());
        let _entered = session.enter();
        session.set_cache_dir(dir.path().join("cache").to_str().unwrap());
        let archive = dir.path().join("a.tar.gz");
        let members = [
            ("top/", tar::EntryType::Directory, 0o755, &b""[..]),
            ("top/f", tar::EntryType::Regular, 0o644, b"x"),
        ];
        fs::write(&archive, spool::tests::tar_gz(&members)).unwrap();
        let mut ev = EvalConfig::new().session(session.clone()).build();
        let internal = sys::path_to_internal(&archive);
        let url = format!("file://{}", String::from_utf8(internal).unwrap());

        let (_, hash, ..) = fetch_unnamed(&mut ev, &url, None, &[], "r", "source").unwrap();
        let sp = treestore::store_path("source", &hash).unwrap();
        let entry = treestore::get(sp.base_name()).expect("the tree is stored");
        assert_eq!(entry.nar_hash(), hash);
        assert_eq!(entry.read(b"f").unwrap(), b"x");
        assert_eq!(
            fetch_unnamed(&mut ev, &url, None, &[], "r", "source")
                .unwrap()
                .1,
            hash
        );
    }

    #[test]
    fn only_an_impure_evaluation_fetches_a_tarball_without_a_hash() {
        let dir = tempdir().unwrap();
        let session = Session::with_env(Env::isolated());
        let _entered = session.enter();
        session.set_cache_dir(dir.path().join("cache").to_str().unwrap());
        let archive = dir.path().join("a.tar");
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        header.set_mtime(1_700_000_000);
        tar.append_data(&mut header, "top/f", &b"x"[..]).unwrap();
        fs::write(&archive, tar.into_inner().unwrap()).unwrap();
        let internal = sys::path_to_internal(&archive);
        let url = format!("file://{}", String::from_utf8(internal).unwrap());
        let input = attrs(&[("type", "tarball"), ("url", &url)]);

        let mut pure = EvalConfig::new()
            .session(session.clone())
            .pure(true)
            .build();
        assert!(locked(&mut pure, &input, Pos::NONE).is_err());

        let mut ev = EvalConfig::new()
            .session(session.clone())
            .pure(false)
            .build();
        let Ok(tree) = locked(&mut ev, &input, Pos::NONE) else {
            panic!("the tarball was not fetched");
        };
        let entry = treestore::get(tree.path.base_name()).expect("the tree is stored");
        assert_eq!(entry.read(b"f").unwrap(), b"x");
        assert_eq!(
            str_attr(&tree.attrs, "narHash"),
            Some(entry.nar_hash().to_sri().as_str())
        );
        assert_eq!(
            tree.attrs.get("lastModified"),
            Some(&AttrVal::Int(1_700_000_000))
        );
    }

    fn attrs(pairs: &[(&str, &str)]) -> Attrs {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), AttrVal::Str((*v).to_string())))
            .collect()
    }

    fn conf(text: &str) -> config::Config {
        let mut c = config::Config::empty();
        c.apply(text, Path::new("test")).unwrap();
        c
    }

    const REV: &str = "b1d9ab70662946ef0850d488da1c9019f3a9752a";

    #[test]
    fn download_urls_match_the_fetchers() {
        let none = conf("");
        let gh = attrs(&[
            ("type", "github"),
            ("owner", "numtide"),
            ("repo", "flake-utils"),
            ("rev", REV),
        ]);
        assert_eq!(
            tarball_url(&none, &gh).unwrap(),
            (
                format!("https://github.com/numtide/flake-utils/archive/{REV}.tar.gz"),
                vec![]
            )
        );
        // A token moves github.com to the API endpoint (github.cc:getDownloadUrl).
        assert_eq!(
            tarball_url(&conf("access-tokens = github.com=T"), &gh).unwrap(),
            (
                format!("https://api.github.com/repos/numtide/flake-utils/tarball/{REV}"),
                vec![("Authorization".into(), "token T".into())]
            )
        );
        let mut ghe = gh.clone();
        ghe.insert("host".into(), AttrVal::Str("git.corp".into()));
        assert_eq!(
            tarball_url(&none, &ghe).unwrap().0,
            format!("https://git.corp/api/v3/repos/numtide/flake-utils/tarball/{REV}")
        );

        let gl = attrs(&[
            ("type", "gitlab"),
            ("owner", "o"),
            ("repo", "r"),
            ("rev", REV),
        ]);
        assert_eq!(
            tarball_url(&conf("access-tokens = gitlab.com=PAT:T"), &gl).unwrap(),
            (
                format!(
                    "https://gitlab.com/api/v4/projects/o%2Fr/repository/archive.tar.gz?sha={REV}"
                ),
                vec![("Private-token".into(), "T".into())]
            )
        );
        assert_eq!(
            tarball_url(&conf("access-tokens = gitlab.com=OAuth2:T"), &gl)
                .unwrap()
                .1,
            vec![("Authorization".into(), "Bearer T".into())]
        );

        let sh = attrs(&[
            ("type", "sourcehut"),
            ("owner", "~o"),
            ("repo", "r"),
            ("rev", REV),
        ]);
        assert_eq!(
            tarball_url(&conf("access-tokens = git.sr.ht=T"), &sh).unwrap(),
            (
                format!("https://git.sr.ht/~o/r/archive/{REV}.tar.gz"),
                vec![("Authorization".into(), "Bearer T".into())]
            )
        );

        let tb = attrs(&[("type", "tarball"), ("url", "https://x.example/a.tar.xz")]);
        assert_eq!(
            tarball_url(&none, &tb).unwrap(),
            ("https://x.example/a.tar.xz".to_string(), vec![])
        );

        assert!(tarball_url(&none, &attrs(&[("type", "github")])).is_err());
    }

    #[test]
    fn ref_urls_match_the_fetchers() {
        let none = conf("");
        let of = |pairs: &[(&str, &str)]| {
            let mut a = attrs(&[("owner", "o"), ("repo", "r")]);
            a.extend(attrs(pairs));
            ref_url(&none, &a).map(|(url, _)| url)
        };
        assert_eq!(
            of(&[("type", "github"), ("ref", "v1")]).unwrap(),
            "https://api.github.com/repos/o/r/commits/v1"
        );
        assert_eq!(
            of(&[("type", "github"), ("host", "ghe.example")]).unwrap(),
            "https://ghe.example/api/v3/repos/o/r/commits/HEAD"
        );
        assert_eq!(
            of(&[("type", "gitlab"), ("ref", "main")]).unwrap(),
            "https://gitlab.com/api/v4/projects/o%2Fr/repository/commits?ref_name=main"
        );
        assert_eq!(
            of(&[("type", "gitlab"), ("ref", "a/b&c")]).unwrap(),
            "https://gitlab.com/api/v4/projects/o%2Fr/repository/commits?ref_name=a/b%26c"
        );
        assert_eq!(
            of(&[("type", "github"), ("ref", "a/b%2Fc?d")]).unwrap(),
            "https://api.github.com/repos/o/r/commits/a/b%252Fc%3Fd"
        );
        assert!(of(&[("type", "sourcehut")]).is_err());

        let gh = attrs(&[("type", "github"), ("owner", "o"), ("repo", "r")]);
        let (_, headers) = ref_url(&conf("access-tokens = github.com=T"), &gh).unwrap();
        assert_eq!(headers, [("Authorization".into(), "token T".into())]);
    }

    #[test]
    fn the_rev_is_read_from_each_forge_answer() {
        let gh = format!(r#"{{"sha":"{REV}","commit":{{}}}}"#);
        assert_eq!(rev_in("github", gh.as_bytes()).as_deref(), Some(REV));
        let gl = format!(r#"[{{"id":"{REV}"}},{{"id":"x"}}]"#);
        assert_eq!(rev_in("gitlab", gl.as_bytes()).as_deref(), Some(REV));
        assert_eq!(rev_in("gitlab", b"[]"), None);
        assert_eq!(rev_in("github", br#"{"sha":"main"}"#), None);
        assert_eq!(rev_in("github", b"Not Found"), None);
    }

    /// github.cc:getAccessToken: the longest key that is a prefix of
    /// `host/owner/repo` on a path boundary wins, else the host's own entry.
    #[test]
    fn access_tokens_match_the_longest_prefix() {
        let c = conf(
            "access-tokens = github.com=host github.com/a=owner github.com/a/b=repo github.com/ab=other",
        );
        assert_eq!(
            access_token(&c, "github.com", "github.com/a/b").as_deref(),
            Some("repo")
        );
        assert_eq!(
            access_token(&c, "github.com", "github.com/a/c").as_deref(),
            Some("owner")
        );
        assert_eq!(
            access_token(&c, "github.com", "github.com/ab/c").as_deref(),
            Some("other")
        );
        assert_eq!(
            access_token(&c, "github.com", "github.com/z/y").as_deref(),
            Some("host")
        );
        assert_eq!(access_token(&c, "gitlab.com", "gitlab.com/z/y"), None);
    }

    /// A `rev` that is no commit hash names no fixed tree.
    #[test]
    fn a_branch_name_as_rev_is_an_unlocked_input() {
        let session = Session::with_env(Env::isolated());
        let _entered = session.enter();
        let mut ev = EvalConfig::new().session(session.clone()).build();
        let input = attrs(&[
            ("type", "github"),
            ("owner", "o"),
            ("repo", "r"),
            ("rev", "main"),
        ]);
        let Err(e) = locked(&mut ev, &input, Pos::NONE) else {
            panic!("a branch name was fetched");
        };
        assert_eq!(e.kind, ErrorKind::Unsupported);
        assert!(e.msg.contains("cannot fetch unlocked input"), "{}", e.msg);
    }

    #[rstest]
    #[case("github", true)]
    #[case("gitlab", true)]
    #[case("sourcehut", true)]
    #[case("tarball", true)]
    #[case("git", false)]
    #[case("hg", false)]
    #[case("path", false)]
    #[case("file", false)]
    fn only_the_archive_types_are_fetched_by_iets(#[case] ty: &str, #[case] want: bool) {
        assert_eq!(is_tarball_type(&attrs(&[("type", ty)])), want);
    }

    #[test]
    fn a_leftover_is_not_a_valid_path() {
        let d = tempdir().unwrap();
        fs::create_dir_all(d.path().join("tree")).unwrap();
        fs::write(d.path().join("tree/f"), b"hi\n").unwrap();
        fs::write(d.path().join("file"), b"hi\n").unwrap();
        let mut h = Hasher::new(HashAlgo::Sha256);
        h.update(b"hi\n");
        let flat = h.finish();
        let tree = nar::nar_hash(&d.path().join("tree")).unwrap();
        let no_store = || None;

        assert_eq!(
            valid_kind(&d.path().join("file"), Flat, &flat, no_store, || None),
            Some(Regular)
        );
        assert_eq!(
            valid_kind(&d.path().join("tree"), Recursive, &tree, no_store, || None),
            Some(Directory)
        );
        assert_eq!(
            valid_kind(&d.path().join("tree"), Flat, &flat, no_store, || None),
            None
        );
        assert_eq!(
            valid_kind(&d.path().join("file"), Recursive, &tree, no_store, || None),
            None
        );
        assert_eq!(
            valid_kind(&d.path().join("file"), Flat, &flat, || Some(false), || None),
            None
        );
        assert_eq!(
            valid_kind(&d.path().join("file"), Flat, &tree, || Some(true), || None),
            Some(Regular)
        );
        let asked = || -> Option<bool> { panic!("a missing path needs no store") };
        assert_eq!(
            valid_kind(&d.path().join("gone"), Flat, &flat, asked, || None),
            None
        );

        fs::write(d.path().join("file"), b"half").unwrap();
        fs::write(d.path().join("tree/f"), b"half").unwrap();
        assert_eq!(
            valid_kind(&d.path().join("file"), Flat, &flat, no_store, || None),
            None
        );
        assert_eq!(
            valid_kind(&d.path().join("tree"), Recursive, &tree, no_store, || None),
            None
        );
    }

    #[test]
    fn a_checked_path_is_not_hashed_again() {
        let d = tempdir().unwrap();
        let tree = d.path().join("tree");
        let cache = d.path().join("valid-paths");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("f"), b"hi\n").unwrap();
        let hash = nar::nar_hash(&tree).unwrap();
        let other = nar::nar_hash(d.path()).unwrap();
        let valid = |hash| valid_kind(&tree, Recursive, hash, || None, || Some(cache.clone()));

        assert_eq!(valid(&other), None);
        assert_eq!(valid(&hash), Some(Directory));
        // not hashed again, so the changed file is not detected
        fs::write(tree.join("f"), b"changed").unwrap();
        assert_eq!(valid(&hash), Some(Directory));
        assert_eq!(valid(&other), None);

        // a new directory at the same path is hashed; the placeholder keeps
        // it from getting the old inode number
        fs::remove_dir_all(&tree).unwrap();
        fs::create_dir(d.path().join("placeholder")).unwrap();
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("f"), b"half").unwrap();
        assert_eq!(valid(&hash), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_root_symlink_is_hashed_again() {
        let d = tempdir().unwrap();
        let link = d.path().join("link");
        let cache = d.path().join("valid-paths");
        fs::create_dir(d.path().join("a")).unwrap();
        symlink("a", &link).unwrap();
        let hash = nar::nar_hash(&link).unwrap();
        let valid = || valid_kind(&link, Recursive, &hash, || None, || Some(cache.clone()));

        assert_eq!(valid(), Some(Directory));
        fs::remove_file(&link).unwrap();
        symlink("./a", &link).unwrap();
        assert_eq!(valid(), None);
    }

    #[rstest]
    #[case::no_prefix(&[], "https://example.org/a", false)]
    #[case::empty_prefix(&[""], "https://example.org/a", false)]
    #[case::equal(&["https://example.org/a"], "https://example.org/a", true)]
    #[case::below(&["https://example.org"], "https://example.org/a/b", true)]
    #[case::below_slash(&["https://example.org/"], "https://example.org/a/b", true)]
    #[case::not_at_a_slash(&["https://github.co"], "https://github.com/a/b", false)]
    #[case::scheme(&["https:"], "https://example.org/a", true)]
    #[case::flake_scheme(&["github:"], "github:NixOS/nixpkgs", true)]
    #[case::compound_scheme(&["git+https:"], "git+https://example.org/repo", true)]
    #[case::bad_scheme(&["1bad:"], "1bad:opaque", false)]
    #[case::port_is_no_scheme(&["https://example.org:"], "https://example.org:8443/a", false)]
    fn is_allowed_uri_follows_nix_prefix_rules(
        #[case] prefixes: &[&str],
        #[case] uri: &str,
        #[case] allowed: bool,
    ) {
        let list: Vec<String> = prefixes.iter().map(|s| s.to_string()).collect();
        assert_eq!(is_allowed_uri(uri, &list), allowed);
    }
}

/// A tarball-shaped input before it has a `narHash`: `attrs` name a revision
/// (`github`, `gitlab`, `sourcehut`) or a URL (`tarball`). Downloads it into
/// the input store, which names it by what it hashes to. Gives the store
/// path, the `narHash`, the latest mtime in the archive, which Nix locks
/// as `lastModified`, and the immutable URL the server named, if any.
pub fn fetch_unlocked_tarball(
    ev: &mut Evaluator,
    attrs: &Attrs,
    pos: Pos,
) -> EvalResult<(StorePath, Hash, i64, Option<String>)> {
    let name = input_name(ev, attrs);
    let fail = |e: String| {
        Error::boxed(
            ErrorKind::Eval,
            format!("iets: cannot fetch input '{name}': {e}"),
            pos,
        )
    };
    let plain_file = str_attr(attrs, "type") == Some("file");
    let (url, headers) = match plain_file {
        true => (
            str_attr(attrs, "url").unwrap_or_default().to_string(),
            Vec::new(),
        ),
        false => tarball_url(nix_conf(ev.session()), attrs).map_err(fail)?,
    };
    let staging = format!("unlocked-{}", &blake3::hash(url.as_bytes()).to_hex()[..32]);
    let staged =
        treestore::stage(&staging).ok_or_else(|| fail("no cache directory to hold it".into()))?;
    let mut spool = spool::Spool::create_in(staged.dir()).map_err(|e| fail(e.to_string()))?;
    let limits = Limits::new(nix_conf(ev.session())).map_err(|e| fail(e.to_string()))?;
    log::line(&format!("iets: fetching input '{name}' to lock it"));
    download(ev, &url, None, &headers, limits, !plain_file, &mut spool).map_err(fail)?;
    let immutable = None;
    let (tree, newest) = match plain_file {
        true => (
            spool::Tree::file(spool).map_err(|e| fail(e.to_string()))?,
            0,
        ),
        false => {
            spool::Tree::index_dated(spool, limits.max_size).map_err(|e| fail(e.to_string()))?
        }
    };
    let newest = newest as i64;
    let mut h = Hasher::new(HashAlgo::Sha256);
    tree.dump(&mut h).map_err(|e| fail(e.to_string()))?;
    let hash = h.finish();
    let sp = treestore::store_path("source", &hash).map_err(|e| fail(e.to_string()))?;
    ev.known.lock().entry(sp.clone()).or_default();
    if valid_in_store(ev, &sp, IngestionMethod::Recursive, &hash) {
        return Ok((sp, hash, newest, immutable));
    }
    let entry = match treestore::get(sp.base_name()) {
        Some(entry) => entry,
        None => treestore::put("source", IngestionMethod::Recursive, &hash, staged, tree)
            .map_err(|_| fail("cannot keep it in the input store".into()))?,
    };
    adopt(ev, &sp, &entry);
    Ok((sp, hash, newest, immutable))
}

/// The `(rev, name)` pairs a Git server advertises over smart HTTP, as `git
/// ls-remote` lists them: `HEAD` and the peeled `^{}` entries of tags among
/// them.
pub fn ls_remote(
    ev: &Evaluator,
    url: &str,
    headers: &[(String, String)],
) -> result::Result<Vec<(String, String)>, String> {
    let limits = Limits::new(nix_conf(ev.session())).map_err(|e| e.to_string())?;
    let mut body = Vec::new();
    let at = format!(
        "{}/info/refs?service=git-upload-pack",
        url.trim_end_matches('/')
    );
    http::get(&at, headers, limits, false, &mut body).map_err(|e| e.to_string())?;
    parse_ref_advertisement(&body)
}

fn parse_ref_advertisement(b: &[u8]) -> result::Result<Vec<(String, String)>, String> {
    let bad = || "the server sent a malformed ref advertisement".to_string();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= b.len() {
        let len = str::from_utf8(&b[i..i + 4])
            .ok()
            .and_then(|h| usize::from_str_radix(h, 16).ok())
            .ok_or_else(bad)?;
        if len == 0 {
            i += 4;
            continue;
        }
        if len < 4 || i + len > b.len() {
            return Err(bad());
        }
        let line = &b[i + 4..i + len];
        i += len;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if line.starts_with(b"#") {
            continue;
        }
        let line = line.split(|&c| c == 0).next().unwrap_or(line);
        let Some(sp) = line.iter().position(|&c| c == b' ') else {
            continue;
        };
        out.push((
            String::from_utf8_lossy(&line[..sp]).into_owned(),
            String::from_utf8_lossy(&line[sp + 1..]).into_owned(),
        ));
    }
    Ok(out)
}

/// The revision `want` names among `refs`, as git.cc resolves a ref: `HEAD`
/// for none, else the branch, then the tag (peeled), then the full name.
pub fn pick_ref(refs: &[(String, String)], want: Option<&str>) -> Option<(String, String)> {
    let find = |name: &str| {
        refs.iter()
            .find(|(_, n)| n == name)
            .map(|(r, _)| (r.clone(), name.to_string()))
    };
    let Some(want) = want else {
        return find("HEAD");
    };
    if want.starts_with("refs/") {
        return find(&format!("{want}^{{}}"))
            .map(|(r, _)| (r, want.to_string()))
            .or_else(|| find(want));
    }
    find(&format!("refs/heads/{want}"))
        .or_else(|| {
            find(&format!("refs/tags/{want}^{{}}")).map(|(r, _)| (r, format!("refs/tags/{want}")))
        })
        .or_else(|| find(&format!("refs/tags/{want}")))
}

/// The URL `git` clones a forge input from, and the headers its token needs.
pub fn forge_git_url(
    ev: &Evaluator,
    attrs: &Attrs,
) -> result::Result<(String, Vec<(String, String)>), String> {
    let ty = str_attr(attrs, "type").unwrap_or("");
    let owner = str_attr(attrs, "owner").ok_or("the input has no 'owner'")?;
    let repo = str_attr(attrs, "repo").ok_or("the input has no 'repo'")?;
    let default_host = match ty {
        "gitlab" => "gitlab.com",
        "sourcehut" => "git.sr.ht",
        _ => "github.com",
    };
    let host = str_attr(attrs, "host").unwrap_or(default_host);
    let headers = access_token(
        nix_conf(ev.session()),
        host,
        &format!("{host}/{owner}/{repo}"),
    )
    .map(|t| vec![access_header(ty, &t)])
    .unwrap_or_default();
    let url = match ty {
        "sourcehut" => format!("https://{host}/{owner}/{repo}"),
        _ => format!("https://{host}/{owner}/{repo}.git"),
    };
    Ok((url, headers))
}

/// A clone of the Git repository at `url` in the iets cache, with `want`
/// fetched into it: a revision, a ref, or `HEAD` for none. Gives the clone
/// and the revision. The clone keeps the whole history, which `revCount`
/// needs.
pub fn git_clone(url: &str, want: Option<&str>) -> result::Result<(PathBuf, String), String> {
    let root = cachefs::root(None).ok_or("iets has no cache directory for Git clones")?;
    let dir = root
        .join("git")
        .join(&blake3::hash(url.as_bytes()).to_hex()[..32]);
    let git = |args: &[&str]| -> result::Result<Vec<u8>, String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if !out.status.success() {
            return Err(format!("git {} failed for '{url}'", args.join(" ")));
        }
        Ok(out.stdout)
    };
    if !dir.join("HEAD").exists() {
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        git(&["init", "--bare", "-q"])?;
    }
    let is_rev = |s: &str| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit());
    match want {
        Some(rev) if is_rev(rev) => {
            if git(&["cat-file", "-e", &format!("{rev}^{{commit}}")]).is_err() {
                git(&["fetch", "-q", "--no-tags", url, rev])?;
            }
            Ok((dir, rev.to_string()))
        }
        _ => {
            let spec = format!("+{}:refs/iets/want", want.unwrap_or("HEAD"));
            git(&["fetch", "-q", "--no-tags", url, &spec])?;
            let rev = git(&["rev-parse", "refs/iets/want^{commit}"])?;
            Ok((dir, String::from_utf8_lossy(&rev).trim().to_string()))
        }
    }
}

/// git.cc:getDefaultRef: the ref `HEAD` names in the repository at `at`, a
/// directory or a URL; `HEAD` itself when it names none.
pub fn git_head_ref(at: &str, local: bool) -> String {
    let args: &[&str] = match local {
        true => &["-C", at, "symbolic-ref", "-q", "HEAD"],
        false => &["ls-remote", "--symref", at, "HEAD"],
    };
    let out = Command::new("git")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let text = out.map(|o| o.stdout).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let line = text.lines().next().unwrap_or("");
    let name = match local {
        true => line.trim(),
        false => line
            .strip_prefix("ref: ")
            .and_then(|l| l.split_whitespace().next())
            .unwrap_or(""),
    };
    match name {
        "" => "HEAD".into(),
        name => name.into(),
    }
}

/// Whether the work tree at `root` differs from its `HEAD`. A bare
/// repository has no work tree and is never dirty.
pub fn git_dirty(root: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
}

/// registry.cc: the entries of the user, system and global registries, in
/// that order of precedence, as `(from, to)` attribute maps.
pub fn flake_registry(
    ev: &Evaluator,
) -> Vec<(
    serde_json::Map<String, serde_json::Value>,
    serde_json::Map<String, serde_json::Value>,
)> {
    let mut files: Vec<Vec<u8>> = Vec::new();
    let user = config::config_home().join("nix/registry.json");
    files.extend(fs::read(user).ok());
    files.extend(fs::read("/etc/nix/registry.json").ok());
    let global = nix_conf(ev.session())
        .str("flake-registry")
        .unwrap_or("https://channels.nixos.org/flake-registry.json")
        .to_string();
    if !global.is_empty() {
        if global.starts_with('/') {
            files.extend(fs::read(&global).ok());
        } else if let Ok(limits) = Limits::new(nix_conf(ev.session())) {
            let mut body = Vec::new();
            if http::get(&global, &[], limits, true, &mut body).is_ok() {
                files.push(body);
            }
        }
    }
    let mut out = Vec::new();
    for bytes in files {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        for f in v["flakes"].as_array().into_iter().flatten() {
            if let (Some(from), Some(to)) = (f["from"].as_object(), f["to"].as_object()) {
                out.push((from.clone(), to.clone()));
            }
        }
    }
    out
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    fn pkt(s: &str) -> String {
        format!("{:04x}{s}", s.len() + 4)
    }

    #[test]
    fn a_ref_advertisement_lists_refs_and_picks_like_git() {
        let body = format!(
            "{}0000{}{}{}{}0000",
            pkt("# service=git-upload-pack\n"),
            pkt("aaaa HEAD\0multi_ack symref=HEAD:refs/heads/main\n"),
            pkt("aaaa refs/heads/main\n"),
            pkt("bbbb refs/tags/v1\n"),
            pkt("cccc refs/tags/v1^{}\n"),
        );
        let refs = parse_ref_advertisement(body.as_bytes()).unwrap();
        assert_eq!(refs.len(), 4);
        assert_eq!(pick_ref(&refs, None).unwrap().0, "aaaa");
        assert_eq!(pick_ref(&refs, Some("main")).unwrap().0, "aaaa");
        // a tag resolves to the commit it peels to
        assert_eq!(
            pick_ref(&refs, Some("v1")).unwrap(),
            ("cccc".into(), "refs/tags/v1".into())
        );
        assert!(pick_ref(&refs, Some("nope")).is_none());
    }
}
