//! Shared symbol interner: sharded read-write locked hash maps for
//! lookup, a lock-free id -> name table for `name`. Cloning shares the
//! table.

use hashbrown::{HashTable, hash_table::Entry};
use std::hash::{Hash, Hasher};
use std::process;
use std::ptr;
use std::str::from_utf8;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::runtime::heap::Heap;
use crate::session::Session;
use crate::syntax::symbol::{FileSymbols, FxHasher, Sym};
use crate::sys::vm;
use std::mem;

const SHARDS: usize = 64;

type SharedTable = HashTable<(&'static [u8], Sym)>;

/// The shared table hashes the length before the bytes, independently of
/// the shard hash. Mix its high bits down for the bucket index.
#[inline]
fn table_hash(name: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    name.hash(&mut h);
    let h = h.finish().wrapping_mul(0x9e3779b97f4a7c15);
    h ^ (h >> 32)
}

/// Symbols one run may hold. The id table is one `MAP_NORESERVE` mapping
/// of `MAX_SYMS` words, so a larger cap costs address space and nothing
/// else until the names exist. `Sym` is a `u32`, which is the real bound.
#[cfg(target_pointer_width = "64")]
pub const MAX_SYMS: usize = 1 << 30;
#[cfg(target_pointer_width = "32")]
pub const MAX_SYMS: usize = 1 << 22;

/// The bit that marks a helper's id. Equality and `deepSeq` visit names in
/// the order the demand path interned them; a helper's new name sorts last
/// until the demand path publishes it with a rank. Helper ids fill the
/// per-symbol tables from the top (`PROVISIONAL | k` in slot
/// `MAX_SYMS - 1 - k`), so a run without helpers has every slot.
pub(crate) const PROVISIONAL: u32 = 1 << 30;

// Demand ids stay below the mark, and helper ids below bit 31, which
// `profile` keeps for itself.
const _: () = assert!(MAX_SYMS <= PROVISIONAL as usize);

/// The slot of `s` in a per-symbol table.
#[inline]
pub(crate) fn sym_slot(s: Sym) -> usize {
    // all ones for a helper's id, which turns `k` into `MAX_SYMS - 1 - k`
    let flip = ((s.0 >> PROVISIONAL.trailing_zeros()) as usize).wrapping_neg();
    (s.0 as usize ^ flip) & (MAX_SYMS - 1)
}

/// `k` of a helper's `k`th id, below `MAX_SYMS`.
#[inline]
fn rank_slot(s: Sym) -> usize {
    s.0 as usize & (MAX_SYMS - 1)
}

/// Hash for the shard and for the per-handle cache, which read the high
/// bits FxHash fills well. No mix here: it would run on every intern, and
/// only the shared table needs the low bits.
#[inline]
fn hash_bytes(b: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    h.write(b);
    h.finish()
}

struct Inner {
    shards: Vec<RwLock<SharedTable>>,
    /// `names[sym_slot(id)]` points at a name in `heap`. Written once,
    /// before the id is published through a shard.
    names: *mut AtomicPtr<&'static [u8]>,
    /// `prefixes[sym_slot(id)]`: [`prefix`] of the name, stored with it, so
    /// sorting by name compares integers in one dense table.
    prefixes: *mut AtomicU64,
    /// `ranks[k]` of the `k`th provisional id once published, else 0, so
    /// it fills from the start. The first provisional id maps it: a run
    /// without helpers maps none.
    ranks: OnceLock<Ranks>,
    /// Ids handed out: the demand path's in the low half, helpers' in the
    /// high half. One word, so the two never take the same slot.
    ids: AtomicU64,
    /// Provisional ids ranked so far. Each increment ranks one that had no
    /// rank, under the lock whoever calls, so it stays below `MAX_SYMS`.
    published: Mutex<u32>,
    /// The session memory the names live in: a `Sym`'s name outlives this
    /// table and lives as long as the session's values.
    heap: Arc<Heap>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        unmap_per_sym(self.names);
        unmap_per_sym(self.prefixes);
        if let Some(r) = self.ranks.get() {
            unmap_per_sym(r.0);
        }
    }
}

struct Ranks(*mut AtomicU64);

