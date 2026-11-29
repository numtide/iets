//! Tracing evaluation cache: the read set an evaluation records, its
//! validation against the file system, and the on-disk entry. Design:
//! docs/explanation/caching.md.

pub mod key;
pub mod run;
pub mod store;
pub mod validate;
pub mod watch;
pub mod wire;

use crate::sys::OsStrExt;
use crate::sys::{
    self,
    fs::{ctime_ns, file_id, is_executable, mtime_ns, mtime_secs},
    link_target,
};
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::env::var_os;
use std::ffi::OsStr;
use std::io::ErrorKind::{NotADirectory, NotFound};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io, mem};

use crate::cachefs;
use crate::store::hash::{Hash, HashAlgo};
use crate::store::nar::{self, FileType};
use sha2::{Digest, Sha256};

pub type Digest32 = [u8; 32];

/// What a stat saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Missing,
    Regular,
    Directory,
    Symlink,
    Other,
}

impl Kind {
    /// Classify the file type supplied by a directory entry.
    pub fn of_file_type(ft: &fs::FileType) -> Kind {
        nar_kind(FileType::of(*ft))
    }

    pub fn of(r: &io::Result<fs::Metadata>) -> Kind {
        Self::observed(r).unwrap_or(Kind::Missing)
    }

    /// Only a missing path or a non-directory ancestor proves absence.
    fn observed(r: &io::Result<fs::Metadata>) -> Result<Kind, &io::Error> {
        Kind::observed_kind(r.as_ref().map(|m| Kind::of_file_type(&m.file_type())))
    }

    /// [`Self::observed`] of a type that was not read from `Metadata`.
    pub(crate) fn observed_kind(r: Result<Kind, &io::Error>) -> Result<Kind, &io::Error> {
        match r {
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => Ok(Kind::Missing),
            r => r,
        }
    }

    pub fn to_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(b: u8) -> Option<Kind> {
        Some(match b {
            0 => Kind::Missing,
            1 => Kind::Regular,
            2 => Kind::Directory,
            3 => Kind::Symlink,
            4 => Kind::Other,
            _ => return None,
        })
    }
}

/// The filter result of a `filterSource`/`builtins.path` copy: every entry
/// the filter was asked about (hashed) and the ones it accepted.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Filtered {
    /// `None` when the accepted set came from outside the tree (a git
    /// index), so entries the set does not name cannot change the result.
    pub seen_hash: Option<Digest32>,
    /// Absolute paths, sorted.
    pub accepted: Vec<Vec<u8>>,
}

/// One observation of the outside world.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Obs {
    File {
        path: Vec<u8>,
        /// False when the final component was independently observed as regular.
        follow: bool,
        size: u64,
        mtime_ns: i64,
        /// A copy can preserve the mtime. Writes in the same filesystem
        /// timestamp tick can also share this kernel-supplied change time.
        ctime_ns: i64,
        dev: u64,
        ino: u64,
        hash: Digest32,
    },
    Dir {
        path: Vec<u8>,
        hash: Digest32,
    },
    Stat {
        path: Vec<u8>,
        follow: bool,
        kind: Kind,
    },
    Tree {
        root: Vec<u8>,
        nar_hash: Digest32,
        /// UNTRUSTED_TREE requires checking the NAR content.
        stat_hash: Digest32,
        filtered: Option<Filtered>,
        /// The newest `lstat` mtime in the tree, in seconds, when the
        /// evaluation saw it: a `path:` input's `lastModified`. A tree with
        /// the same bytes and another date is then another answer.
        newest: Option<i64>,
    },
    Canon {
        path: Vec<u8>,
        target: Option<Vec<u8>>,
    },
    /// A host component examined by a path resolver. A miss records
    /// that it did not redirect the walk, including when it did not exist.
    ReadLink {
        path: Vec<u8>,
        target: Option<Vec<u8>>,
    },
    /// `value` is a keyed hash, not the value: the observation needs only to
    /// know whether the value changed, and an entry that held the answer of
    /// every `getEnv` in clear would be a file of the user's secrets.
    Env {
        name: Vec<u8>,
        value: Option<Digest32>,
    },
    /// A query of an SCM asked in `dir`; `hash` covers its exit status and
    /// stdout. The entry names the query, never the command line it is.
    Cmd {
        dir: Vec<u8>,
        query: Query,
        hash: Digest32,
    },
    /// One entry of the input store read during the evaluation
    /// (`crate::treestore`), whatever was read out of it. The entry's name is the
    /// NAR hash of its tree, so nothing about the bytes can change under a
    /// name that is still there: the check is that the store still holds the
    /// entry and that its index is a version this binary reads.
    Input {
        entry: Vec<u8>,
        version: u8,
    },
    /// The checked archive-revision record that supplied a NAR hash and date.
    RevMapping {
        key: Digest32,
        size: u64,
        hash: Digest32,
    },
}

impl Obs {
    fn subject(&self) -> &[u8] {
        match self {
            Self::File { path, .. }
            | Self::Dir { path, .. }
            | Self::Stat { path, .. }
            | Self::Canon { path, .. }
            | Self::ReadLink { path, .. } => path,
            Self::Tree { root, .. } => root,
            Self::Env { name, .. } => name,
            Self::Cmd { dir, .. } => dir,
            Self::Input { entry, .. } => entry,
            Self::RevMapping { key, .. } => key,
        }
    }

