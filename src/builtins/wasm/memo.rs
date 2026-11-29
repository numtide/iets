//! Pure-call memoization for `builtins.wasm`, in memory and on disk.
//!
//! Two lookup modes share the same `Obs` read-set validation:
//!
//! - Strict memoization keys already-forced, CBOR-serializable arguments by
//!   a digest of `(module_hash, function, arg_cbor)`.
//! - Lazy-arg memoization records the exact attribute paths and leaf values
//!   that a pure call accessed from its root argument, then checks only those
//!   paths on later calls without forcing untouched sibling thunks.
//!
//! Entries are kept in memory with arena `Word` values for zero-decode hits and
//! persisted under `<cache_root>/wasm-memo` through `cachefs` when caching is
//! enabled.

use std::borrow::Cow;
use std::convert::Infallible;
use std::fs;
use std::io::{self, Read};
use std::mem;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use minicbor::decode::Decoder;
use minicbor::encode::{self, Encoder};

use super::cbor;
use super::fifo::FifoCache;
use crate::builtins::store_hooks;
use crate::cachefs::{self, Shape};
use crate::eval::{ErrorKind, EvalResult, Evaluator, Pos};
use crate::runtime::{Value, Word};
use crate::session::Session;
use crate::store::path::split_store_path;
use crate::syntax::symbol::FxHashSet;
use crate::sys;
use crate::trace::{self, Obs, wire};

const MAX_STRICT_ENTRIES: usize = 1024;
const MAX_LAZY_FNS: usize = 256;
const MAX_LAZY_PER_FN: usize = 128;
/// The most a function's lazy bucket takes on disk, newest rows first. A
/// reader refuses an entry past `cachefs::MAX_ENTRY`, so a bucket of a few
/// large results must not grow past it; the memory bucket keeps them all.
const MAX_LAZY_DISK_BYTES: usize = 64 << 20;
const _: () = assert!((MAX_LAZY_DISK_BYTES as u64) < cachefs::MAX_ENTRY);
pub(crate) const MAX_LAZY_GUARDS: usize = 256;
/// The most one call's lazy guards hold, their CBOR copies and the names on
/// their paths: past it the call keeps no lazy guards and is not memoized by
/// them.
pub(crate) const MAX_LAZY_GUARD_BYTES: usize = 16 << 20;
/// The most one call's reads hold, past which it keeps none and is not
/// memoized.
pub(crate) const MAX_MEMO_READ_BYTES: usize = 16 << 20;
/// 2: read sets in the trace wire format. 3: leaf guards say how far they
/// force, and found attributes are guarded, so an older entry can hit where
/// it must not. 4: presence guards in access order, and a read through a
/// string guarded on its links too.
const DISK_VERSION: u8 = 4;

type Enc<'a> = Encoder<&'a mut Vec<u8>>;
/// Encoding into a `Vec` cannot fail.
type EncResult<T = ()> = Result<T, encode::Error<Infallible>>;

/// Call counts and memoization counters for `builtins.wasm`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WasmStats {
    pub calls: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub disk_hits: u64,
    pub exec_ns: u64,
}

pub(crate) struct LookupHit {
    pub word: Word,
    pub from_disk: bool,
}

/// The digest of a module, a function and a canonical argument, which keys
/// both the memory table and the disk entry.
pub(crate) type StrictKey = [u8; 32];

pub(crate) fn strict_key(module_hash: &[u8; 32], function: &str, arg_cbor: &[u8]) -> StrictKey {
    let mut h = blake3::Hasher::new();
    h.update(b"iets-wasm-memo-strict-v1");
    h.update(module_hash);
    h.update(&(function.len() as u64).to_le_bytes());
    h.update(function.as_bytes());
    h.update(&(arg_cbor.len() as u64).to_le_bytes());
    h.update(arg_cbor);
    *h.finalize().as_bytes()
}

/// One step from the root `builtins.wasm` argument along an accessed path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AccessStep {
    Attr(String),
    Index(u32),
}

/// How far the call forced the value a leaf guard checks, which is as far
/// as checking the guard may force it: a hit forces nothing a fresh call
/// would leave alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Forced {
    /// Passed on unread, as into `make_list`: an unforced value is a miss.
    Not,
    /// Forced to its outermost constructor, as by `get_int`.
    Top,
    /// Forced throughout, as by `to_cbor`.
    Deep,
}

/// One concrete observation a pure call made about its lazy root argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LazyGuard {
    /// Accessing `path` produced a value whose canonical CBOR equals `cbor`.
    Leaf {
        path: Vec<AccessStep>,
        cbor: Vec<u8>,
        forced: Forced,
    },
    /// Looking up attribute `name` on `path` returned absent (`0`).
    AttrAbsent { path: Vec<AccessStep>, name: String },
    /// Looking up attribute `name` on `path` found it.
    AttrPresent { path: Vec<AccessStep>, name: String },
    /// Reading the list at `path` observed length `len`.
    ListLen { path: Vec<AccessStep>, len: u32 },
}

impl LazyGuard {
    /// The bytes this guard holds, for `MAX_LAZY_GUARD_BYTES`.
    pub(crate) fn held_bytes(&self) -> usize {
        let path: usize = (self.path().iter())
            .map(|step| match step {
                AccessStep::Attr(name) => name.len(),
                AccessStep::Index(_) => 4,
            })
            .sum();
        path + match self {
            LazyGuard::Leaf { cbor, .. } => cbor.len(),
            LazyGuard::AttrAbsent { name, .. } | LazyGuard::AttrPresent { name, .. } => name.len(),
            LazyGuard::ListLen { .. } => 4,
        }
    }

    fn path(&self) -> &[AccessStep] {
        match self {
            LazyGuard::Leaf { path, .. }
            | LazyGuard::AttrAbsent { path, .. }
            | LazyGuard::AttrPresent { path, .. }
            | LazyGuard::ListLen { path, .. } => path,
        }
    }
}

/// `guards`, in the order the call made them, without each `AttrPresent`
/// that an earlier guard already establishes. A presence guard keeps its
/// place: a lookup checks it before any guard the guest reached only after
/// finding the attribute, so it never forces a sibling a fresh call skips.
pub(crate) fn drop_covered_presence(guards: Vec<LazyGuard>) -> Vec<LazyGuard> {
    let mut out: Vec<LazyGuard> = Vec::with_capacity(guards.len());
    for g in guards {
        if let LazyGuard::AttrPresent { path, name } = &g {
            let covers = |e: &LazyGuard| {
                let p = e.path();
                *e == g
                    || p.len() > path.len()
                        && p[..path.len()] == path[..]
                        && p[path.len()] == AccessStep::Attr(name.clone())
            };
            if out.iter().any(covers) {
                continue;
            }
        }
        out.push(g);
    }
    out
}