// SAFETY: a table of atomics, unmapped by `Inner`'s drop.
unsafe impl Sync for Ranks {}
unsafe impl Send for Ranks {}

// SAFETY: the name table is append-only; each entry is written once with
// Release before its id escapes and read with Acquire.
unsafe impl Sync for Inner {}
unsafe impl Send for Inner {}

/// Per-handle direct-mapped lookup cache in front of the shared table:
/// a hit costs one hash and one compare, no lock.
const CACHE: usize = 4096;

/// A handle's lookup cache. A fiber's evaluator has none while it is
/// switched out: its worker's cache is swapped in with the arena. A
/// cache of 128 KiB per fiber was 100 MB at eight workers, zeroed as fibers
/// were made and freed at exit.
pub type Cache = Box<[CacheEntry]>;

#[derive(Clone, Copy)]
pub struct CacheEntry {
    hash: u64,
    name: &'static [u8],
    sym: Sym,
}

pub struct Interner {
    shared: Arc<Inner>,
    cache: Box<[CacheEntry]>,
    /// Per handle while compiling a cacheable file. A name already present
    /// in this process may be new in a process that loads the entry.
    pub(crate) file_symbols: Option<Box<FileSymbols>>,
    /// Set on a helper fiber's handle: a new name gets a provisional id.
    pub(crate) helper: bool,
    /// The provisional names this helper used that the demand path has not
    /// published yet, in order, for `parallel::force` to park.
    pub(crate) fresh: Vec<Sym>,
}

/// A clone has a cache of its own, unless the handle it clones has none.
impl Clone for Interner {
    fn clone(&self) -> Interner {
        Interner {
            shared: self.shared.clone(),
            cache: if self.cache.is_empty() {
                Box::new([])
            } else {
                empty_cache()
            },
            file_symbols: None,
            helper: false,
            fresh: Vec::new(),
        }
    }
}

/// A cache with nothing in it, for a worker to lend its fibers.
pub fn empty_cache() -> Cache {
    // The empty name hashes to 0, so a sentinel with hash 0 would answer
    // `intern(b"")`; hash 1 with an empty name matches no lookup.
    vec![
        CacheEntry {
            hash: 1,
            name: &[],
            sym: Sym(u32::MAX),
        };
        CACHE
    ]
    .into_boxed_slice()
}

impl Default for Interner {
    fn default() -> Self {
        Self::new()
    }
}

/// The mapping of [`per_sym`].
pub(super) fn unmap_per_sym<T>(p: *mut T) {
    // SAFETY: the owner's last handle is gone, so nothing reads the table.
    unsafe { vm::unmap(p.cast(), MAX_SYMS * size_of::<T>()) };
}

/// The first 8 bytes of `name`, big-endian and zero-padded: two names in
/// byte order have prefixes in the same order or equal ones.
fn prefix(name: &[u8]) -> u64 {
    let mut p = [0u8; 8];
    let n = name.len().min(8);
    p[..n].copy_from_slice(&name[..n]);
    u64::from_be_bytes(p)
}

/// `MAX_SYMS` zeroed `T`s, paged in on demand, unmapped by the owner's drop.
pub(super) fn per_sym<T>() -> *mut T {
    vm::map(MAX_SYMS * size_of::<T>(), true)
        .expect("per-symbol table: mmap failed")
        .cast()
}

impl Interner {
    /// An interner whose names live in the session this thread entered.
    pub fn new() -> Interner {
        Interner::in_heap(Session::current().heap.clone())
    }

    pub fn in_heap(heap: Arc<Heap>) -> Interner {
        let names = per_sym();
        Interner {
            shared: Arc::new(Inner {
                shards: (0..SHARDS).map(|_| RwLock::new(HashTable::new())).collect(),
                names,
                prefixes: per_sym(),
                ranks: OnceLock::new(),
                ids: AtomicU64::new(0),
                published: Mutex::new(0),
                heap,
            }),
            cache: empty_cache(),
            file_symbols: None,
            helper: false,
            fresh: Vec::new(),
        }
    }

    /// Gives up this handle's cache before this fiber and its clones borrow
    /// their worker's.
    pub(crate) fn drop_cache(&mut self) {
        self.cache = Box::new([]);
    }