    /// Whether this observes the file system at or below one of `roots`,
    /// and saw something there. A path seen missing stays: it may have been
    /// read before the build, and replay must notice that it is there now.
    fn is_under_realised(&self, roots: &HashSet<Vec<u8>>) -> bool {
        let path = match self {
            Self::Stat {
                kind: Kind::Missing,
                ..
            } => return false,
            Self::File { path, .. }
            | Self::Dir { path, .. }
            | Self::Stat { path, .. }
            | Self::Canon { path, .. }
            | Self::ReadLink { path, .. } => path,
            Self::Tree { root, .. } => root,
            _ => return false,
        };
        // each ancestor at a component boundary, and the path itself
        let ends = path.iter().enumerate().filter(|(_, b)| **b == b'/');
        (ends.map(|(i, _)| i).chain([path.len()])).any(|i| roots.contains(&path[..i]))
    }

    /// Kind and subject of an observation, not the observed value.
    pub(crate) fn dedupe_key(&self) -> (u8, Cow<'_, [u8]>, u8) {
        match self {
            Obs::File { path, .. } => (0, Cow::Borrowed(path), 0),
            Obs::Dir { path, .. } => (1, Cow::Borrowed(path), 0),
            Obs::Stat { path, follow, .. } => (2, Cow::Borrowed(path), u8::from(*follow)),
            Obs::Tree { root, filtered, .. } => {
                (3, Cow::Borrowed(root), u8::from(filtered.is_some()))
            }
            Obs::Canon { path, .. } => (4, Cow::Borrowed(path), 0),
            Obs::ReadLink { path, .. } => (8, Cow::Borrowed(path), 0),
            Obs::Env { name, .. } => (5, Cow::Borrowed(name), 0),
            Obs::Cmd { dir, query, .. } => (6, Cow::Borrowed(dir), query.to_u8()),
            Obs::Input { entry, .. } => (7, Cow::Borrowed(entry), 0),
            Obs::RevMapping { key, .. } => (9, Cow::Borrowed(key), 0),
        }
    }
}

/// What `path` resolves to through its links now, as an `Obs::Canon` holds it.
pub(crate) fn canon_target(path: &[u8]) -> Option<Vec<u8>> {
    sys::fs::canonicalize(&sys::native_path(path))
        .ok()
        .map(|p| p.as_os_str().as_bytes().to_vec())
}

/// `all` without exact repeats. Two observations of one subject that differ
/// both stay: each is a constraint, and a later read does not void an
/// earlier one.
pub(crate) fn dedupe(all: Vec<Obs>) -> Vec<Obs> {
    // Most subjects have one answer. Hash the full observation only
    // when another answer for the same subject differs from the first.
    let mut first = HashMap::with_capacity(all.len());
    let mut other = HashSet::new();
    let keep: Vec<_> = all
        .iter()
        .map(|obs| match first.entry(obs.subject()) {
            Entry::Vacant(entry) => {
                entry.insert(obs);
                true
            }
            Entry::Occupied(entry) => *entry.get() != obs && other.insert(obs),
        })
        .collect();
    all.into_iter()
        .zip(keep)
        .filter_map(|(obs, keep)| keep.then_some(obs))
        .collect()
}

/// The queries of a working tree that a run may record. An entry holds the
/// query, and validation builds its command line from this table, so a cache
/// directory a stranger can write names no program of its own. `Scm`
/// implementations reach it through [`Trace::cmd`], which refuses a command
/// the table does not hold.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Query {
    GitLsFiles,
    GitStatus,
    GitHead,
    /// Every ref and `HEAD`: what resolving a branch or a tag depends on.
    GitRefs,
    /// The file `core.attributesFile` names, which the export of a tree reads.
    GitAttributesFile,
}

impl Query {
    /// Every permitted query, in the order that numbers their tags.
    pub const ALL: [Query; 5] = [
        Query::GitLsFiles,
        Query::GitStatus,
        Query::GitHead,
        Query::GitRefs,
        Query::GitAttributesFile,
    ];

    /// The `Scm::name` of the system this query belongs to.
    pub fn scm(self) -> &'static str {
        match self {
            Query::GitLsFiles
            | Query::GitStatus
            | Query::GitHead
            | Query::GitRefs
            | Query::GitAttributesFile => "git",
        }
    }

    /// `--no-optional-locks` on every query: evaluation writes nothing to a
    /// repository. Without it `git status` persists its refreshed stat cache,
    /// which rewrites `.git/index` whenever any worktree file's stat moved —
    /// an untracked one is enough. The output is byte-identical either way,
    /// but direnv watches that file, so a build would reload the shell for an
    /// index whose content did not change. `core.fsmonitor` names a program
    /// a repository's own config could make git run.
    pub fn argv(self) -> &'static [&'static str] {
        match self {
            Query::GitLsFiles => &[
                "git",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "-z",
                "--cached",
                "--stage",
                "-v",
            ],
            Query::GitStatus => &[
                "git",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=no",
                "--no-renames",
                "--ignore-submodules=all",
            ],
            Query::GitHead => &[
                "git",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "rev-parse",
                "--verify",
                "-q",
                "HEAD",
            ],
            Query::GitRefs => &[
                "git",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "show-ref",
                "--head",
            ],
            Query::GitAttributesFile => &[
                "git",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "config",
                "--path",
                "--get",
                "core.attributesFile",
            ],
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Query::GitLsFiles => 0,
            Query::GitStatus => 1,
            Query::GitHead => 2,
            Query::GitRefs => 3,
            Query::GitAttributesFile => 4,
        }
    }

    pub fn from_u8(b: u8) -> Option<Query> {
        Query::ALL.get(usize::from(b)).copied()
    }

    /// The query `argv` is, or `None` for a command line this table does not
    /// hold: its answer is then no observation and the run is uncacheable.
    fn of(argv: &[Vec<u8>]) -> Option<Query> {
        Query::ALL.into_iter().find(|q| {
            let want = q.argv();
            want.len() == argv.len() && want.iter().zip(argv).all(|(a, b)| a.as_bytes() == &b[..])
        })
    }
}