struct MemoEntry {
    reads: Vec<Obs>,
    result_word: Word,
}

pub(crate) struct LazyMemoEntry {
    guards: Vec<LazyGuard>,
    reads: Vec<Obs>,
    /// The result, decoded from `result_cbor` on the first hit of a row read
    /// from disk: a bucket of large results costs nothing until one matches.
    result_word: OnceLock<Word>,
    /// Kept to rewrite the function's disk bucket.
    result_cbor: Vec<u8>,
    /// Read from disk and not hit since, so the next hit counts as a disk hit.
    from_disk: AtomicBool,
    /// Read from `--cache-base-dir`: a row a call stores for the same guards
    /// leaves it, as a fresh evaluation would find it there.
    base: bool,
}

impl LazyMemoEntry {
    pub(crate) fn new(
        guards: Vec<LazyGuard>,
        reads: Vec<Obs>,
        result_word: Word,
        result_cbor: Vec<u8>,
    ) -> Self {
        let entry = Self::read(guards, reads, result_cbor);
        let _ = entry.result_word.set(result_word);
        entry
    }

    /// A row read from disk, its result not decoded yet.
    fn read(guards: Vec<LazyGuard>, reads: Vec<Obs>, result_cbor: Vec<u8>) -> Self {
        Self {
            guards,
            reads,
            result_word: OnceLock::new(),
            result_cbor,
            from_disk: AtomicBool::new(false),
            base: false,
        }
    }

    /// The result, decoded now if it was not: `None` when this binary cannot
    /// read it back, which makes the row a miss.
    fn result(&self, ev: &mut Evaluator, pos: Pos) -> Option<Word> {
        if let Some(word) = self.result_word.get() {
            return Some(*word);
        }
        let word = cbor::decode_word(ev, &self.result_cbor, pos).ok()?;
        Some(*self.result_word.get_or_init(|| word))
    }
}

/// An entry's payload, and whether it is in a layer this run may write:
/// `--cache-base-dir`, and everything under `--cache-read-only`, is never
/// written, touched or discarded.
struct DiskRead {
    bytes: Vec<u8>,
    writable: bool,
    /// Under `--cache-base-dir`.
    base: bool,
}

/// `<cache-dir>/wasm-memo` over an optional `<cache-base-dir>/wasm-memo`
/// (`cachefs::Layered`).
struct DiskStore {
    layered: cachefs::Layered,
    swept: AtomicBool,
}

impl DiskStore {
    fn open(session: &Arc<Session>) -> Option<Self> {
        if !session.settings().cache {
            return None;
        }
        // the session's roots and read-only switch, whichever thread opens
        // the store first
        let _entered = session.enter();
        let layered = cachefs::Layered::open("wasm-memo", Shape::ShardedFiles, None, false)?;
        Some(Self {
            layered,
            swept: AtomicBool::new(false),
        })
    }

    /// The valid entry at `key_hex` in each layer, primary first. An entry
    /// that fails its integrity check is discarded where this run may write.
    fn read_layers<'a>(&'a self, key_hex: &'a str) -> impl Iterator<Item = DiskRead> + 'a {
        self.layered.layers().filter_map(move |(dir, writable)| {
            let path = entry_in(dir, key_hex);
            let (file, md) = cachefs::open_layer_entry(&path, self.layered.trusts(dir)).file()?;
            let Ok(Some(bytes)) = Self::read_checked(key_hex, &file, md.len()) else {
                drop(file);
                if writable {
                    self.discard_rejected(key_hex, None);
                }
                return None;
            };
            if writable {
                cachefs::touch_open(&file, md.modified().ok());
            }
            let base = self.layered.base() == Some(dir);
            Some(DiskRead {
                bytes,
                writable,
                base,
            })
        })
    }

    /// The first valid entry at `key_hex`, as a lookup takes it.
    #[cfg(test)]
    fn read(&self, key_hex: &str) -> Option<DiskRead> {
        self.read_layers(key_hex).next()
    }

    fn read_checked(key_hex: &str, mut file: &fs::File, len: u64) -> io::Result<Option<Vec<u8>>> {
        let mut bytes = Vec::with_capacity(len as usize + 1);
        file.read_to_end(&mut bytes)?;
        let Some(n) = bytes.len().checked_sub(cachefs::SUM) else {
            return Ok(None);
        };
        if bytes[n..] != cachefs::checksum(key_hex, &[&bytes[..n]]) {
            return Ok(None);
        }
        bytes.truncate(n);
        Ok(Some(bytes))
    }

    /// Whether this run writes the store: not under `--cache-read-only`, nor
    /// with only `--cache-base-dir` usable.
    fn writable(&self) -> bool {
        self.layered.writable_root().is_some()
    }

