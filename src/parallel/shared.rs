//! Shared-by-handle containers for the evaluator state that every fiber
//! must see: file table, import cache, source-to-store map, derivation
//! tables. Cloning shares.

use std::array;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::ops::Index;
use std::ptr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use std::vec::IntoIter;

use crate::eval::{FileInfo, Pos};
use crate::runtime::Word;
use crate::runtime::arena::NSTATS;
use crate::runtime::heap::Heap;
use crate::session::Session;
use crate::syntax::ast::FileId;
use crate::syntax::symbol::{FxHashMap, Sym};

use super::interner;

/// The map, and a count of the changes its owner marks with
/// [`SharedMap::changed`] (what a structure built from the map is made of),
/// so such a structure can tell it is stale. Clones share both.
pub struct SharedMap<K, V>(Arc<Mutex<FxHashMap<K, V>>>, Arc<AtomicU64>);

impl<K, V> Clone for SharedMap<K, V> {
    fn clone(&self) -> Self {
        SharedMap(self.0.clone(), self.1.clone())
    }
}

impl<K, V> Default for SharedMap<K, V> {
    fn default() -> Self {
        SharedMap(
            Arc::new(Mutex::new(FxHashMap::default())),
            Arc::new(AtomicU64::new(0)),
        )
    }
}

impl<K, V> SharedMap<K, V> {
    /// Counts one change; call it with the map's lock held, so a reader that
    /// holds the lock sees the count and the entries agree.
    pub fn changed(&self) {
        self.1.fetch_add(1, Ordering::Relaxed);
    }

    /// The changes counted so far.
    pub fn changes(&self) -> u64 {
        self.1.load(Ordering::Relaxed)
    }
}

impl<K: Hash + Eq, V: Clone> SharedMap<K, V> {
    pub fn get<Q: ?Sized + Hash + Eq>(&self, k: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.0.lock().unwrap().get(k).cloned()
    }

    pub fn insert(&self, k: K, v: V) -> Option<V> {
        self.0.lock().unwrap().insert(k, v)
    }

    /// Insert `v` unless `k` is present; return the value now stored.
    pub fn get_or_insert(&self, k: K, v: V) -> V {
        self.0.lock().unwrap().entry(k).or_insert(v).clone()
    }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The map itself, for callers that read it whole (`iets build`).
    pub fn lock(&self) -> MutexGuard<'_, FxHashMap<K, V>> {
        self.0.lock().unwrap()
    }

    /// Snapshot of all entries.
    pub fn iter(&self) -> IntoIter<(K, V)>
    where
        K: Clone,
    {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>()
            .into_iter()
    }
}

struct FilesInner {
    /// `list[i]` points at file `i`, stored before `len` publishes it, so
    /// a lookup takes no lock: compiles on every worker read the table, and
    /// a mutex around it was contended at eight workers.
    list: *mut Box<FileInfo>,
    len: AtomicUsize,
    adder: Mutex<Adder>,
    /// A table constructed in a session keeps its heap alive.
    _heap: Arc<Heap>,
}

/// What only an add touches.
struct Adder {
    ids: HashMap<Vec<u8>, FileId>,
    /// Global source offset the next file starts at (`Pos` space).
    next_base: u32,
}

// SAFETY: writers hold the adder lock and only initialize unpublished
// slots. Readers acquire `len` before borrowing an immutable box.
unsafe impl Sync for FilesInner where FileInfo: Send + Sync {}
unsafe impl Send for FilesInner where FileInfo: Send + Sync {}

impl Drop for FilesInner {
    fn drop(&mut self) {
        // SAFETY: the last owner has exclusive access. Only this prefix
        // has been initialized, and each slot owns its box.
        let entries = ptr::slice_from_raw_parts_mut(self.list, *self.len.get_mut());
        unsafe { ptr::drop_in_place(entries) };
        interner::unmap_per_sym(self.list);
    }
}

/// Includes the file's end-of-input position.
fn source_span(len: usize) -> u32 {
    assert!(len < u32::MAX as usize, "sources exceed 4 GiB");
    len as u32 + 1
}

impl FilesInner {
    /// Appends `info`, its line table already made outside the lock.
    fn push(&self, a: &mut Adder, mut info: FileInfo, span: u32) -> FileId {
        let n = self.len.load(Ordering::Relaxed);
        assert!(n < interner::MAX_SYMS, "too many files");
        let base = a.next_base;
        a.next_base = base.checked_add(span).expect("sources exceed 4 GiB");
        info.base = base;
        // SAFETY: the adder lock owns the next uninitialized slot, and
        // readers cannot reach it until the release store below.
        unsafe { self.list.add(n).write(Box::new(info)) };
        self.len.store(n + 1, Ordering::Release);
        FileId(n as u32)
    }