/// Runs `argv` in `dir` and returns its exit status and stdout; stderr is
/// inherited.
fn run_cmd(dir: &Path, argv: &[Vec<u8>]) -> io::Result<(i32, Vec<u8>)> {
    let out = Command::new(sys::program(OsStr::from_bytes(&argv[0])))
        .args(argv[1..].iter().map(|a| OsStr::from_bytes(a)))
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()?;
    Ok((out.status.code().unwrap_or(-1), out.stdout))
}

/// Asks `q` in `dir` again, for validation. The argv comes from the table,
/// never from the entry.
pub fn run_query(dir: &Path, q: Query) -> io::Result<(i32, Vec<u8>)> {
    let argv: Vec<Vec<u8>> = q.argv().iter().map(|a| a.as_bytes().to_vec()).collect();
    run_cmd(dir, &argv)
}

pub fn cmd_hash(status: i32, stdout: &[u8]) -> Digest32 {
    let mut h = Sha256::new();
    h.update(status.to_le_bytes());
    h.update(stdout);
    h.finalize().into()
}

/// Zero denotes a tree that no recorder has observed. A new read set never
/// takes an old one's identity, even when their recorder allocations are reused.
fn next_readset() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .expect("read set ids exhausted")
}

struct Inner {
    /// Sampled before the reads whose bytes this trace records.
    stable_before: i64,
    obs: Mutex<Vec<Obs>>,
    readset: AtomicU64,
    uncacheable: AtomicBool,
    /// See [`Trace::realised`].
    realised: Mutex<HashSet<Vec<u8>>>,
    /// Where the run keeps its entry, and what follows from a revision.
    store: Option<store::Store>,
}

/// Recorder handle. Clones share; the default is off and records nothing.
#[derive(Clone, Default)]
pub struct Trace(Option<Arc<Inner>>);

impl Trace {
    pub fn enabled() -> Trace {
        Trace::enabled_in(None)
    }

    pub fn enabled_in(store: Option<store::Store>) -> Trace {
        Trace(Some(Arc::new(Inner {
            stable_before: stable_before(),
            obs: Mutex::new(Vec::new()),
            readset: AtomicU64::new(next_readset()),
            uncacheable: AtomicBool::new(false),
            realised: Mutex::new(HashSet::new()),
            store,
        })))
    }

    /// What was seen at or below the realised output `out` is no
    /// observation: the derivation fixes it (docs/explanation/caching.md).
    /// A path seen missing stays, so replay notices that it is there.
    pub fn realised(&self, out: &[u8]) {
        if let Some(i) = &self.0 {
            i.realised.lock().unwrap().insert(out.to_vec());
        }
    }

    /// The answer that the store of the run keeps for `key`. It follows
    /// from the key alone, so it is no observation.
    pub fn kept(&self, key: &str) -> Option<Vec<u8>> {
        self.0.as_ref()?.store.as_ref()?.kept(key)
    }

    pub fn keep(&self, key: &str, answer: &[u8]) {
        if let Some(s) = self.0.as_ref().and_then(|i| i.store.as_ref()) {
            s.keep(key, answer);
        }
    }

    #[inline]
    pub fn is_on(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn readset_id(&self) -> Option<u64> {
        Some(self.0.as_ref()?.readset.load(Ordering::Relaxed))
    }

    pub fn record(&self, o: Obs) {
        if let Some(i) = &self.0 {
            i.obs.lock().unwrap().push(o);
        }
    }

    pub(crate) fn read_link(&self, path: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let target = link_target(path)?;
        if self.is_on() {
            self.record(Obs::ReadLink {
                path: path.to_vec(),
                target: target.clone(),
            });
        }
        Ok(target)
    }

    pub fn mark_uncacheable(&self) {
        if let Some(i) = &self.0 {
            i.uncacheable.store(true, Ordering::Relaxed);
        }
    }

    pub fn is_cacheable(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|i| !i.uncacheable.load(Ordering::Relaxed))
    }

    /// Every distinct observation, in the order it was first recorded.
    pub fn take(&self) -> Vec<Obs> {
        let Some(i) = &self.0 else {
            return Vec::new();
        };
        let all = {
            let mut obs = i.obs.lock().unwrap();
            i.readset.store(next_readset(), Ordering::Relaxed);
            let all = mem::take(&mut *obs);
            let realised = i.realised.lock().unwrap();
            if realised.is_empty() {
                all
            } else {
                (all.into_iter())
                    .filter(|o| !o.is_under_realised(&realised))
                    .collect()
            }
        };
        dedupe(all)
    }

    /// Record bytes provided by a caller that has already read the file.
    pub fn file(&self, path: &[u8], meta: &fs::Metadata, bytes: &[u8]) {
        self.record_bytes(path, meta, bytes, None);
    }

    /// Record a regular file whose bytes hashed to `hash`, as [`Self::read_with`]
    /// would have, for a caller that kept the hash instead of the bytes.
    pub(crate) fn file_hashed(
        &self,
        path: &[u8],
        meta: &fs::Metadata,
        hash: Digest32,
        stamp: Option<((u64, u64), i64)>,
    ) {
        let Some(inner) = &self.0 else { return };
        self.record(stamped_file_obs(
            &sys::from_native(path),
            meta,
            hash,
            stamp,
            true,
            inner.stable_before,
        ));
    }