    /// Writes what `payload` makes, if anything, at `key_hex` in the primary,
    /// under the writer lock.
    fn write_with<'a>(&self, key_hex: &str, payload: impl FnOnce() -> Option<Cow<'a, [u8]>>) {
        let Some(root) = self.layered.writable_root() else {
            return;
        };
        let path = entry_in(root, key_hex);
        let Some(dir) = path.parent() else {
            return;
        };
        let _ = cachefs::create_dir(dir);
        if let Some(_lock) = cachefs::write_lock(root)
            && let Some(bytes) = payload()
        {
            let sum = cachefs::checksum(key_hex, &[&bytes]);
            let _ = cachefs::write_atomic(dir, &key_hex[2..], &[&bytes, &sum]);
        }
        if !self.swept.swap(true, Ordering::Relaxed) {
            cachefs::maybe_sweep(root, Shape::ShardedFiles, false);
        }
    }

    fn write(&self, key_hex: &str, bytes: &[u8]) {
        self.write_with(key_hex, || Some(Cow::Borrowed(bytes)));
    }

    /// What a write at `key_hex` builds on: the primary's entry, else `below`
    /// when the caller holds the base's payload already, else the base's.
    /// No touch and no discard, as this runs under the writer lock.
    fn current<'a>(&self, key_hex: &str, below: Option<&'a [u8]>) -> Option<Cow<'a, [u8]>> {
        let read = |dir: &Path| {
            let (file, md) = cachefs::open_entry(&entry_in(dir, key_hex)).file()?;
            Self::read_checked(key_hex, &file, md.len()).ok().flatten()
        };
        let primary = self.layered.writable_root().and_then(read);
        primary
            .map(Cow::Owned)
            .or_else(|| below.map(Cow::Borrowed))
            .or_else(|| self.layered.base().and_then(read).map(Cow::Owned))
    }

    /// Replaces the entry at `key_hex` with `f` of its current payload under
    /// the writer lock, so what another process wrote since this one read it
    /// is merged rather than overwritten. `None` from `f` leaves it alone.
    /// With no entry of its own the primary starts from the base's.
    fn update(
        &self,
        key_hex: &str,
        below: Option<&[u8]>,
        f: impl FnOnce(Option<Cow<'_, [u8]>>) -> Option<Vec<u8>>,
    ) {
        self.write_with(key_hex, || f(self.current(key_hex, below)).map(Cow::Owned));
    }

    /// Discards `read`, whose payload failed to decode, where this run may
    /// write: an entry under `--cache-base-dir` is never removed for it.
    fn reject(&self, key_hex: &str, read: &DiskRead) {
        if read.writable {
            self.discard_rejected(key_hex, Some(&read.bytes));
        }
    }

    /// Rewrites the strict entry at `key_hex` with the reads `now` a hash hit
    /// refreshed, while it still holds the reads `was` that hit validated, or
    /// is `stale`, the primary's entry the hit passed over for the base's: of
    /// two evaluations refreshing one entry the second leaves the first's.
    /// `seen` is the entry and result the hit read from disk, which spares
    /// decoding it again, and reading the base again when it came from there.
    fn refresh_strict(
        &self,
        key_hex: &str,
        was: &[Obs],
        now: &[Obs],
        seen: Option<(&DiskRead, &[u8])>,
        stale: Option<&[u8]>,
    ) {
        let below = seen
            .filter(|(read, _)| !read.writable)
            .map(|(read, _)| read.bytes.as_slice());
        self.update(key_hex, below, |current| {
            let current = current?;
            let decoded;
            let result_cbor = match seen {
                Some((read, result_cbor)) if read.bytes == *current || stale == Some(&*current) => {
                    result_cbor
                }
                _ => {
                    let (reads, result_cbor) = decode_strict_disk(&current)?;
                    if reads != was {
                        return None;
                    }
                    decoded = result_cbor;
                    &decoded
                }
            };
            encode_strict_disk(now, result_cbor).ok()
        });
    }

    /// Puts `entry`'s row into the lazy bucket at `key_hex` in place of the
    /// row with the same guards, keeping every other row as it is on disk, as
    /// another evaluation may have added rows since this one read the bucket.
    /// A refresh of the row a hit validated replaces only a row in `was`, it
    /// and the rows the hit passed over for it: a row for those guards that
    /// another evaluation stored since is newer.
    fn merge_lazy_row(&self, key_hex: &str, entry: &LazyMemoEntry, was: Option<&[&LazyMemoEntry]>) {
        let Ok(row) = encode_lazy_row(&entry.guards, &entry.reads, &entry.result_cbor) else {
            return;
        };
        self.update(key_hex, None, |current| {
            let current = current.unwrap_or_default();
            let mut rows = Vec::new();
            for ((guards, reads, result_cbor), span) in
                decode_lazy_rows(&current).unwrap_or_default()
            {
                if guards != entry.guards {
                    rows.push(current[span].to_vec());
                } else if reads == entry.reads && result_cbor == entry.result_cbor {
                    // the row is on disk as it is
                    return None;
                } else if was.is_some_and(|was| {
                    !was.iter()
                        .any(|w| reads == w.reads && result_cbor == w.result_cbor)
                }) {
                    return None;
                }
            }
            rows.push(row);
            encode_lazy_disk(&fit_lazy_rows(rows, MAX_LAZY_PER_FN, MAX_LAZY_DISK_BYTES)).ok()
        });
    }

    /// Remove a rejected entry under the writer lock, as
    /// `IrCache::discard_rejected` does: `rejected` is the payload that failed
    /// to decode, or `None` for one that failed its integrity check. A valid
    /// replacement a sibling process wrote in between is kept.
    fn discard_rejected(&self, key_hex: &str, rejected: Option<&[u8]>) {
        let Some(root) = self.layered.writable_root() else {
            return;
        };
        let Some(_lock) = cachefs::write_lock(root) else {
            return;
        };
        let path = entry_in(root, key_hex);
        let Some((file, md)) = cachefs::open_entry(&path).file() else {
            return;
        };
        let Ok(current) = Self::read_checked(key_hex, &file, md.len()) else {
            return;
        };
        drop(file);
        if current.is_none() || current.as_deref() == rejected {
            let _ = fs::remove_file(path);
        }
    }
}

/// Where the entry `key_hex` lives in the store directory `dir`, sharded by
/// its first two characters.
fn entry_in(dir: &Path, key_hex: &str) -> PathBuf {
    dir.join(&key_hex[..2]).join(&key_hex[2..])
}

type LazyFnKey = ([u8; 32], String);
type LazyBucket = Vec<Arc<LazyMemoEntry>>;

/// Per-evaluator pure-call memo table and statistics for `builtins.wasm`.
pub(crate) struct WasmMemo {
    strict: RwLock<FifoCache<StrictKey, Arc<MemoEntry>>>,
    /// A function's bucket is here once its disk bucket was merged into it.
    lazy: RwLock<FifoCache<LazyFnKey, LazyBucket>>,
    disk_enabled: bool,
    disk: OnceLock<Option<DiskStore>>,
    pub calls: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub disk_hits: AtomicU64,
    pub exec_ns: AtomicU64,
}

impl WasmMemo {
    pub(crate) fn new(disk_enabled: bool) -> Self {
        Self {
            strict: RwLock::new(FifoCache::new(MAX_STRICT_ENTRIES)),
            lazy: RwLock::new(FifoCache::new(MAX_LAZY_FNS)),
            disk_enabled,
            disk: OnceLock::new(),
            calls: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            disk_hits: AtomicU64::new(0),
            exec_ns: AtomicU64::new(0),
        }
    }

    pub(crate) fn stats(&self) -> WasmStats {
        WasmStats {
            calls: self.calls.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            disk_hits: self.disk_hits.load(Ordering::Relaxed),
            exec_ns: self.exec_ns.load(Ordering::Relaxed),
        }
    }

    fn disk(&self, session: &Arc<Session>) -> Option<&DiskStore> {
        if !self.disk_enabled {
            return None;
        }
        self.disk.get_or_init(|| DiskStore::open(session)).as_ref()
    }

    pub(crate) fn lookup_strict(
        &self,
        ev: &mut Evaluator,
        key: &StrictKey,
        pos: Pos,
    ) -> EvalResult<Option<LookupHit>> {
        // bound first: a guard in the `if let` would live through the write below
        let cached = self.strict.read().unwrap().get(key).cloned();
        if let Some(entry) = cached {
            let mut reads = entry.reads.clone();
            if let Some(refreshed) = check_obs(ev, &mut reads) {
                replay_obs(ev, &reads);
                // a racy mtime refreshes every hit to the same reads: then
                // there is nothing to write
                if refreshed && reads != entry.reads {
                    if let Some(disk) = self.disk(ev.session()) {
                        disk.refresh_strict(&hex(key), &entry.reads, &reads, None, None);
                    }
                    let mut table = self.strict.write().unwrap();
                    if let Some(current) = table.get_mut(key)
                        && Arc::ptr_eq(current, &entry)
                    {
                        *current = Arc::new(MemoEntry { reads, ..*entry });
                    }
                }
                self.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(LookupHit {
                    word: entry.result_word,
                    from_disk: false,
                }));
            }
        }