    /// Trades caches with a worker on a fiber switch.
    #[inline]
    pub(crate) fn swap_cache(&mut self, other: &mut Cache) {
        mem::swap(&mut self.cache, other);
    }

    #[inline]
    fn shard(&self, hash: u64) -> &RwLock<SharedTable> {
        &self.shared.shards[(hash >> 58) as usize % SHARDS]
    }

    pub fn intern(&mut self, name: &[u8]) -> Sym {
        let sym = self.intern_cached(name);
        let sym = self.meet(sym);
        if let Some(file) = &mut self.file_symbols {
            file.insert(sym);
        }
        sym
    }

    fn intern_cached(&mut self, name: &[u8]) -> Sym {
        let hash = hash_bytes(name);
        let slot = (hash as usize) & (CACHE - 1);
        let e = &self.cache[slot];
        if e.hash == hash && e.name == name {
            return e.sym;
        }
        let (leaked, sym) = self.intern_shared(name, hash);
        self.cache[slot] = CacheEntry {
            hash,
            name: leaked,
            sym,
        };
        sym
    }

    fn intern_shared(&self, name: &[u8], hash: u64) -> (&'static [u8], Sym) {
        let shard = self.shard(hash);
        let bucket = table_hash(name);
        if let Some(&pair) = shard.read().unwrap().find(bucket, |&(k, _)| k == name) {
            return pair;
        }
        if self.helper {
            // mapped outside the lock, and before the id escapes, so `rank`
            // finds the table
            self.ranks();
        }
        let mut w = shard.write().unwrap();
        let slot = match w.entry(bucket, |&(k, _)| k == name, |&(k, _)| table_hash(k)) {
            Entry::Occupied(slot) => return *slot.get(),
            Entry::Vacant(slot) => slot,
        };
        let entry = self.shared.heap.alloc_name(name);
        let leaked = *entry;
        let one = if self.helper { 1 << 32 } else { 1 };
        let ids = self.shared.ids.fetch_add(one, Ordering::Relaxed) + one;
        let (demand, helpers) = (ids & u32::MAX as u64, ids >> 32);
        // the last helper id stays below `!(1 << 31)`, `profile`'s anonymous
        // lambda
        if demand + helpers > MAX_SYMS as u64 || helpers >= MAX_SYMS as u64 {
            // no way back from here: the id is already handed out, and the
            // caller's signature cannot fail
            errln!("error: too many symbols (more than {MAX_SYMS})");
            process::exit(1);
        }
        let id = if self.helper {
            PROVISIONAL | (helpers - 1) as u32
        } else {
            (demand - 1) as u32
        };
        let i = sym_slot(Sym(id));
        // SAFETY: `sym_slot` indexes the mappings, and the counts above keep the
        // demand path's slots and the helpers' apart. The prefix is stored
        // first, so the release of the name publishes it too.
        unsafe {
            (*self.shared.prefixes.add(i)).store(prefix(name), Ordering::Relaxed);
            (*self.shared.names.add(i)).store(ptr::from_ref(entry).cast_mut(), Ordering::Release);
        }
        slot.insert((leaked, Sym(id)));
        (leaked, Sym(id))
    }

    /// Every symbol a handle hands out passes here, from the table or from
    /// a cache outside it, such as a string's cached symbol.
    #[inline]
    pub(crate) fn meet(&mut self, sym: Sym) -> Sym {
        if sym.0 >= PROVISIONAL {
            self.provisional(sym);
        }
        sym
    }

    /// The demand path publishes a provisional name where it meets it; a
    /// helper notes it for the thunk it is forcing.
    #[cold]
    fn provisional(&mut self, sym: Sym) {
        if self.rank(sym).is_some() {
            return;
        }
        if !self.helper {
            self.publish(sym);
        } else if self.fresh.last() != Some(&sym) {
            self.fresh.push(sym);
        }
    }