    fn record_bytes(
        &self,
        path: &[u8],
        meta: &fs::Metadata,
        bytes: &[u8],
        stamp: Option<((u64, u64), i64)>,
    ) {
        let Some(inner) = &self.0 else { return };
        // Streams such as procfs can change without updating their size or times.
        if bytes.len() as u64 != meta.len() {
            self.mark_uncacheable();
        } else {
            self.record(stamped_file_obs(
                &sys::from_native(path),
                meta,
                sha256(bytes),
                stamp,
                true,
                inner.stable_before,
            ));
        }
    }

    /// Take the stamp before the read, from the descriptor that supplies the bytes.
    pub(crate) fn read_with(
        &self,
        path: &[u8],
        file: &fs::File,
        meta: &fs::Metadata,
        read: impl FnOnce(&fs::File) -> io::Result<Vec<u8>>,
    ) -> io::Result<Vec<u8>> {
        if !self.is_on() {
            return read(file);
        }
        let stamp = sys::fs::opened_stamp(file, meta).ok();
        let bytes = read(file)?;
        self.record_bytes(path, meta, &bytes, stamp);
        Ok(bytes)
    }

    pub(crate) fn read_open_file(
        &self,
        path: &Path,
        file: &fs::File,
        meta: &fs::Metadata,
    ) -> io::Result<Vec<u8>> {
        self.read_with(path.as_os_str().as_bytes(), file, meta, |mut f| {
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
    }

    pub(crate) fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        if !self.is_on() {
            return fs::read(path);
        }
        let file = fs::File::open(path)?;
        self.read_open_file(path, &file, &file.metadata()?)
    }

    pub fn stat(&self, path: &[u8], follow: bool, kind: Kind) {
        if self.is_on() {
            self.record(Obs::Stat {
                path: sys::from_native(path).into_owned(),
                follow,
                kind,
            });
        }
    }

    /// Preserve callers' fallback for failed probes without recording an
    /// unobservable kind as evidence for that result.
    pub(crate) fn record_stat(
        &self,
        path: &[u8],
        follow: bool,
        r: &io::Result<fs::Metadata>,
    ) -> Kind {
        self.record_kind(path, follow, Kind::observed(r))
    }

    /// [`Self::record_stat`] of a stat [`Kind::observed_kind`] judged.
    pub(crate) fn record_kind(
        &self,
        path: &[u8],
        follow: bool,
        r: Result<Kind, &io::Error>,
    ) -> Kind {
        match r {
            Ok(kind) => {
                self.stat(path, follow, kind);
                kind
            }
            Err(_) => {
                self.mark_uncacheable();
                Kind::Missing
            }
        }
    }

    /// Stats `path` and records what it saw; returns the kind.
    pub fn stat_now(&self, path: &[u8], follow: bool) -> Kind {
        let r = stat_metadata(&sys::native_path(&sys::from_native(path)), follow);
        self.record_stat(path, follow, &r)
    }

    pub fn env(&self, name: &[u8]) {
        if self.is_on() {
            self.record(Obs::Env {
                name: name.to_vec(),
                value: env_hash(name),
            });
        }
    }

    /// Runs `argv` in `dir`, records what it printed, returns (status, stdout).
    /// A command line that [`Query`] does not hold still runs, but its answer
    /// is no observation: validation would have to trust the entry for the
    /// argv, so the run is uncacheable instead.
    pub fn cmd(&self, dir: &Path, argv: &[Vec<u8>]) -> io::Result<(i32, Vec<u8>)> {
        let (status, stdout) = run_cmd(dir, argv)?;
        if self.is_on() {
            match Query::of(argv) {
                Some(query) => self.record(Obs::Cmd {
                    dir: dir.as_os_str().as_bytes().to_vec(),
                    query,
                    hash: cmd_hash(status, &stdout),
                }),
                None => self.mark_uncacheable(),
            }
        }
        Ok((status, stdout))
    }

    pub fn canon(&self, path: &[u8], target: Option<&Path>) {
        if self.is_on() {
            self.record(Obs::Canon {
                path: path.to_vec(),
                target: target.map(|t| t.as_os_str().as_bytes().to_vec()),
            });
        }
    }

    /// A fingerprint accumulator for a tree about to be dumped, `None` when
    /// tracing is off so the dump's filter wrapper costs nothing.
    pub fn fp(&self, root: &Path) -> Option<TreeFp> {
        if !self.is_on() {
            return None;
        }
        TreeFp::new(root)
    }

    /// A tree copied to the store. `accepted` is the filter result, `None`
    /// for an unfiltered copy. `fp` is what the NAR dump's filter recorded;
    /// without it validation must check the NAR content.
    pub fn tree(
        &self,
        root: &Path,
        nar_hash: Digest32,
        accepted: Option<&HashSet<PathBuf>>,
        fp: Option<TreeFp>,
    ) {
        self.tree_with(root, nar_hash, accepted, true, None, fp);
    }

    /// An unfiltered tree whose newest mtime the evaluation can see.
    pub fn tree_dated(&self, root: &Path, nar_hash: Digest32, newest: i64, fp: Option<TreeFp>) {
        self.tree_with(root, nar_hash, None, true, Some(newest), fp);
    }

    /// A tree whose accepted set comes from outside (a git index): only the
    /// accepted entries matter, so no `seen_hash` is kept.
    pub fn tree_external(
        &self,
        root: &Path,
        nar_hash: Digest32,
        accepted: &HashSet<PathBuf>,
        fp: Option<TreeFp>,
    ) {
        self.tree_with(root, nar_hash, Some(accepted), false, None, fp);
    }

    fn tree_with(
        &self,
        root: &Path,
        nar_hash: Digest32,
        accepted: Option<&HashSet<PathBuf>>,
        keep_seen: bool,
        newest: Option<i64>,
        fp: Option<TreeFp>,
    ) {
        if !self.is_on() {
            return;
        }
        let (stat_hash, seen_hash) = match fp.and_then(TreeFp::finish_for_cache) {
            Some(pair) => pair,
            // A later walk cannot certify the bytes, filter calls, or mtime
            // of the original dump. A bare NAR digest can still be checked.
            None if newest.is_none() && !(keep_seen && accepted.is_some()) => {
                (UNTRUSTED_TREE, [0; 32])
            }
            None => {
                self.mark_uncacheable();
                return;
            }
        };
        let filtered = accepted.map(|a| {
            // Only the members under this root can decide this tree. The set
            // a caller passes is the enclosing filter's — for a flake input
            // that is every tracked file of the whole input — so a single
            // patch file copied out of nixpkgs recorded 54k paths it could
            // never read, 8.4 MB for one observation.
            let mut accepted: Vec<Vec<u8>> = a
                .iter()
                .filter(|p| {
                    let bytes = p.as_os_str().as_bytes();
                    let root_bytes = root.as_os_str().as_bytes();
                    // A literal slash is a component boundary on Unix.
                    (cfg!(unix)
                        && bytes
                            .strip_prefix(root_bytes)
                            .is_some_and(|rest| rest.starts_with(b"/")))
                        || p.starts_with(root)
                })
                .map(|p| p.as_os_str().as_bytes().to_vec())
                .collect();
            accepted.sort();
            Filtered {
                seen_hash: keep_seen.then_some(seen_hash),
                accepted,
            }
        });
        self.record(Obs::Tree {
            root: root.as_os_str().as_bytes().to_vec(),
            nar_hash,
            stat_hash,
            filtered,
            newest,
        });
    }
}

pub fn sha256(bytes: &[u8]) -> Digest32 {
    Sha256::digest(bytes).into()
}

/// What an `Env` observation records: the keyed hash of the value of `name`,
/// or `None` when the variable is not set. The key is the cache's own
/// (`cachefs::env_key`), so the entry says whether the value changed and
/// nothing else about it.
pub fn env_hash(name: &[u8]) -> Option<Digest32> {
    env_hash_with(cachefs::env_key(), name)
}

/// [`env_hash`] under `key`, the key of the store an entry was read from.
pub fn env_hash_with(key: &[u8; 32], name: &[u8]) -> Option<Digest32> {
    let v = var_os(OsStr::from_bytes(name))?;
    let mut h = blake3::Hasher::new_keyed(key);
    h.update(&(name.len() as u64).to_le_bytes());
    h.update(name);
    h.update(v.as_bytes());
    Some(*h.finalize().as_bytes())
}

/// The owner execute bit as the stat hash has always held it: 0o100 or 0.
fn exec_bit(st: &fs::Metadata) -> u32 {
    if is_executable(st) { 0o100 } else { 0 }
}

/// Filesystems may timestamp distinct writes within two seconds identically.
const RACY_NS: i64 = 2_000_000_000;

/// A recorded mtime that requires validation by content.
pub(crate) const UNTRUSTED_MTIME: i64 = i64::MIN;

/// The trust cutoff of a file read now: an mtime or ctime later than this
/// can match another write in the same tick.
pub(crate) fn stable_before() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .map_or(i64::MIN, |now| now.saturating_sub(RACY_NS))
}