        let Some(disk) = self.disk(ev.session()) else {
            return Ok(None);
        };
        let key_hex = hex(key);
        // the primary's entry, then the base's: one for files that changed
        // since does not hide the base's
        let mut stale = None;
        for read in disk.read_layers(&key_hex) {
            let Some((was, result_cbor)) = decode_strict_disk(&read.bytes) else {
                disk.reject(&key_hex, &read);
                continue;
            };
            let mut reads = was.clone();
            let Some(refreshed) = check_obs(ev, &mut reads) else {
                if read.writable {
                    stale = Some(read.bytes);
                }
                continue;
            };
            // a result this binary cannot read back is a miss, not an error
            let Ok(result_word) = cbor::decode_word(ev, &result_cbor, pos) else {
                disk.reject(&key_hex, &read);
                continue;
            };
            replay_obs(ev, &reads);
            if refreshed && reads != was {
                let seen = Some((&read, result_cbor.as_slice()));
                disk.refresh_strict(&key_hex, &was, &reads, seen, stale.as_deref());
            }
            self.strict
                .write()
                .unwrap()
                .insert(*key, Arc::new(MemoEntry { reads, result_word }));
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            self.disk_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(LookupHit {
                word: result_word,
                from_disk: true,
            }));
        }
        Ok(None)
    }

    pub(crate) fn store_strict(
        &self,
        ev: &Evaluator,
        key: StrictKey,
        reads: Vec<Obs>,
        result_word: Word,
        result_cbor: &[u8],
    ) {
        let Some(reads) = memo_reads(reads) else {
            return;
        };
        if let Some(disk) = self.disk(ev.session())
            && disk.writable()
            && let Ok(encoded) = encode_strict_disk(&reads, result_cbor)
        {
            disk.write(&hex(&key), &encoded);
        }
        self.strict
            .write()
            .unwrap()
            .insert(key, Arc::new(MemoEntry { reads, result_word }));
    }

    pub(crate) fn lookup_lazy(
        &self,
        ev: &mut Evaluator,
        module_hash: [u8; 32],
        function: &str,
        root_arg: Word,
        pos: Pos,
    ) -> EvalResult<Option<LookupHit>> {
        let fn_key = (module_hash, function.to_string());
        let cached = self.lazy.read().unwrap().get(&fn_key).cloned();
        let bucket = match cached {
            Some(bucket) => bucket,
            None => self.load_lazy(ev, &fn_key),
        };
        let mut failed: Vec<&Arc<LazyMemoEntry>> = Vec::new();
        for (i, entry) in bucket.iter().enumerate() {
            // a row both layers hold fails as the primary's copy did
            let same = |f: &&Arc<LazyMemoEntry>| {
                f.guards == entry.guards
                    && f.reads == entry.reads
                    && f.result_cbor == entry.result_cbor
            };
            if failed.iter().any(same) {
                continue;
            }
            let Some((reads, refreshed, word)) = Self::matches(ev, entry, root_arg, pos)? else {
                failed.push(entry);
                continue;
            };
            replay_obs(ev, &reads);
            let from_disk = entry.from_disk.swap(false, Ordering::Relaxed);
            if refreshed && reads != entry.reads {
                let fresh = LazyMemoEntry::new(
                    entry.guards.clone(),
                    reads,
                    word,
                    entry.result_cbor.clone(),
                );
                // the primary's row for these guards that this hit passed
                // over for the base's, which it replaces too
                let stale: Vec<_> = (bucket[..i].iter())
                    .filter(|e| e.guards == entry.guards)
                    .collect();
                self.refresh_lazy(ev, &fn_key, entry, &stale, fresh);
            }
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            if from_disk {
                self.disk_hits.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(Some(LookupHit { word, from_disk }));
        }
        Ok(None)
    }

    /// Whether `entry` answers a call on `root_arg`: its reads, refreshed when
    /// a hash vouched for a changed stat, whether they were, and its result.
    fn matches(
        ev: &mut Evaluator,
        entry: &LazyMemoEntry,
        root_arg: Word,
        pos: Pos,
    ) -> EvalResult<Option<(Vec<Obs>, bool, Word)>> {
        // the reads first: once a file a guard depends on changed, the
        // guard's path may lead where a fresh call would not go
        let mut reads = entry.reads.clone();
        let Some(refreshed) = check_obs(ev, &mut reads) else {
            return Ok(None);
        };
        match validate_lazy_guards(ev, root_arg, &entry.guards) {
            Ok(true) => {}
            Err(e) if e.kind == ErrorKind::Cancelled => return Err(e),
            // an error on a guard's path is this candidate's miss: the
            // call itself may never take that path
            Ok(false) | Err(_) => return Ok(None),
        }
        // the guards can evaluate anything, during which a file may change
        let Some(again) = check_obs(ev, &mut reads) else {
            return Ok(None);
        };
        let Some(word) = entry.result(ev, pos) else {
            return Ok(None);
        };
        Ok(Some((reads, refreshed || again, word)))
    }

    /// Merges the disk bucket of `fn_key` into memory, once until the
    /// memory bucket is evicted, so a miss reads the disk once.
    fn load_lazy(&self, ev: &Evaluator, fn_key: &LazyFnKey) -> LazyBucket {
        let mut bucket = LazyBucket::new();
        if let Some(disk) = self.disk(ev.session()) {
            let key_hex = lazy_disk_key(&fn_key.0, &fn_key.1);
            // each layer's rows, the primary's first: a row there for files
            // that changed since does not hide the base's for its guards,
            // which a lookup tries next, and a base row the primary holds
            // too stays, for when the primary's is replaced
            for read in disk.read_layers(&key_hex) {
                let Some(rows) = raw_lazy_rows(&read.bytes) else {
                    disk.reject(&key_hex, &read);
                    continue;
                };
                for row in rows {
                    // a row this binary cannot read back is dropped,
                    // and the next store rewrites the bucket without it
                    let Some(reads) = wire::decode_readset(row.reads) else {
                        continue;
                    };
                    let mut entry =
                        LazyMemoEntry::read(row.guards, reads, row.result_cbor.to_vec());
                    entry.from_disk.store(true, Ordering::Relaxed);
                    entry.base = read.base;
                    bucket.push(Arc::new(entry));
                }
            }
        }
        // a fiber that loaded it meanwhile may have stored a row since
        let mut table = self.lazy.write().unwrap();
        if let Some(current) = table.get(fn_key) {
            return current.clone();
        }
        table.insert(fn_key.clone(), bucket.clone());
        bucket
    }

    pub(crate) fn store_lazy(
        &self,
        ev: &mut Evaluator,
        module_hash: [u8; 32],
        function: &str,
        mut entry: LazyMemoEntry,
    ) {
        if entry.guards.is_empty() {
            return;
        }
        let Some(reads) = memo_reads(mem::take(&mut entry.reads)) else {
            return;
        };
        entry.reads = reads;
        let fn_key = (module_hash, function.to_string());
        // once a bucket is in memory a lookup does not read the disk, so it
        // must hold the rows on disk
        let loaded = self.lazy.read().unwrap().get(&fn_key).is_some();
        if !loaded {
            self.load_lazy(ev, &fn_key);
        }
        self.save_lazy(ev, &fn_key, entry);
    }

    /// Puts `entry` into the bucket of `fn_key`, on disk and then in memory.
    fn save_lazy(&self, ev: &Evaluator, fn_key: &LazyFnKey, entry: LazyMemoEntry) {
        if let Some(disk) = self.disk(ev.session())
            && disk.writable()
        {
            disk.merge_lazy_row(&lazy_disk_key(&fn_key.0, &fn_key.1), &entry, None);
        }
        self.push_lazy_memory(fn_key.clone(), Arc::new(entry));
    }

    /// Replaces `was`, the entry a hit validated, with `fresh`, its reads
    /// refreshed, where it is still there, and drops the `stale` entries with
    /// its guards that the hit passed over: a row another call stored for
    /// the same guards meanwhile stays.
    fn refresh_lazy(
        &self,
        ev: &Evaluator,
        fn_key: &LazyFnKey,
        was: &Arc<LazyMemoEntry>,
        stale: &[&Arc<LazyMemoEntry>],
        fresh: LazyMemoEntry,
    ) {
        if let Some(disk) = self.disk(ev.session())
            && disk.writable()
        {
            let seen: Vec<&LazyMemoEntry> = (stale.iter().map(|e| &***e)).chain([&**was]).collect();
            disk.merge_lazy_row(&lazy_disk_key(&fn_key.0, &fn_key.1), &fresh, Some(&seen));
        }
        // in the slot, and the layer's place, of the row it refreshes
        let mut fresh = fresh;
        fresh.base = was.base;
        let mut table = self.lazy.write().unwrap();
        if let Some(list) = table.get_mut(fn_key)
            && let Some(slot) = list.iter_mut().find(|e| Arc::ptr_eq(e, was))
        {
            *slot = Arc::new(fresh);
            list.retain(|e| !stale.iter().any(|s| Arc::ptr_eq(e, s)));
        }
    }

    /// Puts `entry` among the bucket's primary rows, in place of the one with
    /// its guards: the base's rows stay, after them, as a fresh evaluation
    /// would find them once the files match again.
    fn push_lazy_memory(&self, fn_key: LazyFnKey, entry: Arc<LazyMemoEntry>) {
        let mut table = self.lazy.write().unwrap();
        if let Some(list) = table.get_mut(&fn_key) {
            list.retain(|e| e.base || e.guards != entry.guards);
            let mut primary = list.iter().take_while(|e| !e.base).count();
            if primary >= MAX_LAZY_PER_FN {
                list.remove(0);
                primary -= 1;
            }
            list.insert(primary, entry);
            return;
        }
        table.insert(fn_key, vec![entry]);
    }
}