    /// Where `s` sorts among the names the demand path has met: a
    /// demand-path id by itself, a provisional one after the ids that existed
    /// when it was published. `None` for a name only helpers have used.
    #[inline]
    pub fn rank(&self, s: Sym) -> Option<u64> {
        if s.0 < PROVISIONAL {
            return Some((s.0 as u64 + 1) << 32);
        }
        // a provisional id exists only once its interner mapped the table
        let ranks = self.shared.ranks.get()?;
        // SAFETY: `rank_slot` indexes the mapping.
        let r = unsafe { (*ranks.0.add(rank_slot(s))).load(Ordering::Acquire) };
        (r != 0).then_some(r)
    }

    /// The sort key of every order the demand path observes. A name only a
    /// helper has interned sorts last, after every ranked one, as a name a
    /// sequential run has not met yet would get the next id.
    pub(crate) fn order_key(&self, s: Sym) -> u64 {
        self.rank(s).unwrap_or(u64::MAX)
    }

    /// Indices of `syms` by `order_key`.
    pub(crate) fn rank_order(&self, syms: impl Iterator<Item = Sym>) -> Vec<usize> {
        let ranks: Vec<u64> = syms.map(|s| self.order_key(s)).collect();
        let mut order: Vec<usize> = (0..ranks.len()).collect();
        order.sort_by_key(|&i| ranks[i]);
        order
    }

    /// Ranks provisional `s` here, unless it already has a rank. Only the
    /// demand path publishes.
    pub(crate) fn publish(&self, s: Sym) {
        if self.rank(s).is_some() {
            return;
        }
        let ranks = self.ranks();
        let mut n = self.shared.published.lock().unwrap();
        // SAFETY: as in `rank`.
        let rank = unsafe { &*ranks.add(rank_slot(s)) };
        if rank.load(Ordering::Relaxed) != 0 {
            return;
        }
        *n += 1;
        let ids = self.len() as u64;
        rank.store((ids << 32) | *n as u64, Ordering::Release);
    }

    /// The rank table, mapped on first use.
    fn ranks(&self) -> *mut AtomicU64 {
        self.shared.ranks.get_or_init(|| Ranks(per_sym())).0
    }

    /// A lookup that does not intern: a name no source mentioned has no
    /// symbol (`api::value`).
    pub fn get(&self, name: &[u8]) -> Option<Sym> {
        let hash = hash_bytes(name);
        self.shard(hash)
            .read()
            .unwrap()
            .find(table_hash(name), |&(k, _)| k == name)
            .map(|&(_, s)| s)
    }