/// A caller-supplied digest must be verified before trusting the pathname.
pub fn file_obs(path: &[u8], meta: &fs::Metadata, hash: Digest32) -> Obs {
    stamped_file_obs(path, meta, hash, None, true, i64::MIN)
}

/// The observation of a file whose bytes hashed to `hash`, with `stamp` taken
/// from the descriptor and `stable_before` sampled before the read: its mtime
/// is trusted once the file had been still for a while when the read began,
/// as a traced read's is.
pub(crate) fn opened_file_obs(
    path: &[u8],
    meta: &fs::Metadata,
    hash: Digest32,
    stamp: Option<((u64, u64), i64)>,
    stable_before: i64,
) -> Obs {
    stamped_file_obs(path, meta, hash, stamp, true, stable_before)
}

fn stamped_file_obs(
    path: &[u8],
    meta: &fs::Metadata,
    hash: Digest32,
    stamp: Option<((u64, u64), i64)>,
    follow: bool,
    stable_before: i64,
) -> Obs {
    let ((dev, ino), ctime) = stamp.unwrap_or_default();
    let mtime = mtime_ns(meta);
    // A writer can restore mtime. A recent ctime can still match another
    // write in the same tick, even if a slow read has since finished.
    let trusted = ctime != 0 && mtime.max(ctime) < stable_before;
    Obs::File {
        path: path.to_vec(),
        follow,
        size: meta.len(),
        mtime_ns: if trusted { mtime } else { UNTRUSTED_MTIME },
        ctime_ns: ctime,
        dev,
        ino,
        hash,
    }
}

pub fn stat_kind(p: &Path, follow: bool) -> Kind {
    Kind::of(&stat_metadata(p, follow))
}

pub(crate) fn stat_metadata(p: &Path, follow: bool) -> io::Result<fs::Metadata> {
    if follow {
        fs::metadata(p)
    } else {
        fs::symlink_metadata(p)
    }
}