/// The reads of one call without exact repeats, as the trace keeps them, or
/// `None` when two of them disagree about one subject, as when a file
/// changed between two reads: no later state of the files holds both.
fn memo_reads(obs: Vec<Obs>) -> Option<Vec<Obs>> {
    let reads = trace::dedupe(obs);
    let mut seen = FxHashSet::default();
    reads
        .iter()
        .all(|o| seen.insert(o.dedupe_key()))
        .then_some(reads)
}

/// Whether the evaluation may read every path in `reads`, as a live read
/// would have to: an entry an impure evaluation made can hold a file a pure
/// one may not read. A tracked read's `Obs::Canon` names the path it was
/// given, and where its links lead must be allowed too, since a path in the
/// project can lead out of it; a store path that resolves to nothing on
/// disk was read through a copy, which a live read finds only where this
/// evaluation holds it.
fn admitted(ev: &Evaluator, reads: &[Obs]) -> bool {
    reads.iter().all(|o| match o {
        Obs::Canon { path, target } => {
            store_hooks::allowed(ev, path)
                && match target {
                    // the target as the OS gave it, `C:\...` on Windows
                    Some(t) => store_hooks::allowed(ev, &sys::from_native(t)),
                    None => {
                        split_store_path(path).is_none() || store_hooks::locate(ev, path).is_some()
                    }
                }
        }
        Obs::File { path, .. }
        | Obs::Dir { path, .. }
        | Obs::Stat { path, .. }
        | Obs::ReadLink { path, .. } => store_hooks::allowed(ev, path),
        _ => true,
    })
}

/// Whether `reads` may be read and still hold, and whether validation
/// refreshed any of them in place.
fn check_obs(ev: &Evaluator, reads: &mut [Obs]) -> Option<bool> {
    if !admitted(ev, reads) {
        return None;
    }
    if reads.is_empty() {
        return Some(false);
    }
    let report = trace::validate::validate(reads, 1).ok()?;
    Some(report.refreshed > 0)
}

/// Records the reads of a hit in the evaluation's trace.
fn replay_obs(ev: &Evaluator, reads: &[Obs]) {
    if ev.trace().is_on() {
        for o in reads {
            ev.trace().record(o.clone());
        }
    }
}

fn navigate_path(ev: &mut Evaluator, root: Word, path: &[AccessStep]) -> EvalResult<Option<Word>> {
    let mut cur = root;
    for step in path {
        cur = ev.force(cur)?;
        match step {
            AccessStep::Attr(name) => {
                let Value::Attrs(attrs) = cur.view() else {
                    return Ok(None);
                };
                let Some(sym) = ev.interner.get(name.as_bytes()) else {
                    return Ok(None);
                };
                let Some(attr) = attrs.get(sym) else {
                    return Ok(None);
                };
                cur = attr.cell.get();
            }
            AccessStep::Index(idx) => {
                let Value::List(list) = cur.view() else {
                    return Ok(None);
                };
                let Some(cell) = list.cells().get(*idx as usize) else {
                    return Ok(None);
                };
                cur = cell.get();
            }
        }
    }
    Ok(Some(cur))
}