    fn get(&self, i: usize) -> Option<&FileInfo> {
        if i >= self.len.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: entries below `len` were published before it. Their boxes
        // remain at stable addresses for the lifetime of this table.
        Some(unsafe { &**self.list.add(i) })
    }
}

/// Append-only table owning each file's path, global base offset and line
/// table. Lint reporting can also cache the source and its parsed tree.
#[derive(Clone)]
pub struct Files(Arc<FilesInner>);

impl Default for Files {
    fn default() -> Self {
        Self::new()
    }
}

impl Files {
    /// A file table for the session this thread entered.
    pub fn new() -> Files {
        Files::in_heap(Session::current().heap.clone())
    }

    pub fn in_heap(heap: Arc<Heap>) -> Files {
        Files(Arc::new(FilesInner {
            list: interner::per_sym(),
            len: AtomicUsize::new(0),
            adder: Mutex::new(Adder {
                ids: HashMap::new(),
                next_base: 0,
            }),
            _heap: heap,
        }))
    }

    /// Register the file at `path`, or return its id: every compile of one
    /// path reads the same text. The line table is made outside the lock;
    /// a racing add of the same path keeps the first.
    pub fn add(&self, path: &[u8], src: &[u8]) -> FileId {
        if let Some(id) = self.0.adder.lock().unwrap().ids.get(path) {
            return *id;
        }
        let span = source_span(src.len());
        let info = FileInfo::new(path.to_vec(), src, 0);
        let mut a = self.0.adder.lock().unwrap();
        if let Some(id) = a.ids.get(path) {
            return *id;
        }
        let id = self.0.push(&mut a, info, span);
        a.ids.insert(path.to_vec(), id);
        id
    }

    /// Register a text that `path` only names (`«string»`, `«arg»`): two
    /// texts may share a name.
    pub fn add_text(&self, path: &[u8], src: &[u8]) -> FileId {
        let span = source_span(src.len());
        let info = FileInfo::new(path.to_vec(), src, 0);
        self.0.push(&mut self.0.adder.lock().unwrap(), info, span)
    }

    /// Borrows a file from this table.
    ///
    /// ```compile_fail,E0515
    /// fn retain(files: iets::parallel::shared::Files) -> &'static iets::eval::FileInfo {
    ///     files.get(0).unwrap()
    /// }
    /// ```
    pub fn get(&self, i: usize) -> Option<&FileInfo> {
        self.0.get(i)
    }

    /// The file whose base range holds `pos`, and the offset inside it.
    pub fn file_of(&self, pos: Pos) -> Option<(&FileInfo, u32)> {
        let file = self.get(self.index_of(pos)?)?;
        Some((file, pos.0 - file.base))
    }