/// sha256 of the sorted `(name, type)` listing of a directory, as `readDir`
/// reports it.
pub fn dir_listing_hash(entries: &mut [(Vec<u8>, Kind)]) -> Digest32 {
    entries.sort();
    let mut h = Sha256::new();
    for (name, kind) in entries.iter() {
        h.update((name.len() as u64).to_le_bytes());
        h.update(name);
        h.update([kind.to_u8()]);
    }
    h.finalize().into()
}

/// Scratch for [`dir_hash`], reused across the directories of one walk: every
/// entry name in one buffer, and a side table that is what gets sorted. The
/// listing of a validation is read once and thrown away, so holding 20k live
/// `Vec<u8>` allocations to sort pointers at them is the whole cost
/// (docs/explanation/caching.md).
#[derive(Default)]
pub struct DirBuf {
    names: Vec<u8>,
    ents: Vec<Ent>,
}

/// One entry: where its name is in `DirBuf::names`, and its kind.
struct Ent {
    at: u32,
    len: u32,
    kind: u8,
}

/// [`dir_listing_hash`] of `p`, without a `Vec` per entry. The digest is the
/// same: the same canonical order over the same fields, so a cache entry
/// written by either is read by both.
pub fn dir_hash(p: &Path, buf: &mut DirBuf) -> io::Result<Digest32> {
    buf.names.clear();
    buf.ents.clear();
    for e in fs::read_dir(p)? {
        let e = e?;
        let kind = Kind::of_file_type(&e.file_type()?);
        let name = e.file_name();
        let b = name.as_bytes();
        buf.ents.push(Ent {
            at: buf.names.len() as u32,
            len: b.len() as u32,
            kind: kind.to_u8(),
        });
        buf.names.extend_from_slice(b);
    }
    let DirBuf { names, ents } = buf;
    let name_of = |e: &Ent| &names[e.at as usize..(e.at + e.len) as usize];
    ents.sort_unstable_by(|a, b| name_of(a).cmp(name_of(b)).then(a.kind.cmp(&b.kind)));
    let mut h = Sha256::new();
    for e in ents.iter() {
        h.update((e.len as u64).to_le_bytes());
        h.update(name_of(e));
        h.update([e.kind]);
    }
    Ok(h.finalize().into())
}

pub fn read_dir_kinds(p: &Path) -> io::Result<Vec<(Vec<u8>, Kind)>> {
    let mut out = Vec::new();
    for e in fs::read_dir(p)? {
        let e = e?;
        let kind = Kind::of_file_type(&e.file_type()?);
        out.push((e.file_name().into_encoded_bytes(), kind));
    }
    Ok(out)
}

/// The `accepted` filter of a recorded copy, or accept-all.
fn accepts(accepted: Option<&HashSet<PathBuf>>, p: &Path) -> bool {
    accepted.is_none_or(|a| a.contains(p))
}

const UNTRUSTED_TREE: Digest32 = [0; 32];

/// The same two hashes `tree_fingerprint` computes, taken from the NAR dump
/// that is already walking the tree. The dump offers every directory entry to
/// its filter in NAR order, which is the order `tree_fingerprint` walks in, so
/// feeding each offer to `entry` reproduces both digests byte for byte and no
/// second `read_dir` walk is needed.
pub struct TreeFp {
    root_len: usize,
    /// A regular file newer than this cutoff may still change within its timestamp tick.
    stable_before: i64,
    trusted: bool,
    stat_h: Sha256,
    seen_h: Sha256,
    /// The newest mtime among the root and the accepted entries, in seconds.
    newest: i64,
    ok: bool,
}

impl TreeFp {
    pub(crate) fn is_complete(&self) -> bool {
        self.ok
    }

    pub(crate) fn newest(&self) -> i64 {
        self.newest
    }

    /// Seeds the fingerprint with the root's own `lstat`, the one node the
    /// dump never offers to the filter. `None` when the root cannot be read.
    pub fn new(root: &Path) -> Option<TreeFp> {
        Self::with_cutoff(root, stable_before())
    }

    fn with_cutoff(root: &Path, stable_before: i64) -> Option<TreeFp> {
        let mut fp = TreeFp {
            root_len: nar::walk_root(root).len(),
            stable_before,
            trusted: true,
            stat_h: Sha256::new(),
            seen_h: Sha256::new(),
            newest: i64::MIN,
            ok: true,
        };
        fp.stat(root, b"");
        fp.ok.then_some(fp)
    }

    /// One directory entry the dump offered to the filter, and what the filter
    /// answered. Rejected entries reach `seen_hash` only, as in `walk_fp`.
    pub fn entry(&mut self, p: &Path, t: FileType, accepted: bool) {
        let rel = &p.as_os_str().as_bytes()[self.root_len..];
        hash_tree_entry(&mut self.seen_h, rel, nar_kind(t));
        if accepted {
            self.stat(p, rel);
        }
    }

    fn stat(&mut self, p: &Path, rel: &[u8]) {
        let Ok(st) = fs::symlink_metadata(p) else {
            self.ok = false;
            return;
        };
        self.newest = self.newest.max(mtime_secs(&st));
        match hash_tree_stat(&mut self.stat_h, p, rel, &st) {
            Ok((Kind::Regular, last_change)) => self.trusted &= last_change < self.stable_before,
            Ok(_) => {}
            Err(_) => self.ok = false,
        }
    }

    fn finish_for_cache(self) -> Option<(Digest32, Digest32)> {
        let trusted = self.trusted;
        self.finish()
            .map(|(stat, seen)| (if trusted { stat } else { UNTRUSTED_TREE }, seen))
    }

    /// `(stat_hash, seen_hash)`, or `None` when any `lstat` on the way failed
    /// and the fingerprint would not be the tree's.
    pub fn finish(self) -> Option<(Digest32, Digest32)> {
        self.ok
            .then(|| (self.stat_h.finalize().into(), self.seen_h.finalize().into()))
    }
}