fn validate_lazy_guards(ev: &mut Evaluator, root: Word, guards: &[LazyGuard]) -> EvalResult<bool> {
    for guard in guards {
        match guard {
            LazyGuard::Leaf {
                path,
                cbor: expected,
                forced,
            } => {
                let Some(target) = navigate_path(ev, root, path)? else {
                    return Ok(false);
                };
                let actual = match forced {
                    Forced::Not => cbor::try_encode_forced(ev, target),
                    Forced::Top => {
                        let top = ev.force(target)?;
                        cbor::try_encode_forced(ev, top)
                    }
                    // cancellation stops the lookup; any other failure is a miss
                    Forced::Deep => match cbor::encode_word(ev, target, Pos::NONE) {
                        Ok(c) => Some(c),
                        Err(e) if e.kind == ErrorKind::Cancelled => return Err(e),
                        Err(_) => None,
                    },
                };
                if actual.as_ref() != Some(expected) {
                    return Ok(false);
                }
            }
            LazyGuard::AttrPresent { path, name } => {
                let Some(target) = navigate_path(ev, root, path)? else {
                    return Ok(false);
                };
                let forced = ev.force(target)?;
                let Value::Attrs(attrs) = forced.view() else {
                    return Ok(false);
                };
                let present = ev
                    .interner
                    .get(name.as_bytes())
                    .is_some_and(|sym| attrs.get(sym).is_some());
                if !present {
                    return Ok(false);
                }
            }
            LazyGuard::AttrAbsent { path, name } => {
                let Some(target) = navigate_path(ev, root, path)? else {
                    return Ok(false);
                };
                let forced = ev.force(target)?;
                let Value::Attrs(attrs) = forced.view() else {
                    return Ok(false);
                };
                if let Some(sym) = ev.interner.get(name.as_bytes())
                    && attrs.get(sym).is_some()
                {
                    return Ok(false);
                }
            }
            LazyGuard::ListLen { path, len } => {
                let Some(target) = navigate_path(ev, root, path)? else {
                    return Ok(false);
                };
                let forced = ev.force(target)?;
                let Value::List(list) = forced.view() else {
                    return Ok(false);
                };
                if list.len != *len {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

fn hex(digest: &[u8; 32]) -> String {
    blake3::Hash::from_bytes(*digest).to_hex().to_string()
}

fn lazy_disk_key(module_hash: &[u8; 32], function: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"iets-wasm-memo-lazy-v1");
    h.update(module_hash);
    h.update(&(function.len() as u64).to_le_bytes());
    h.update(function.as_bytes());
    h.finalize().to_hex().to_string()
}

fn encode_steps(enc: &mut Enc<'_>, path: &[AccessStep]) -> EncResult {
    enc.array(path.len() as u64)?;
    for step in path {
        enc.array(2)?;
        match step {
            AccessStep::Attr(name) => {
                enc.u8(0)?;
                enc.str(name)?;
            }
            AccessStep::Index(idx) => {
                enc.u8(1)?;
                enc.u32(*idx)?;
            }
        }
    }
    Ok(())
}

/// A declared count of `len` elements of at least `min_bytes` each, when it
/// is at most `cap` and the bytes left could hold them: a malformed entry is
/// a miss before anything is reserved for it.
fn bounded_len(dec: &Decoder<'_>, len: u64, min_bytes: usize, cap: usize) -> Option<usize> {
    let len = usize::try_from(len).ok().filter(|&n| n <= cap)?;
    let left = dec.input().len() - dec.position();
    (len.checked_mul(min_bytes)? <= left).then_some(len)
}

fn decode_steps(dec: &mut Decoder<'_>) -> Option<Vec<AccessStep>> {
    let len = dec.array().ok()??;
    let len = bounded_len(dec, len, 3, usize::MAX)?;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        if dec.array().ok()?? != 2 {
            return None;
        }
        match dec.u8().ok()? {
            0 => out.push(AccessStep::Attr(dec.str().ok()?.to_string())),
            1 => out.push(AccessStep::Index(dec.u32().ok()?)),
            _ => return None,
        }
    }
    Some(out)
}

fn encode_guards(enc: &mut Enc<'_>, guards: &[LazyGuard]) -> EncResult {
    enc.array(guards.len() as u64)?;
    for g in guards {
        enc.array(3)?;
        match g {
            LazyGuard::Leaf { path, cbor, forced } => {
                enc.u8(match forced {
                    Forced::Deep => 0,
                    Forced::Top => 3,
                    Forced::Not => 4,
                })?;
                encode_steps(enc, path)?;
                enc.bytes(cbor)?;
            }
            LazyGuard::AttrPresent { path, name } => {
                enc.u8(5)?;
                encode_steps(enc, path)?;
                enc.str(name)?;
            }
            LazyGuard::AttrAbsent { path, name } => {
                enc.u8(1)?;
                encode_steps(enc, path)?;
                enc.str(name)?;
            }
            LazyGuard::ListLen { path, len } => {
                enc.u8(2)?;
                encode_steps(enc, path)?;
                enc.u32(*len)?;
            }
        }
    }
    Ok(())
}

fn decode_guards(dec: &mut Decoder<'_>) -> Option<Vec<LazyGuard>> {
    let len = dec.array().ok()??;
    let len = bounded_len(dec, len, 4, MAX_LAZY_GUARDS)?;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        if dec.array().ok()?? != 3 {
            return None;
        }
        match dec.u8().ok()? {
            tag @ (0 | 3 | 4) => {
                let path = decode_steps(dec)?;
                let cbor = dec.bytes().ok()?.to_vec();
                let forced = match tag {
                    0 => Forced::Deep,
                    3 => Forced::Top,
                    _ => Forced::Not,
                };
                out.push(LazyGuard::Leaf { path, cbor, forced });
            }
            5 => {
                let path = decode_steps(dec)?;
                let name = dec.str().ok()?.to_string();
                out.push(LazyGuard::AttrPresent { path, name });
            }
            1 => {
                let path = decode_steps(dec)?;
                let name = dec.str().ok()?.to_string();
                out.push(LazyGuard::AttrAbsent { path, name });
            }
            2 => {
                let path = decode_steps(dec)?;
                let len = dec.u32().ok()?;
                out.push(LazyGuard::ListLen { path, len });
            }
            _ => return None,
        }
    }
    Some(out)
}

fn encode_strict_disk(reads: &[Obs], result_cbor: &[u8]) -> EncResult<Vec<u8>> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(3)?;
    enc.u8(DISK_VERSION)?;
    enc.bytes(&wire::encode_readset(reads))?;
    enc.bytes(result_cbor)?;
    Ok(buf)
}

fn decode_strict_disk(raw: &[u8]) -> Option<(Vec<Obs>, Vec<u8>)> {
    let mut dec = Decoder::new(raw);
    if dec.array().ok()?? != 3 || dec.u8().ok()? != DISK_VERSION {
        return None;
    }
    let reads = wire::decode_readset(dec.bytes().ok()?)?;
    let result_cbor = dec.bytes().ok()?.to_vec();
    (dec.position() == raw.len()).then_some((reads, result_cbor))
}

/// One row of a lazy bucket on disk.
fn encode_lazy_row(guards: &[LazyGuard], reads: &[Obs], result_cbor: &[u8]) -> EncResult<Vec<u8>> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(3)?;
    encode_guards(&mut enc, guards)?;
    enc.bytes(&wire::encode_readset(reads))?;
    enc.bytes(result_cbor)?;
    Ok(buf)
}