    pub(crate) fn index_of(&self, pos: Pos) -> Option<usize> {
        if pos.is_none() {
            return None;
        }
        let n = self.len();
        // the bases grow with the index: the last file starting at or
        // before `pos`
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.0.get(mid)?.base <= pos.0 {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.checked_sub(1)
    }

    pub fn len(&self) -> usize {
        self.0.len.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Index<usize> for Files {
    type Output = FileInfo;
    fn index(&self, i: usize) -> &FileInfo {
        self.get(i).expect("file id out of range")
    }
}

/// Lock-free `Sym -> Word` table for the string object of a symbol's name
/// (`Evaluator::sym_string`), shared by every fiber. A per-evaluator
/// `Vec` cost each new fiber a copy or a re-zeroing of one word per
/// symbol (~1 MB with nixpkgs loaded). Entries are written at most a few
/// times: two fibers racing on one symbol both store a valid string, and
/// either one serves.
#[derive(Clone)]
pub struct SymWords(Arc<SymWordsInner>);

struct SymWordsInner(*mut AtomicU64);

// SAFETY: the table holds atomics only; the mapping lives as long as this.
unsafe impl Sync for SymWordsInner {}
unsafe impl Send for SymWordsInner {}

impl Drop for SymWordsInner {
    fn drop(&mut self) {
        interner::unmap_per_sym(self.0);
    }
}

impl Default for SymWords {
    fn default() -> Self {
        Self::new()
    }
}

impl SymWords {
    pub fn new() -> SymWords {
        // zero is `Word::EMPTY`
        SymWords(Arc::new(SymWordsInner(interner::per_sym())))
    }

    #[inline]
    fn slot(&self, s: Sym) -> &AtomicU64 {
        assert!((s.0 as usize) < super::interner::MAX_SYMS);
        // SAFETY: in bounds of the mapping.
        unsafe { &*self.0.0.add(s.0 as usize) }
    }

    /// `Word::EMPTY` when no string was stored yet.
    #[inline]
    pub fn get(&self, s: Sym) -> Word {
        // SAFETY: the slot holds EMPTY or a word `set` stored.
        unsafe { Word::from_bits(self.slot(s).load(Ordering::Acquire)) }
    }

    #[inline]
    pub fn set(&self, s: Sym, w: Word) {
        self.slot(s).store(w.bits(), Ordering::Release);
    }
}

/// Run-wide evaluation counters. Every fiber counts into plain fields on
/// its own evaluator, which keeps the hot path free of atomics, and adds
/// them here when it finishes a task: the derivations always, the rest
/// only with `IETS_STATS`. A stats line reads the sum, so what a helper
/// fiber did is reported too (docs/reference/settings.md).
#[derive(Default)]
pub struct Totals {
    thunks: AtomicU64,
    calls: AtomicU64,
    derivations: AtomicU64,
    store_adds: AtomicU64,
    compile_ns: AtomicU64,
    arena_bytes: AtomicU64,
    arena_mapped: AtomicU64,
    kind_counts: Kinds,
    kind_bytes: Kinds,
}

/// One counter per object kind. Only a stats run folds anything into these,
/// so a run without `IETS_STATS` never touches them.
pub struct Kinds([AtomicU64; NSTATS]);

impl Default for Kinds {
    fn default() -> Kinds {
        Kinds(array::from_fn(|_| AtomicU64::new(0)))
    }
}

/// Counters of one fiber, or of a whole run.
#[derive(Default, Clone, Copy)]
pub struct Counts {
    pub thunks: u64,
    pub calls: u64,
    pub derivations: u64,
    /// Source trees and `toFile` texts turned into a store path: the
    /// `addToStore` and `addTextToStore` calls Nix would make. A `.drv` is
    /// `derivations`; a fetched input is already in the store and counts in
    /// neither.
    pub store_adds: u64,
    pub compile: Duration,
}

/// What arenas hold: one arena's unfolded delta, or every arena of a run.
/// Each worker allocates from its own arena, so only the sum is the run's
/// memory; one arena is a quarter of it at the default worker count.
#[derive(Default, Clone, Copy)]
pub struct ArenaUse {
    pub bytes: u64,
    pub mapped: u64,
    pub counts: [u64; NSTATS],
    pub kind_bytes: [u64; NSTATS],
}

impl Totals {
    pub fn add(&self, c: Counts) {
        self.thunks.fetch_add(c.thunks, Ordering::Relaxed);
        self.calls.fetch_add(c.calls, Ordering::Relaxed);
        self.derivations.fetch_add(c.derivations, Ordering::Relaxed);
        self.store_adds.fetch_add(c.store_adds, Ordering::Relaxed);
        self.compile_ns
            .fetch_add(c.compile.as_nanos() as u64, Ordering::Relaxed);
    }

    /// The one count a run without stats reports (`--timings`).
    pub fn add_derivations(&self, n: u64) {
        self.derivations.fetch_add(n, Ordering::Relaxed);
    }

    pub fn get(&self) -> Counts {
        Counts {
            thunks: self.thunks.load(Ordering::Relaxed),
            calls: self.calls.load(Ordering::Relaxed),
            derivations: self.derivations.load(Ordering::Relaxed),
            store_adds: self.store_adds.load(Ordering::Relaxed),
            compile: Duration::from_nanos(self.compile_ns.load(Ordering::Relaxed)),
        }
    }

    /// A zero add is skipped: these lines are shared between workers, and
    /// most kinds see nothing in any one task.
    pub fn add_arena(&self, u: &ArenaUse) {
        if u.bytes != 0 {
            self.arena_bytes.fetch_add(u.bytes, Ordering::Relaxed);
        }
        if u.mapped != 0 {
            self.arena_mapped.fetch_add(u.mapped, Ordering::Relaxed);
        }
        for i in 0..NSTATS {
            if u.counts[i] != 0 {
                self.kind_counts.0[i].fetch_add(u.counts[i], Ordering::Relaxed);
                self.kind_bytes.0[i].fetch_add(u.kind_bytes[i], Ordering::Relaxed);
            }
        }
    }

    pub fn arena(&self) -> ArenaUse {
        ArenaUse {
            bytes: self.arena_bytes.load(Ordering::Relaxed),
            mapped: self.arena_mapped.load(Ordering::Relaxed),
            counts: array::from_fn(|i| self.kind_counts.0[i].load(Ordering::Relaxed)),
            kind_bytes: array::from_fn(|i| self.kind_bytes.0[i].load(Ordering::Relaxed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_span_includes_eof() {
        assert_eq!(source_span(0), 1);
        assert_eq!(source_span(u32::MAX as usize - 1), u32::MAX);
    }

    #[rstest::rstest]
    #[case(u32::MAX as usize)]
    #[case((u32::MAX as usize).saturating_add(1))]
    #[should_panic(expected = "sources exceed 4 GiB")]
    fn oversized_source_is_rejected(#[case] len: usize) {
        source_span(len);
    }
}