fn hash_tree_entry(h: &mut Sha256, rel: &[u8], kind: Kind) {
    h.update((rel.len() as u64).to_le_bytes());
    h.update(rel);
    h.update([kind.to_u8()]);
}

fn hash_tree_stat(
    h: &mut Sha256,
    path: &Path,
    rel: &[u8],
    st: &fs::Metadata,
) -> io::Result<(Kind, i64)> {
    let kind = Kind::of_file_type(&st.file_type());
    hash_tree_entry(h, rel, kind);
    let (dev, ino) = file_id(path, st);
    let mtime = mtime_ns(st);
    let ctime = ctime_ns(path, st);
    let fields = [
        st.len().to_le_bytes(),
        mtime.to_le_bytes(),
        ctime.to_le_bytes(),
        dev.to_le_bytes(),
        ino.to_le_bytes(),
    ];
    h.update(fields.as_flattened());
    h.update(exec_bit(st).to_le_bytes());
    if kind == Kind::Symlink {
        h.update(fs::read_link(path)?.as_os_str().as_bytes());
    }
    Ok((
        kind,
        if ctime == 0 {
            i64::MAX
        } else {
            mtime.max(ctime)
        },
    ))
}

/// Walks `root` like the NAR dump does (sorted entries, no descent into
/// rejected directories) and hashes what `lstat` reports for every accepted
/// entry (`stat_hash`) and the `(relative path, type)` of every entry the
/// filter saw (`seen_hash`). No file contents are read.
pub fn tree_fingerprint(
    root: &Path,
    accepted: Option<&HashSet<PathBuf>>,
) -> io::Result<(Digest32, Digest32)> {
    tree_fingerprint_with(root, &mut |p| accepts(accepted, p), true)
}

fn tree_fingerprint_with(
    root: &Path,
    accept: &mut dyn FnMut(&Path) -> bool,
    hash_names: bool,
) -> io::Result<(Digest32, Digest32)> {
    let mut stat_h = Sha256::new();
    let mut seen_h = Sha256::new();
    let mut names = hash_names.then_some(&mut seen_h);
    walk_fp(root, &mut Vec::new(), accept, &mut stat_h, &mut names, 0)?;
    Ok((stat_h.finalize().into(), seen_h.finalize().into()))
}

fn walk_fp(
    path: &Path,
    rel: &mut Vec<u8>,
    accept: &mut dyn FnMut(&Path) -> bool,
    stat_h: &mut Sha256,
    seen_h: &mut Option<&mut Sha256>,
    depth: usize,
) -> io::Result<()> {
    if depth > 64 {
        return Err(io::Error::other("tree too deep"));
    }
    let st = fs::symlink_metadata(path)?;
    let (kind, _) = hash_tree_stat(stat_h, path, rel, &st)?;
    if kind == Kind::Directory {
        let mut entries = read_dir_kinds(path)?;
        entries.sort();
        let parent_len = rel.len();
        let mut child = PathBuf::new();
        for (name, ekind) in entries {
            path.clone_into(&mut child);
            child.push(OsStr::from_bytes(&name));
            rel.push(b'/');
            rel.extend_from_slice(&name);
            if let Some(seen) = seen_h {
                hash_tree_entry(seen, rel, ekind);
            }
            if accept(&child) {
                walk_fp(&child, rel, accept, stat_h, seen_h, depth + 1)?;
            }
            rel.truncate(parent_len);
        }
    }
    Ok(())
}

/// NAR hash of `root` under the recorded filter, plus the `seen_hash` and the
/// current `stat_hash`, for the slow path of `Tree` validation. The dump gives
/// all three, so the caller never needs `tree_fingerprint` again afterwards.
pub fn tree_rehash(
    root: &Path,
    accepted: Option<&HashSet<PathBuf>>,
) -> io::Result<(Digest32, Digest32, Digest32, i64)> {
    tree_rehash_with(root, &mut |p| accepts(accepted, p), None)
}

fn tree_rehash_with(
    root: &Path,
    accept: &mut dyn FnMut(&Path) -> bool,
    cache_cutoff: Option<i64>,
) -> io::Result<(Digest32, Digest32, Digest32, i64)> {
    let mut fp = TreeFp::with_cutoff(root, cache_cutoff.unwrap_or(i64::MIN))
        .ok_or_else(|| io::Error::other("tree is gone"))?;
    let mut filter = |p: &Path, t: FileType| -> bool {
        let keep = accept(p);
        fp.entry(p, t, keep);
        keep
    };
    let (h, _) = nar::nar_hash_filtered(root, HashAlgo::Sha256, &mut filter)?;
    let newest = fp.newest;
    let (stat_hash, seen_hash) = if cache_cutoff.is_some() {
        fp.finish_for_cache()
    } else {
        fp.finish()
    }
    .ok_or_else(|| io::Error::other("tree changed while it was read"))?;
    Ok((hash_to_digest(&h), seen_hash, stat_hash, newest))
}

pub(crate) fn nar_kind(t: FileType) -> Kind {
    match t {
        FileType::Regular => Kind::Regular,
        FileType::Directory => Kind::Directory,
        FileType::Symlink => Kind::Symlink,
        FileType::Unknown => Kind::Other,
    }
}