    pub fn name(&self, s: Sym) -> &'static [u8] {
        // SAFETY: `sym_slot` indexes the mapping. Ids come from `intern`, whose
        // entry store happened before the id was published.
        unsafe {
            let p = (*self.shared.names.add(sym_slot(s))).load(Ordering::Acquire);
            assert!(!p.is_null(), "unknown symbol {}", s.0);
            *p
        }
    }

    /// The order of names by bytes, as far as their first 8 bytes decide
    /// it; on a tie, compare the names.
    #[inline]
    pub fn prefix(&self, s: Sym) -> u64 {
        // SAFETY: as in `name`; the prefix was stored before the id was
        // published.
        unsafe { (*self.shared.prefixes.add(sym_slot(s))).load(Ordering::Relaxed) }
    }

    pub fn name_str(&self, s: Sym) -> &'static str {
        from_utf8(self.name(s)).unwrap_or("<non-utf8>")
    }

    /// The demand path's ids, which are `0..len`.
    pub fn len(&self) -> usize {
        (self.shared.ids.load(Ordering::Relaxed) & u32::MAX as u64) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::thread;

    /// A prefix never contradicts byte order: ordering by prefix, then by
    /// name on a tie, is ordering by name.
    #[test]
    fn prefix_order_agrees_with_byte_order() {
        let mut i = Interner::new();
        let names: [&[u8]; 10] = [
            b"",
            b"a",
            b"a\0",
            b"a\0b",
            b"ab",
            b"abcdefgh",
            b"abcdefghi",
            b"abcdefgg",
            b"\xff",
            b"B",
        ];
        let syms: Vec<Sym> = names.iter().map(|n| i.intern(n)).collect();
        for (&x, &a) in names.iter().zip(&syms) {
            for (&y, &b) in names.iter().zip(&syms) {
                let by_prefix = i.prefix(a).cmp(&i.prefix(b)).then_with(|| x.cmp(y));
                assert_eq!(by_prefix, x.cmp(y), "{x:?} vs {y:?}");
            }
        }
    }

    #[test]
    fn intern_is_stable_and_shared() {
        let mut i = Interner::new();
        let a = i.intern(b"foo");
        let b = i.intern(b"bar");
        assert_ne!(a, b);
        assert_eq!(i.intern(b"foo"), a);
        assert_eq!(i.name(a), b"foo");
        assert_eq!(i.get(b"bar"), Some(b));
        assert_eq!(i.get(b"baz"), None);
        let mut j = i.clone();
        let c = j.intern(b"baz");
        assert_eq!(i.get(b"baz"), Some(c));
        assert_eq!(i.len(), 3);
    }

    #[test]
    fn empty_name_misses_the_cache_sentinel() {
        let mut i = Interner::new();
        let e = i.intern(b"");
        assert_eq!(i.name(e), b"");
        assert_eq!(i.intern(b""), e);
        assert_eq!(i.len(), 1);
    }

    /// Helpers take slots from the top, so the demand path keeps the whole
    /// table: its ids run on past half of it, and up to the helpers' last.
    #[test]
    fn helper_ids_leave_the_demand_path_every_slot() {
        let mut i = Interner::new();
        i.helper = true;
        let h = i.intern(b"h");
        assert_eq!(h, Sym(PROVISIONAL));
        assert_eq!(sym_slot(h), MAX_SYMS - 1);
        i.helper = false;
        let half = MAX_SYMS as u64 / 2;
        i.shared.ids.fetch_add(half, Ordering::Relaxed);
        let a = i.intern(b"a");
        assert_eq!(a, Sym(half as u32));
        assert_eq!(i.rank(a), Some((half + 1) << 32));
        i.shared
            .ids
            .fetch_add(MAX_SYMS as u64 - half - 3, Ordering::Relaxed);
        let z = i.intern(b"z");
        assert_eq!(sym_slot(z), MAX_SYMS - 2);
        assert_eq!(
            (i.name(h), i.name(a), i.name(z)),
            (&b"h"[..], &b"a"[..], &b"z"[..])
        );
        assert_eq!(i.len(), MAX_SYMS - 1);
    }

    /// Only a helper's name maps the rank table.
    #[test]
    fn the_rank_table_waits_for_a_helper_name() {
        let mut i = Interner::new();
        i.intern(b"a");
        assert!(i.shared.ranks.get().is_none());
        i.helper = true;
        let h = i.intern(b"h");
        assert!(i.shared.ranks.get().is_some());
        assert_eq!(i.rank(h), None);
    }

    /// Publishing a ranked name again neither counts nor moves its rank, so
    /// the count stays below the number of names.
    #[test]
    fn publishing_a_ranked_name_again_counts_nothing() {
        let mut i = Interner::new();
        i.helper = true;
        let a = i.intern(b"a");
        let b = i.intern(b"b");
        i.helper = false;
        i.publish(a);
        let rank = i.rank(a);
        for _ in 0..3 {
            i.publish(a);
        }
        assert_eq!(*i.shared.published.lock().unwrap(), 1);
        i.publish(b);
        assert_eq!(*i.shared.published.lock().unwrap(), 2);
        assert_eq!(i.rank(a), rank);
        assert!(i.rank(a) < i.rank(b));
    }

    #[test]
    fn concurrent_intern_agrees() {
        let i = Interner::new();
        let hs: Vec<_> = (0..8)
            .map(|t| {
                let mut i = i.clone();
                thread::spawn(move || {
                    let mut v = Vec::new();
                    for k in 0..5000u32 {
                        let name = format!("sym{}", (k * 7 + t) % 3000);
                        v.push((name.clone(), i.intern(name.as_bytes())));
                    }
                    v
                })
            })
            .collect();
        for h in hs {
            for (name, s) in h.join().unwrap() {
                assert_eq!(i.name(s), name.as_bytes());
                assert_eq!(i.get(name.as_bytes()), Some(s));
            }
        }
        assert_eq!(i.len(), 3000);
    }
}