/// The rows of `rows` (oldest first) that fit `max_rows` and `max_bytes`,
/// newest first and in their order: a row too large for what is left is
/// skipped, and older ones still fit.
fn fit_lazy_rows(rows: Vec<Vec<u8>>, max_rows: usize, max_bytes: usize) -> Vec<Vec<u8>> {
    let mut total = 0;
    let mut kept = Vec::new();
    for row in rows.into_iter().rev() {
        if kept.len() == max_rows {
            break;
        }
        if total + row.len() <= max_bytes {
            total += row.len();
            kept.push(row);
        }
    }
    kept.reverse();
    kept
}

/// A lazy bucket on disk from rows `encode_lazy_row` made.
fn encode_lazy_disk(rows: &[Vec<u8>]) -> EncResult<Vec<u8>> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(2)?;
    enc.u8(DISK_VERSION)?;
    enc.array(rows.len() as u64)?;
    buf.extend(rows.iter().flatten());
    Ok(buf)
}

type LazyDiskRow = (Vec<LazyGuard>, Vec<Obs>, Vec<u8>);

/// The rows of a lazy bucket on disk, each with its byte span in `raw`.
fn decode_lazy_rows(raw: &[u8]) -> Option<Vec<(LazyDiskRow, Range<usize>)>> {
    raw_lazy_rows(raw)?
        .into_iter()
        .map(|row| {
            let reads = wire::decode_readset(row.reads)?;
            Some(((row.guards, reads, row.result_cbor.to_vec()), row.span))
        })
        .collect()
}

/// One row of a lazy bucket on disk with only its guards decoded: what
/// decides whether the rest is worth decoding.
struct RawLazyRow<'a> {
    guards: Vec<LazyGuard>,
    /// `wire::encode_readset`'s bytes.
    reads: &'a [u8],
    result_cbor: &'a [u8],
    span: Range<usize>,
}