pub fn hash_to_digest(h: &Hash) -> Digest32 {
    let mut d = [0u8; 32];
    d.copy_from_slice(h.bytes());
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Instant;

    use crate::store::nar::tests::{Tree, tree};
    use rstest::rstest;

    #[test]
    fn dedupe_keeps_conflicting_values() {
        let t = Trace::enabled();
        let o1 = Obs::Env {
            name: b"A".to_vec(),
            value: Some([1; 32]),
        };
        let o2 = Obs::Env {
            name: b"A".to_vec(),
            value: Some([2; 32]),
        };
        t.record(o1.clone());
        t.record(o1.clone());
        t.record(o2.clone());
        t.record(o2.clone());
        let v = t.take();
        assert_eq!(v, vec![o1, o2]);
    }

    /// A read that saw the output missing is kept, or a hit would replay
    /// `false`. Also when recorded after the build, as a concurrent probe
    /// can be.
    #[test]
    fn a_read_before_the_build_stays_an_observation() {
        let out = b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-out";
        let stat = |path: &[u8], kind| Obs::Stat {
            path: path.to_vec(),
            follow: true,
            kind,
        };
        let t = Trace::enabled();
        let before = stat(out, Kind::Missing);
        t.record(before.clone());
        t.realised(out);
        let late = stat(
            b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-out/none",
            Kind::Missing,
        );
        t.record(late.clone());
        t.record(stat(out, Kind::Directory));
        t.record(stat(
            b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-out/f",
            Kind::Regular,
        ));
        let other = stat(
            b"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-outer",
            Kind::Missing,
        );
        t.record(other.clone());
        assert_eq!(t.take(), vec![before, late, other]);
        // the next read set starts after the build
        t.record(stat(out, Kind::Directory));
        assert!(t.take().is_empty());
    }

    /// `pathExists` on the same path 80,000 times cost 12 s to deduplicate,
    /// because every repeat was compared with every earlier observation.
    #[test]
    fn dedupe_of_many_repeats_is_linear() {
        const N: usize = 80_000;
        let t = Trace::enabled();
        for i in 0..N {
            t.record(Obs::Stat {
                path: b"/a".to_vec(),
                follow: true,
                kind: if i % 2 == 0 {
                    Kind::Regular
                } else {
                    Kind::Missing
                },
            });
        }
        let t0 = Instant::now();
        let v = t.take();
        assert_eq!(v.len(), 2, "one per distinct value");
        assert!(t0.elapsed().as_secs() < 2, "{:?}", t0.elapsed());
    }

    /// A command line the table does not hold has no observation the
    /// validator could ask again, so the run is uncacheable instead.
    #[test]
    fn only_a_named_query_is_an_observation() {
        for q in Query::ALL {
            let argv: Vec<Vec<u8>> = q.argv().iter().map(|a| a.as_bytes().to_vec()).collect();
            assert_eq!(Query::of(&argv), Some(q));
            assert_eq!(Query::from_u8(q.to_u8()), Some(q));
        }
        assert_eq!(Query::of(&[b"sh".to_vec(), b"-c".to_vec()]), None);
        assert_eq!(Query::from_u8(Query::ALL.len() as u8), None);

        let t = Trace::enabled();
        assert!(t.is_cacheable());
        let _ = t.cmd(Path::new("/"), &[b"true".to_vec()]);
        assert!(!t.is_cacheable(), "a command outside the table");
        assert!(t.take().is_empty(), "and it leaves no observation");
    }

    /// The fused fingerprint must be byte-identical to the separate walk, or
    /// every cache entry a dump writes would miss on validation.
    #[rstest]
    fn dump_fingerprint_matches_the_separate_walk(#[from(tree)] dir: Tree) {
        for accepted in [
            None,
            Some(
                [dir.join("a.txt"), dir.join("sub")]
                    .into_iter()
                    .collect::<HashSet<PathBuf>>(),
            ),
        ] {
            let mut fp = TreeFp::new(&dir).unwrap();
            let mut filter = |p: &Path, t: FileType| {
                let keep = accepts(accepted.as_ref(), p);
                fp.entry(p, t, keep);
                keep
            };
            nar::nar_hash_filtered(&dir, HashAlgo::Sha256, &mut filter).unwrap();
            assert_eq!(
                fp.finish().unwrap(),
                tree_fingerprint(&dir, accepted.as_ref()).unwrap()
            );
        }
    }

    #[rstest]
    #[case("/")]
    #[case("////////////////")]
    fn rehash_matches_walk_with_trailing_separators(#[from(tree)] dir: Tree, #[case] suffix: &str) {
        let mut spelling = dir.as_os_str().to_owned();
        spelling.push(suffix);
        let root = Path::new(&spelling);
        let (_, seen, stat, _) = tree_rehash(root, None).unwrap();
        assert_eq!((stat, seen), tree_fingerprint(root, None).unwrap());
    }

    #[rstest]
    fn fingerprint_changes_with_content_size_and_seen_entries(#[from(tree)] dir: Tree) {
        let (a, sa) = tree_fingerprint(&dir, None).unwrap();
        let (b, sb) = tree_fingerprint(&dir, None).unwrap();
        assert_eq!((a, sa), (b, sb));
        fs::write(dir.join("new-file"), b"x").unwrap();
        let (c, sc) = tree_fingerprint(&dir, None).unwrap();
        assert_ne!(a, c);
        assert_ne!(sa, sc);
        let (nar, seen, stat, newest) = tree_rehash(&dir, None).unwrap();
        let written = fs::symlink_metadata(dir.join("new-file")).unwrap();
        assert_eq!(newest, mtime_secs(&written));
        assert_eq!(stat, c);
        assert_eq!(seen, sc);
        assert_eq!(
            nar,
            hash_to_digest(&crate::store::nar::nar_hash(&dir).unwrap())
        );
    }
}