fn raw_lazy_rows(raw: &[u8]) -> Option<Vec<RawLazyRow<'_>>> {
    let mut dec = Decoder::new(raw);
    if dec.array().ok()?? != 2 || dec.u8().ok()? != DISK_VERSION {
        return None;
    }
    let count = dec.array().ok()??;
    let count = bounded_len(&dec, count, 4, MAX_LAZY_PER_FN)?;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let start = dec.position();
        if dec.array().ok()?? != 3 {
            return None;
        }
        let guards = decode_guards(&mut dec)?;
        let reads = dec.bytes().ok()?;
        let result_cbor = dec.bytes().ok()?;
        out.push(RawLazyRow {
            guards,
            reads,
            result_cbor,
            span: start..dec.position(),
        });
    }
    (dec.position() == raw.len()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Env;
    use crate::eval::EvalConfig;
    use std::path::Path;
    use tempfile::tempdir;

    /// A session with a disk cache in `dir`, whatever `IETS_CACHE` the
    /// process has.
    fn cached_session(dir: &tempfile::TempDir) -> Arc<Session> {
        let session = Session::with_env(Env::isolated());
        // the settings read the environment of the session entered then
        let entered = session.enter();
        let _ = session.settings();
        drop(entered);
        session.set_cache_dir(dir.path().to_str().unwrap());
        session
    }

    fn file(hash: u8) -> Obs {
        Obs::File {
            path: b"/x".to_vec(),
            size: 1,
            mtime_ns: 1,
            ctime_ns: 1,
            dev: 1,
            ino: 1,
            hash: [hash; 32],
            follow: true,
        }
    }

    /// A bucket that declares more guards or rows than its bytes could hold
    /// is a miss, not a reservation for them.
    #[test]
    fn a_bucket_declaring_more_than_it_holds_is_rejected() {
        for (rows, guards) in [(1, u64::from(u32::MAX)), (u64::from(u32::MAX), 0)] {
            let mut raw = Vec::new();
            let mut enc = Encoder::new(&mut raw);
            enc.array(2)
                .unwrap()
                .u8(DISK_VERSION)
                .unwrap()
                .array(rows)
                .unwrap();
            enc.array(3).unwrap().array(guards).unwrap();
            assert!(
                decode_lazy_rows(&raw).is_none(),
                "{rows} rows, {guards} guards"
            );
        }
    }

    /// Two reads of one file that saw different bytes cannot both hold, so
    /// the call is not stored; a repeat of the same read is one observation.
    #[test]
    fn conflicting_reads_are_not_stored() {
        assert_eq!(memo_reads(vec![file(1), file(1)]), Some(vec![file(1)]));
        assert_eq!(memo_reads(vec![file(1), file(2)]), None);
    }

    /// A saved result this binary cannot decode is a miss, and the entry
    /// goes.
    #[test]
    fn an_unreadable_saved_result_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let session = cached_session(&dir);
        let _entered = session.enter();
        let mut ev = EvalConfig::new().build();
        let memo = ev.wasm_memo.clone();
        let key = strict_key(&[1; 32], "f", &[0xf6]);
        let disk = memo.disk(ev.session()).expect("a disk store");
        let entry = encode_strict_disk(&[], &[0x9f, 0xff]).unwrap();
        disk.write(&hex(&key), &entry);
        assert!(disk.read(&hex(&key)).is_some());
        let hit = memo
            .lookup_strict(&mut ev, &key, Pos::NONE)
            .expect("no error");
        assert!(hit.is_none());
        assert!(disk.read(&hex(&key)).is_none(), "the entry is discarded");
    }

    fn lazy_entry(attr: &str) -> LazyMemoEntry {
        let guards = vec![LazyGuard::Leaf {
            path: vec![AccessStep::Attr(attr.into())],
            cbor: vec![0x01],
            forced: Forced::Top,
        }];
        LazyMemoEntry::new(guards, Vec::new(), Word::TRUE, vec![0xf5])
    }

    /// Two evaluations that loaded a function's bucket before either stored
    /// a row both keep their row on disk: the second store merges.
    #[test]
    fn lazy_rows_of_two_evaluations_merge_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let session = cached_session(&dir);
        let _entered = session.enter();
        let mut ev = EvalConfig::new().build();
        let fn_key = ([2; 32], "f".to_string());
        let (a, b) = (WasmMemo::new(true), WasmMemo::new(true));
        b.load_lazy(&ev, &fn_key);
        a.store_lazy(&mut ev, fn_key.0, "f", lazy_entry("a"));
        b.store_lazy(&mut ev, fn_key.0, "f", lazy_entry("b"));
        let fresh = WasmMemo::new(true);
        let bucket = fresh.load_lazy(&ev, &fn_key);
        assert_eq!(bucket.len(), 2);
    }

    /// A hit's refresh rewrites the row it validated and no other: a row
    /// another evaluation stored for the same guards since then stays.
    #[test]
    fn a_refresh_leaves_a_newer_row_for_its_guards() {
        let dir = tempdir().unwrap();
        let disk = store(&dir.path().join("wasm-memo"));
        let key = "cd".repeat(32);
        let row = |hash: u8| {
            let mut entry = lazy_entry("a");
            entry.reads = vec![file(hash)];
            entry
        };
        let (old, newer, refreshed) = (row(1), row(2), row(3));
        let reads_on_disk = || {
            let rows = decode_lazy_rows(&disk.read(&key).unwrap().bytes).unwrap();
            assert_eq!(rows.len(), 1);
            rows[0].0.1.clone()
        };
        disk.merge_lazy_row(&key, &old, None);
        disk.merge_lazy_row(&key, &newer, None);
        disk.merge_lazy_row(&key, &refreshed, Some(&[&old]));
        assert_eq!(reads_on_disk(), newer.reads);
        disk.merge_lazy_row(&key, &refreshed, Some(&[&newer]));
        assert_eq!(reads_on_disk(), refreshed.reads);
    }

    /// A bucket's results stay encoded until a row of it matches: a load
    /// decodes none, and a row whose result does not decode is a miss then.
    #[test]
    fn a_loaded_bucket_decodes_no_result() {
        let dir = tempfile::tempdir().unwrap();
        let session = cached_session(&dir);
        let _entered = session.enter();
        let mut ev = EvalConfig::new().build();
        let fn_key = ([5; 32], "f".to_string());
        let mut entry = lazy_entry("a");
        entry.result_cbor = vec![0x9f, 0xff];
        WasmMemo::new(true).store_lazy(&mut ev, fn_key.0, "f", entry);
        let bucket = WasmMemo::new(true).load_lazy(&ev, &fn_key);
        assert_eq!(bucket.len(), 1);
        assert!(bucket[0].result_word.get().is_none());
        assert!(bucket[0].result(&mut ev, Pos::NONE).is_none());
    }

    /// A load that finishes after another fiber loaded the bucket and added
    /// to it keeps that bucket, not the rows it read before.
    #[test]
    fn a_late_load_keeps_the_rows_stored_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let session = cached_session(&dir);
        let _entered = session.enter();
        let ev = EvalConfig::new().build();
        let memo = WasmMemo::new(false);
        let fn_key = ([3; 32], "f".to_string());
        memo.load_lazy(&ev, &fn_key);
        memo.save_lazy(&ev, &fn_key, lazy_entry("a"));
        let bucket = memo.load_lazy(&ev, &fn_key);
        assert_eq!(bucket.len(), 1);
    }

    /// A row stored for some guards leaves the base's row for them, behind
    /// the primary's rows: the files may come back to what the base saw.
    #[test]
    fn a_stored_row_keeps_the_base_row_behind_it() {
        let memo = WasmMemo::new(false);
        let fn_key = ([4; 32], "f".to_string());
        let mut base = lazy_entry("a");
        base.base = true;
        // as a load leaves it: the primary's rows, then the base's
        let bucket = vec![Arc::new(lazy_entry("b")), Arc::new(base)];
        memo.lazy.write().unwrap().insert(fn_key.clone(), bucket);
        memo.push_lazy_memory(fn_key.clone(), Arc::new(lazy_entry("a")));
        let bucket = memo.lazy.read().unwrap().get(&fn_key).cloned().unwrap();
        let rows: Vec<_> = (bucket.iter())
            .map(|e| (e.base, e.guards.clone() == lazy_entry("a").guards))
            .collect();
        assert_eq!(rows, [(false, false), (false, true), (true, true)]);
    }

    /// A refreshed base row keeps its place among the base's rows, behind
    /// the primary's, which the next store counts.
    #[test]
    fn a_refreshed_base_row_stays_with_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let session = cached_session(&dir);
        let _entered = session.enter();
        let ev = EvalConfig::new().build();
        let memo = WasmMemo::new(false);
        let fn_key = ([6; 32], "f".to_string());
        let base_row = |attr| {
            let mut e = lazy_entry(attr);
            e.base = true;
            Arc::new(e)
        };
        let (a, b) = (base_row("a"), base_row("b"));
        let bucket = vec![Arc::new(lazy_entry("p")), a, b.clone()];
        memo.lazy.write().unwrap().insert(fn_key.clone(), bucket);
        memo.refresh_lazy(&ev, &fn_key, &b, &[], lazy_entry("b"));
        let bucket = memo.lazy.read().unwrap().get(&fn_key).cloned().unwrap();
        let layers: Vec<_> = bucket.iter().map(|e| e.base).collect();
        assert_eq!(layers, [false, true, true]);
    }

    /// The disk bucket keeps the newest rows that fit both limits.
    #[test]
    fn a_disk_bucket_keeps_the_newest_rows_that_fit() {
        let rows = |lens: &[usize]| lens.iter().map(|&n| vec![0; n]).collect::<Vec<_>>();
        assert_eq!(fit_lazy_rows(rows(&[3, 4, 5]), 8, 9), rows(&[4, 5]));
        assert_eq!(fit_lazy_rows(rows(&[3, 4, 5]), 2, 100), rows(&[4, 5]));
        assert_eq!(fit_lazy_rows(rows(&[3, 4, 10]), 8, 9), rows(&[3, 4]));
    }

    fn store(root: &Path) -> DiskStore {
        assert!(cachefs::prepare(root, Shape::ShardedFiles, false));
        DiskStore {
            layered: cachefs::Layered::writable(root.to_path_buf()),
            swept: AtomicBool::new(true),
        }
    }

    #[test]
    fn rejecting_an_entry_preserves_a_siblings_replacement() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("wasm-memo");
        let (reader, writer) = (store(&root), store(&root));
        let key = "ab".repeat(32);

        writer.write(&key, b"undecodable");
        let rejected = reader.read(&key).unwrap().bytes;
        writer.write(&key, b"replacement");
        reader.discard_rejected(&key, Some(&rejected));
        reader.discard_rejected(&key, None);
        assert_eq!(
            reader.read(&key).map(|r| r.bytes).as_deref(),
            Some(&b"replacement"[..])
        );

        writer.write(&key, &rejected);
        reader.discard_rejected(&key, Some(&rejected));
        assert!(!entry_in(&root, &key).exists());
    }
}
