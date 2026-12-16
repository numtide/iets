//! Heap objects. Every object starts with a one-byte `Kind` so a `Word` with
//! the pointer tag can be classified with one load. Variable-length objects
//! (lists, attrs, envs) keep their elements inline after a fixed header.

use super::arena::{Arena, Interned, Stat, StrEntry};
#[cfg(feature = "stats2")]
use super::census;
use super::word::{
    Cell, FORCED_BITS, Obj, TAG_IMM, TAG_INT, TAG_LAMBDA, TAG_THUNK, TAG_THUNK_APP, TAG_THUNK_APP2,
    TAG_THUNK_MAP, Word,
};
use crate::compile::ir::{Ir, LambdaIr};
use crate::eval::{self, Evaluator, Pos};
use crate::store::path::strip_store_dir;
use crate::syntax::symbol::{self, Sym};
#[cfg(feature = "stats2")]
use std::sync::atomic::{AtomicPtr, AtomicU8};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::{ptr, slice};

/// Most contents the `strings` table records: the capacity of 2^20 buckets,
/// about 34 MiB. A NixOS eval records about 240,000.
const STRINGS_CAP: usize = (1 << 20) / 8 * 7;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Int = 1,
    Float,
    String,
    Path,
    List,
    Attrs,
    Lambda,
    PrimOp,
    PrimOpApp,
    AttrsUnion,
    Thunk,
    ThunkApp,
    ThunkApp2,
    ThunkMap,
}

/// Type of a forced value, as Nix sees it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ValueType {
    Int,
    Float,
    Bool,
    Null,
    String,
    Path,
    List,
    Attrs,
    Function,
}

impl ValueType {
    pub(crate) fn name(self) -> &'static str {
        match self {
            ValueType::Int => "an integer",
            ValueType::Float => "a float",
            ValueType::Bool => "a Boolean",
            ValueType::Null => "null",
            ValueType::String => "a string",
            ValueType::Path => "a path",
            ValueType::List => "a list",
            ValueType::Attrs => "a set",
            ValueType::Function => "a function",
        }
    }

    pub(crate) fn type_of(self) -> &'static str {
        match self {
            ValueType::Int => "int",
            ValueType::Float => "float",
            ValueType::Bool => "bool",
            ValueType::Null => "null",
            ValueType::String => "string",
            ValueType::Path => "path",
            ValueType::List => "list",
            ValueType::Attrs => "set",
            ValueType::Function => "lambda",
        }
    }
}

#[repr(C)]
pub struct IntObj {
    pub kind: Kind,
    pub val: i64,
}

#[repr(C)]
pub struct FloatObj {
    pub kind: Kind,
    pub val: f64,
}

/// String context element. Ordered so contexts can be kept as sorted,
/// deduplicated slices and merged linearly.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum Ctx {
    /// A store path referenced as-is.
    Opaque(&'static [u8]),
    /// `=drv`: the whole derivation closure.
    DrvDeep(&'static [u8]),
    /// `!out!drv`: one output of a derivation. `drv` is the derivation that
    /// output comes from, written as value/context.cc writes it: the `.drv`
    /// path, or one `<output>!` per layer of dynamic derivation above it, so
    /// `out!/nix/store/x.drv` is the output of the derivation that is the
    /// `out` of `x.drv`. `split_built` takes it apart.
    Built {
        drv: &'static [u8],
        output: &'static [u8],
    },
    /// A mark Nix does not have. Invisible to `getContext` and
    /// `hasContext`, never in an ATerm; the lints on derivation attributes
    /// read it. Last so the store elements sort first.
    Impure(Taint),
}

/// Takes a `Ctx::Built.drv` apart: the output names of the dynamic derivations
/// above the `.drv` at the bottom, outermost first, and that `.drv` path.
/// Mirrors the `parseRest` of value/context.cc:NixStringContextElem::parse.
/// A plain built path has no names.
pub fn split_built(drv: &[u8]) -> (Vec<&[u8]>, &[u8]) {
    let mut names = Vec::new();
    let mut rest = drv;
    while let Some(i) = memchr::memchr(b'!', rest) {
        // Only output layers use '!' as a separator. The store directory can contain it.
        if strip_store_dir(rest).is_some_and(|tail| i < rest.len() - tail.len()) {
            break;
        }
        names.push(&rest[..i]);
        rest = &rest[i + 1..];
    }
    (names, rest)
}

/// What makes a string impure.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum Taint {
    /// An absolute path outside the store that a coercion kept as text
    /// (`toString ./x`): `impure-path-in-drv`.
    Path(&'static [u8]),
    /// Metadata of a source tree, by name (`self.rev`,
    /// `inputs.nixpkgs.shortRev`): `tree-meta-in-drv`.
    Meta(&'static [u8]),
}

impl Taint {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Taint::Path(b) | Taint::Meta(b) => b,
        }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Ctx>() == 40);

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<StringObj>() == 40);

const _: () = assert!(size_of::<ListObj>() == 8);
const _: () = assert!(size_of::<AttrsObj>() == 8);
const _: () = assert!(size_of::<EnvObj>() == 8);
const _: () = assert!(size_of::<Attr>() == 16);
const _: () = assert!(size_of::<ThunkObj>() == 16);
const _: () = assert!(size_of::<ThunkAppObj>() == 16);
const _: () = assert!(size_of::<ThunkApp2Obj>() == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<MapDesc>() == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<LambdaObj>() == 16);

impl Ctx {
    /// A store reference, as Nix's context holds: not an `Impure` marker.
    #[inline]
    pub(crate) fn is_store(&self) -> bool {
        !matches!(self, Ctx::Impure(_))
    }
}

#[repr(C, align(8))]
pub struct StringObj {
    pub kind: Kind,
    /// Census only (`stats2`): set once the string was viewed.
    #[cfg(feature = "stats2")]
    pub flags: AtomicU8,
    #[cfg(not(feature = "stats2"))]
    pub flags: u8,
    /// The symbol of `bytes` plus one, 0 until first asked for
    /// (`Evaluator::force_sym`); it fills padding, the object stays 5 words.
    pub sym: AtomicU32,
    pub bytes: &'static [u8],
    pub ctx: &'static [Ctx],
}

impl StringObj {
    #[inline]
    pub(crate) fn cached_sym(&self) -> Option<Sym> {
        self.sym.load(Ordering::Relaxed).checked_sub(1).map(Sym)
    }

    /// Every worker that asks computes the same symbol for the same
    /// content, so a racing store is harmless.
    #[inline]
    pub(crate) fn cache_sym(&self, sym: Sym) {
        self.sym.store(sym.0 + 1, Ordering::Relaxed);
    }
}

#[repr(C, align(8))]
pub struct PathObj {
    pub kind: Kind,
    pub path: &'static [u8],
}

#[repr(C)]
pub struct ListObj {
    pub kind: Kind,
    /// Census only (`stats2`): set once the cells were read.
    #[cfg(feature = "stats2")]
    pub flags: AtomicU8,
    #[cfg(not(feature = "stats2"))]
    pub flags: u8,
    pub len: u32,
    // followed by `len` Cells
}

#[repr(C)]
pub struct Attr {
    pub sym: Sym,
    pub pos: Pos,
    pub cell: Cell,
}

#[repr(C)]
pub struct AttrsObj {
    /// `Kind::Attrs`: `len` entries follow. `Kind::AttrsUnion`: a
    /// `UnionTail` follows and the entries are those of `b` over `a`.
    pub kind: Kind,
    /// Producer, see `census::ORIGINS`; written by every build.
    pub origin: u8,
    /// Census only (`stats2`): selections (low 7 bits, saturating) and
    /// bit 7 once the entries were iterated.
    #[cfg(feature = "stats2")]
    pub flags: AtomicU8,
    #[cfg(not(feature = "stats2"))]
    pub flags: u8,
    /// Flat slices an iteration merges: 1 for a flat set.
    pub leaves: u8,
    /// Entry count; `u32::MAX` on a union whose count was not needed yet.
    pub len: AtomicU32,
    // followed by `len` Attrs sorted by sym, or by a `UnionTail`
}

/// `a // b` without the copy: the flat leaves of both sides, lowest
/// priority first. Lookups probe the leaves from the last; an iteration
/// merges them; `flat` caches the copy once someone needs the entries as
/// one slice.
#[repr(C, align(8))]
pub struct UnionTail {
    pub flat: Cell,
    // followed by `leaves` pointers to flat sets
}

/// Leaves a union may hold before `//` flattens its left side first:
/// bounds a lookup miss to this many probes.
pub(crate) const MAX_LEAVES: u8 = 8;
/// Left operands with fewer entries are merged flat: the copy is cheaper
/// than the union plus an extra probe.
pub(crate) const UNION_MIN: usize = 8;

/// Flat leaves a set contributes to a union: itself, its cached flat
/// copy, or its own leaves.
#[inline]
pub(crate) fn for_each_leaf(a: &'static AttrsObj, mut f: impl FnMut(&'static AttrsObj)) {
    if a.kind == Kind::Attrs {
        f(a)
    } else if let Some(flat) = a.flattened() {
        f(flat)
    } else {
        for leaf in a.leaf_sets() {
            f(leaf)
        }
    }
}

#[inline]
pub(crate) fn leaf_count(a: &'static AttrsObj) -> usize {
    if a.kind == Kind::Attrs || a.flattened().is_some() {
        1
    } else {
        a.leaves as usize
    }
}

/// Envs are reached only through `up`, lambdas and thunks, never through a
/// `Word`, so they carry no `Kind`; slot indices come from the compiler, so
/// they carry no length either. Header is one word.
#[repr(C, align(8))]
pub struct EnvObj {
    #[cfg(not(feature = "stats2"))]
    pub up: *const EnvObj,
    #[cfg(feature = "stats2")]
    pub up: AtomicPtr<EnvObj>,
    // followed by the slots
}

/// Closures are the third most common object; `TAG_LAMBDA` on the word
/// replaces the Kind byte so the object is two words.
#[repr(C, align(8))]
pub struct LambdaObj {
    pub env: &'static EnvObj,
    pub lam: &'static LambdaIr,
}

pub type PrimFn = fn(&mut Evaluator, &[Word], Pos) -> Result<Word, Box<eval::Error>>;

#[repr(C, align(8))]
pub struct PrimOpObj {
    pub kind: Kind,
    pub arity: u8,
    /// The interned `name`, for a profile frame. It sits in the padding
    /// after `arity`, so the object is the same size with it.
    pub sym: Sym,
    pub name: &'static str,
    pub f: PrimFn,
}

#[repr(C, align(8))]
pub struct PrimOpAppObj {
    pub kind: Kind,
    pub op: &'static PrimOpObj,
    pub args: &'static [Word],
}

// SAFETY: each of these is allocated only by the `mk_*`/`alloc_*` methods
// below, which align it to 8, and each starts with the `Kind` byte `view`
// reads. `Word::from_ref` is safe because of this list.
unsafe impl Obj for IntObj {}
unsafe impl Obj for FloatObj {}
unsafe impl Obj for StringObj {}
unsafe impl Obj for PathObj {}
unsafe impl Obj for ListObj {}
unsafe impl Obj for AttrsObj {}
unsafe impl Obj for PrimOpObj {}
unsafe impl Obj for PrimOpAppObj {}

/// A suspended `ir` in `env`. A force overwrites it in place. Thunk
/// objects carry no `Kind` byte: the word tag tells the layouts apart.
/// Every layout has one `state` cell and one `code` word
/// (docs/explanation/evaluation.md). `state` holds the payload while
/// unforced (never EMPTY, never a BLACKHOLE), a BLACKHOLE during the
/// force, and EMPTY after it. `code` holds the IR or the function until
/// the force, and the forced value after it.
#[repr(C)]
pub struct ThunkObj {
    /// `&Ir`, then the value.
    pub code: Cell,
    /// `&EnvObj`, BLACKHOLE, EMPTY.
    pub state: Cell,
}

/// A suspended application `func arg`, as created by `map`, `genList`, etc.
#[repr(C)]
pub struct ThunkAppObj {
    /// `func`, then the value.
    pub code: Cell,
    /// `arg`, BLACKHOLE, EMPTY.
    pub state: Cell,
}

/// A suspended two-argument application `func a b`, as created by
/// `zipAttrsWith` and by `mapAttrs` on sets too large for a map word.
#[repr(C)]
pub struct ThunkApp2Obj {
    /// `func`, then the value.
    pub code: Cell,
    pub arg1: Word,
    /// `arg2`, BLACKHOLE, EMPTY.
    pub state: Cell,
}

/// One descriptor per `mapAttrs` call. Each output entry starts as a map
/// word identifying its descriptor and index. Its separate state cell
/// holds the claim, so readers never see a BLACKHOLE in the set. For a
/// demanded function the state cell holds the result, leaving the entry's
/// identity available to aliases. Other results overwrite the map word.
#[repr(C)]
pub struct MapDesc {
    pub f: Word,
    /// Flat, same syms as `out`.
    pub src: &'static AttrsObj,
    pub out: &'static AttrsObj,
    // followed by `out.len()` state cells
}

impl MapDesc {
    #[inline]
    pub(crate) fn state(&self, i: usize) -> &'static Cell {
        debug_assert!(i < self.out.len());
        // SAFETY: `mk_map_attrs` placed one cell per entry after the header.
        unsafe { &*((self as *const MapDesc).add(1) as *const Cell).add(i) }
    }
}

impl ThunkObj {
    /// The IR, valid while `state` is not EMPTY.
    #[inline]
    pub(crate) fn ir(&self) -> &'static Ir {
        // SAFETY: `mk_thunk` stored an arena IR pointer in `code`; it is
        // overwritten only when `state` becomes EMPTY.
        unsafe { &*self.code.get().ptr::<Ir>() }
    }

    /// The env a state word holds while unforced.
    #[inline]
    pub(crate) fn env_of(state: Word) -> &'static EnvObj {
        // SAFETY: `mk_thunk` stored an arena env pointer as the state.
        unsafe { &*state.ptr::<EnvObj>() }
    }
}

impl ListObj {
    #[inline]
    pub(crate) fn cells(&self) -> &'static [Cell] {
        #[cfg(feature = "stats2")]
        self.flags.store(1, Ordering::Relaxed);
        self.cells_for_init()
    }

    /// Filling a fresh list does not count as reading its elements.
    #[inline]
    pub(crate) fn cells_for_init(&self) -> &'static [Cell] {
        // SAFETY: the allocator placed `len` cells directly after the header.
        unsafe {
            let p = (self as *const ListObj).add(1) as *const Cell;
            slice::from_raw_parts(p, self.len as usize)
        }
    }
}

impl AttrsObj {
    fn flat_bytes(entries: usize) -> usize {
        size_of::<Self>() + entries * size_of::<Attr>()
    }

    fn union_bytes(leaves: usize) -> usize {
        size_of::<Self>() + size_of::<UnionTail>() + leaves * size_of::<&Self>()
    }

    /// Initialized header and payload bytes, excluding a union's unused allocation tail.
    #[cfg(feature = "stats2")]
    pub(crate) fn initialized_bytes(&self) -> usize {
        if self.is_union() {
            Self::union_bytes(self.leaves as usize)
        } else {
            Self::flat_bytes(self.len_raw() as usize)
        }
    }

    /// The entries as one sorted slice. A union must have been flattened
    /// (`Arena::flat`) by the caller; iteration without a copy is `iter()`.
    #[inline]
    pub(crate) fn attrs(&self) -> &'static [Attr] {
        #[cfg(feature = "stats2")]
        self.flags.fetch_or(0x80, Ordering::Relaxed);
        self.attrs_raw()
    }

    #[inline]
    pub(crate) fn attrs_raw(&self) -> &'static [Attr] {
        if self.kind == Kind::AttrsUnion {
            return self
                .flattened()
                .expect("attrs() on a union: flatten first")
                .attrs_raw();
        }
        // SAFETY: the allocator placed `len` attrs directly after the header.
        unsafe {
            let p = (self as *const AttrsObj).add(1) as *const Attr;
            slice::from_raw_parts(p, self.len_raw() as usize)
        }
    }

    #[inline]
    fn len_raw(&self) -> u32 {
        self.len.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn is_union(&self) -> bool {
        self.kind == Kind::AttrsUnion
    }

    /// The `UnionTail` of a union.
    #[inline]
    pub(crate) fn union(&self) -> &'static UnionTail {
        debug_assert!(self.is_union());
        // SAFETY: `alloc_union` placed the tail directly after the header.
        unsafe { &*((self as *const AttrsObj).add(1) as *const UnionTail) }
    }

    /// The flat sets a union merges, lowest priority first.
    #[inline]
    pub(crate) fn leaf_sets(&self) -> &'static [&'static AttrsObj] {
        debug_assert!(self.is_union());
        // SAFETY: `alloc_union` placed `leaves` pointers after the tail.
        unsafe {
            let p = (self.union() as *const UnionTail).add(1) as *const &'static AttrsObj;
            slice::from_raw_parts(p, self.leaves as usize)
        }
    }

    /// The cached flat copy of a union, once made.
    #[inline]
    pub(crate) fn flattened(&self) -> Option<&'static AttrsObj> {
        let w = self.union().flat.get();
        if w == Word::EMPTY {
            return None;
        }
        // SAFETY: `flat` holds a pointer to a flat arena set or EMPTY.
        Some(unsafe { &*w.ptr::<AttrsObj>() })
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        let n = self.len_raw();
        if n != u32::MAX {
            return n as usize;
        }
        let n = self.iter().count();
        self.len.store(n as u32, Ordering::Relaxed);
        n
    }

    /// A lower and an upper bound of `len`. Unlike `len`, it does not
    /// iterate a union: a union has at least as many attributes as its
    /// largest leaf and at most as many as all its leaves together.
    #[inline]
    pub(crate) fn len_bounds(&self) -> (usize, usize) {
        let n = self.len_raw();
        if n != u32::MAX {
            return (n as usize, n as usize);
        }
        if let Some(flat) = self.flattened() {
            return flat.len_bounds();
        }
        let leaves = self.leaf_sets().iter().map(|l| l.len_raw() as usize);
        leaves.fold((0, 0), |(lo, hi), n| (lo.max(n), hi + n))
    }

    /// `len` for the census, which must not count as a use.
    #[cfg(feature = "stats2")]
    pub(crate) fn len_unmarked(&self) -> usize {
        let n = self.len_raw();
        if n != u32::MAX {
            return n as usize;
        }
        let n = self.iter_raw().count();
        self.len.store(n as u32, Ordering::Relaxed);
        n
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        // a union never holds two empty sides
        self.kind == Kind::Attrs && self.len_raw() == 0
    }

    /// Binary search over symbol ids; linear for small sets. On a union
    /// the leaves are probed from the last (the right side of the last
    /// `//`) without a copy.
    #[inline]
    pub(crate) fn get(&self, sym: Sym) -> Option<&'static Attr> {
        #[cfg(feature = "stats2")]
        let _ = self
            .flags
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |f| {
                Some(if f & 0x7f < 0x7f { f + 1 } else { f })
            });
        if self.kind == Kind::Attrs {
            #[cfg(feature = "stats2")]
            census::note_get(0, 0);
            return self.get_flat(sym);
        }
        if let Some(flat) = self.flattened() {
            #[cfg(feature = "stats2")]
            census::note_get(1, 0);
            return flat.get_flat(sym);
        }
        let mut leaves = self.leaf_sets().iter().rev();
        #[cfg(feature = "stats2")]
        let count = leaves.len();
        let hit = leaves.find_map(|leaf| leaf.get_flat(sym));
        #[cfg(feature = "stats2")]
        census::note_get(
            if hit.is_some() { 2 } else { 4 },
            (count - leaves.len()) as u64,
        );
        hit
    }

    #[inline]
    fn get_flat(&self, sym: Sym) -> Option<&'static Attr> {
        let attrs = self.attrs_raw();
        if attrs.len() <= 8 {
            attrs.iter().find(|a| a.sym == sym)
        } else {
            attrs
                .binary_search_by(|a| a.sym.cmp(&sym))
                .ok()
                .map(|i| &attrs[i])
        }
    }

    /// The entries in sym order, merging a union's leaves on the fly.
    #[inline]
    pub(crate) fn iter(&self) -> AttrIter {
        #[cfg(feature = "stats2")]
        self.flags.fetch_or(0x80, Ordering::Relaxed);
        self.iter_raw()
    }

    /// `iter` without the census mark, for the merge of a `//` and the census itself.
    #[inline]
    pub(crate) fn iter_raw(&self) -> AttrIter {
        let mut it = AttrIter {
            leaves: [&[]; MAX_LEAVES as usize],
            keys: [u64::MAX; SENTINEL + 1],
            tree: [0; MAX_LEAVES as usize],
            n: 1,
        };
        if self.kind == Kind::Attrs {
            it.leaves[0] = self.attrs_raw();
        } else if let Some(flat) = self.flattened() {
            it.leaves[0] = flat.attrs_raw();
        } else {
            let sets = self.leaf_sets();
            for (i, s) in sets.iter().enumerate() {
                it.leaves[i] = s.attrs_raw();
            }
            it.n = sets.len();
            it.build();
        }
        it
    }
}

/// The extra key slot used while the tree is built.
const SENTINEL: usize = MAX_LEAVES as usize;

/// Merging iterator over the flat leaves of a set, lowest priority first; on
/// equal syms the last leaf wins (`b` over `a`). More than one leaf runs a loser
/// tree: `tree[0]` is the winner and `tree[i]` the loser of the match under node
/// `i`, the parent of leaf `s` being `(s + n) / 2`, so an advance costs one root
/// path instead of a rescan of every head. Leaf `i` keys as
/// `(sym + 1) << 3 | (7 - i)`, which puts the last leaf first on equal syms. Key
/// 0 is the sentinel and `u64::MAX` an exhausted leaf, so neither ties with a head.
pub struct AttrIter {
    leaves: [&'static [Attr]; MAX_LEAVES as usize],
    keys: [u64; SENTINEL + 1],
    tree: [u8; MAX_LEAVES as usize],
    n: usize,
}

impl AttrIter {
    #[inline]
    fn set_key(&mut self, i: usize) {
        self.keys[i] = match self.leaves[i].first() {
            Some(a) => ((a.sym.0 as u64 + 1) << 3) | (MAX_LEAVES as u64 - 1 - i as u64),
            None => u64::MAX,
        };
    }

    /// Replays leaf `s` from its parent to the root, restoring the loser at
    /// every node on the way and leaving the winner in `tree[0]`.
    #[inline]
    fn adjust(&mut self, s: usize) {
        let mut s = s;
        let mut t = (s + self.n) / 2;
        while t > 0 {
            let o = self.tree[t] as usize;
            if self.keys[s] > self.keys[o] {
                self.tree[t] = s as u8;
                s = o;
            }
            t /= 2;
        }
        self.tree[0] = s as u8;
    }

    /// Every match starts against the sentinel, which is the smallest key
    /// while the tree fills so that each real leaf is pushed into the tree
    /// and the sentinel is displaced out of `tree[0]` by the last replay.
    fn build(&mut self) {
        self.tree = [SENTINEL as u8; MAX_LEAVES as usize];
        self.keys[SENTINEL] = 0;
        for i in 0..self.n {
            self.set_key(i);
        }
        for s in (0..self.n).rev() {
            self.adjust(s);
        }
    }
}

impl Iterator for AttrIter {
    type Item = &'static Attr;

    #[inline]
    fn next(&mut self) -> Option<&'static Attr> {
        if self.n == 1 {
            let (first, rest) = self.leaves[0].split_first()?;
            self.leaves[0] = rest;
            return Some(first);
        }
        let w = self.tree[0] as usize;
        let (item, rest) = self.leaves[w].split_first()?;
        self.leaves[w] = rest;
        self.set_key(w);
        self.adjust(w);
        let sym = (item.sym.0 as u64 + 1) << 3;
        loop {
            let v = self.tree[0] as usize;
            let leaf = &mut self.leaves[v];
            if self.keys[v] & !7 != sym {
                break;
            }
            *leaf = &leaf[1..];
            self.set_key(v);
            self.adjust(v);
        }
        Some(item)
    }
}

impl EnvObj {
    /// The slot of a lexical local, if the environment chain reaches its binder.
    #[inline]
    pub(crate) fn try_local_slot(&self, depth: u32, idx: u32) -> Option<&Cell> {
        let mut env = self;
        for _ in 0..depth {
            env = env.up()?;
        }
        env.mark_read();
        Some(env.slot(idx as usize))
    }

    #[inline]
    pub(crate) fn local_slot(&self, depth: u32, idx: u32) -> &Cell {
        self.try_local_slot(depth, idx)
            .expect("compile-time depth is valid")
    }

    /// Slot `i`. The compiler resolved `i` against this env's binder, so it
    /// is in range by construction.
    #[inline]
    pub(crate) fn slot(&self, i: usize) -> &'static Cell {
        // SAFETY: `alloc_env` placed the slots directly after the header and
        // every index the evaluator uses was resolved at compile time.
        unsafe { &*((self as *const EnvObj).add(1) as *const Cell).add(i) }
    }

    /// The first `n` slots, for filling a fresh env of `n` slots.
    #[inline]
    pub(crate) fn slots_n(&self, n: usize) -> &'static [Cell] {
        // SAFETY: as for `slot`; the caller passes the `n` it allocated.
        unsafe {
            let p = (self as *const EnvObj).add(1) as *const Cell;
            slice::from_raw_parts(p, n)
        }
    }

    #[inline]
    pub(crate) fn up(&self) -> Option<&'static EnvObj> {
        #[cfg(feature = "stats2")]
        let up = self.up.load(Ordering::Relaxed).map_addr(|a| a & !7);
        #[cfg(not(feature = "stats2"))]
        let up = self.up;
        // SAFETY: `up` is either null or an arena env that lives forever.
        unsafe { up.as_ref() }
    }

    /// Census (`stats2`): a slot of this env was read.
    #[inline]
    pub(crate) fn mark_read(&self) {
        #[cfg(feature = "stats2")]
        self.mark_bit(1);
    }

    /// Census (`stats2`): a thunk, closure or child env holds this env.
    #[inline]
    pub(crate) fn mark_captured(&self) {
        #[cfg(feature = "stats2")]
        self.mark_bit(2);
    }

    #[cfg(feature = "stats2")]
    pub(crate) fn marks(&self) -> usize {
        self.up.load(Ordering::Relaxed).addr() & 7
    }

    #[cfg(feature = "stats2")]
    #[inline]
    fn mark_bit(&self, bit: usize) {
        let _ = self
            .up
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |p| {
                Some(p.map_addr(|addr| addr | bit))
            });
    }
}

/// Forced-value view of a `Word`.
pub enum Value {
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
    String(&'static StringObj),
    Path(&'static PathObj),
    List(&'static ListObj),
    Attrs(&'static AttrsObj),
    Lambda(&'static LambdaObj),
    PrimOp(&'static PrimOpObj),
    PrimOpApp(&'static PrimOpAppObj),
}

/// Values whose Nix comparisons reduce to comparing the payload. In
/// particular string context does not participate. Comparisons involving
/// floats (including an integer against a float) need the evaluator.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum ScalarKey {
    Int(i64),
    String(&'static [u8]),
    Path(&'static [u8]),
}

impl Word {
    pub(crate) fn scalar_key(self) -> Option<ScalarKey> {
        Some(match self.view() {
            Value::Int(n) => ScalarKey::Int(n),
            Value::String(s) => ScalarKey::String(s.bytes),
            Value::Path(p) => ScalarKey::Path(p.path),
            _ => return None,
        })
    }

    /// Classify a forced word. Panics on thunks and EMPTY: callers force first.
    #[inline]
    pub(crate) fn view(self) -> Value {
        match self.tag() {
            TAG_INT => Value::Int(self.imm_int_value()),
            TAG_IMM => match self {
                Word::NULL => Value::Null,
                Word::TRUE => Value::Bool(true),
                Word::FALSE => Value::Bool(false),
                _ => panic!("view: blackhole"),
            },
            TAG_THUNK | TAG_THUNK_APP | TAG_THUNK_APP2 | TAG_THUNK_MAP => {
                panic!("view: unforced thunk")
            }
            // SAFETY: lambda-tagged words point at an arena LambdaObj.
            TAG_LAMBDA => Value::Lambda(unsafe { &*self.ptr::<LambdaObj>() }),
            _ => {
                debug_assert!(self.bits() != 0, "view: empty word");
                // SAFETY: pointer-tagged words always point at an arena
                // object that starts with a Kind byte.
                unsafe {
                    let p: *const u8 = self.ptr();
                    match *(p as *const Kind) {
                        Kind::Int => Value::Int((*(p as *const IntObj)).val),
                        Kind::Float => Value::Float((*(p as *const FloatObj)).val),
                        Kind::String => {
                            #[cfg(feature = "stats2")]
                            (*(p as *const StringObj)).flags.store(1, Ordering::Relaxed);
                            Value::String(&*(p as *const StringObj))
                        }
                        Kind::Path => Value::Path(&*(p as *const PathObj)),
                        Kind::List => Value::List(&*(p as *const ListObj)),
                        Kind::Attrs | Kind::AttrsUnion => Value::Attrs(&*(p as *const AttrsObj)),
                        Kind::PrimOp => Value::PrimOp(&*(p as *const PrimOpObj)),
                        Kind::PrimOpApp => Value::PrimOpApp(&*(p as *const PrimOpAppObj)),
                        k => panic!("view: not a value object: {k:?}"),
                    }
                }
            }
        }
    }

    #[inline]
    pub(crate) fn value_type(self) -> ValueType {
        match self.view() {
            Value::Int(_) => ValueType::Int,
            Value::Float(_) => ValueType::Float,
            Value::Bool(_) => ValueType::Bool,
            Value::Null => ValueType::Null,
            Value::String(_) => ValueType::String,
            Value::Path(_) => ValueType::Path,
            Value::List(_) => ValueType::List,
            Value::Attrs(_) => ValueType::Attrs,
            Value::Lambda(_) | Value::PrimOp(_) | Value::PrimOpApp(_) => ValueType::Function,
        }
    }

    #[inline]
    pub(crate) fn heap_kind(self) -> Option<Kind> {
        if self.tag() == TAG_LAMBDA {
            return Some(Kind::Lambda);
        }
        if self.is_ptr() {
            // SAFETY: see `view`.
            Some(unsafe { *(self.ptr::<u8>() as *const Kind) })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn is_function(self) -> bool {
        matches!(
            self.heap_kind(),
            Some(Kind::Lambda | Kind::PrimOp | Kind::PrimOpApp)
        )
    }

    #[inline]
    pub(crate) fn as_attrs(self) -> Option<&'static AttrsObj> {
        match self.view() {
            Value::Attrs(a) => Some(a),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn as_list(self) -> Option<&'static ListObj> {
        match self.view() {
            Value::List(l) => Some(l),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn as_string(self) -> Option<&'static StringObj> {
        match self.view() {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn as_int(self) -> Option<i64> {
        match self.view() {
            Value::Int(i) => Some(i),
            _ => None,
        }
    }

    /// Which thunk layout a THUNK-tagged word points at.
    #[inline]
    pub(crate) fn thunk_kind(self) -> Kind {
        debug_assert!(self.is_thunk());
        match self.tag() {
            TAG_THUNK_APP => Kind::ThunkApp,
            TAG_THUNK_APP2 => Kind::ThunkApp2,
            TAG_THUNK_MAP => Kind::ThunkMap,
            _ => Kind::Thunk,
        }
    }

    /// The cell whose word is this thunk's state: the payload while
    /// unforced, a BLACKHOLE while claimed, then a forced-state marker or
    /// the function result of a packed map entry.
    #[inline]
    pub(crate) fn thunk_state_cell(self) -> &'static Cell {
        // SAFETY: the tag names the layout; every layout keeps its state
        // cell where the match says, and a map word's cell is entry `i`
        // of the result set it names.
        unsafe {
            match self.tag() {
                TAG_THUNK_APP2 => &(*self.ptr::<ThunkApp2Obj>()).state,
                TAG_THUNK_MAP => {
                    let (d, i) = self.map_desc();
                    d.state(i)
                }
                _ => &(*self.ptr::<ThunkObj>()).state,
            }
        }
    }

    /// The object's first word or the map entry's own cell. A packed map
    /// entry keeps this word when it returns a function.
    #[inline]
    fn thunk_code_cell(self) -> &'static Cell {
        if self.tag() == TAG_THUNK_MAP {
            let (d, i) = self.map_desc();
            &d.out.attrs_raw()[i].cell
        } else {
            // SAFETY: every object layout starts with `code`.
            unsafe { &(*self.ptr::<ThunkObj>()).code }
        }
    }

    /// True when `state` (read from `thunk_state_cell`) still holds the
    /// payload: the thunk was not forced and is not being forced.
    #[inline]
    pub(crate) fn thunk_unforced(self, state: Word) -> bool {
        if self.tag() == TAG_THUNK_MAP {
            return state == Word::NULL;
        }
        state.bits() & !FORCED_BITS != 0 && !state.is_blackhole()
    }

    /// True when the forced state came from a helper fiber and the demand
    /// path has not asked for this thunk yet.
    #[inline]
    pub(crate) fn thunk_speculated(self, state: Word) -> bool {
        state == Word::SPECULATED
            || state == Word::SPECULATED_FX
            || self.speculated_map_function(state)
    }

    #[inline]
    fn speculated_map_function(self, state: Word) -> bool {
        self.tag() == TAG_THUNK_MAP && matches!(state.tag(), TAG_THUNK | TAG_THUNK_MAP)
    }

    /// Release a plain speculative result or promote a packed function in place.
    #[inline]
    pub(crate) fn demanded_state(self, state: Word) -> Word {
        if self.speculated_map_function(state) {
            state.without_map_spec_bit()
        } else {
            Word::EMPTY
        }
    }

    // Only a demanded function stores a heap value in a packed map state.
    #[inline]
    fn has_map_function(self, state: Word) -> bool {
        self.tag() == TAG_THUNK_MAP
            && state.bits() & !FORCED_BITS != 0
            && (state.is_ptr() || state.tag() == TAG_LAMBDA)
    }

    /// A demanded map entry can keep its function in its state word. The
    /// entry itself then still holds the unique map word used by equality.
    #[inline]
    pub(crate) fn thunk_value(self, state: Word) -> Word {
        if self.tag() == TAG_THUNK_MAP && state.bits() & !FORCED_BITS != 0 {
            state.without_map_spec_bit()
        } else {
            self.thunk_code_cell().get()
        }
    }

    /// Inspect an already demanded result without forcing a thunk or
    /// exposing speculative work to an API caller or non-strict printer.
    #[inline]
    pub(crate) fn peek_demanded(self) -> Word {
        if self.is_thunk() {
            let state = self.thunk_state_cell().get();
            if state == Word::EMPTY {
                return self.thunk_code_cell().get();
            }
            if self.has_map_function(state) {
                return state;
            }
        }
        self
    }

    /// Store the forced value; returns the state word to publish. A helper
    /// publishes `SPECULATED` so its work stays invisible until demanded.
    #[inline]
    pub(crate) fn thunk_finish(self, v: Word, demanded: bool) -> Word {
        if self.tag() == TAG_THUNK_MAP && v.is_function() {
            return if demanded { v } else { v.with_map_spec_bit() };
        }
        self.thunk_code_cell().set(v);
        if demanded {
            Word::EMPTY
        } else {
            Word::SPECULATED
        }
    }

    /// Descriptor and entry index of a map word.
    #[inline]
    pub(crate) fn map_desc(self) -> (&'static MapDesc, usize) {
        let (p, i) = self.map_parts::<MapDesc>();
        // SAFETY: map words are built by `mapAttrs` over an arena `MapDesc`.
        (unsafe { &*p }, i)
    }

    #[inline]
    pub(crate) fn as_thunk(self) -> &'static ThunkObj {
        // SAFETY: caller checked `thunk_kind() == Kind::Thunk`.
        unsafe { &*self.ptr::<ThunkObj>() }
    }

    #[inline]
    pub(crate) fn as_thunk_app(self) -> &'static ThunkAppObj {
        // SAFETY: caller checked `thunk_kind() == Kind::ThunkApp`.
        unsafe { &*self.ptr::<ThunkAppObj>() }
    }

    #[inline]
    pub(crate) fn as_thunk_app2(self) -> &'static ThunkApp2Obj {
        // SAFETY: caller checked `thunk_kind() == Kind::ThunkApp2`.
        unsafe { &*self.ptr::<ThunkApp2Obj>() }
    }
}

impl Arena {
    #[inline]
    pub(crate) fn mk_int(&mut self, v: i64) -> Word {
        if Word::fits_imm(v) {
            Word::imm_int(v)
        } else {
            self.stats.note(Stat::BigInt, size_of::<IntObj>());
            Word::from_ref(self.alloc(IntObj {
                kind: Kind::Int,
                val: v,
            }))
        }
    }

    #[inline]
    pub(crate) fn mk_float(&mut self, v: f64) -> Word {
        self.stats.note(Stat::Float, size_of::<FloatObj>());
        Word::from_ref(self.alloc(FloatObj {
            kind: Kind::Float,
            val: v,
        }))
    }

    pub(crate) fn mk_string_static(&mut self, bytes: &'static [u8], ctx: &'static [Ctx]) -> Word {
        self.stats.note(Stat::StrObj, size_of::<StringObj>());
        let s = self.alloc(StringObj {
            kind: Kind::String,
            flags: Default::default(),
            sym: AtomicU32::new(0),
            bytes,
            ctx,
        });
        #[cfg(feature = "stats2")]
        {
            self.stats
                .census
                .note_string(s as *const StringObj, bytes, size_of_val(ctx));
            self.stats.census.note_ctx(ctx);
        }
        Word::from_ref(s)
    }

    /// A context-free string, shared by content with every earlier one.
    pub(crate) fn mk_string(&mut self, bytes: &[u8]) -> Word {
        let i = self.intern_bytes(bytes);
        self.mk_string_over(i, &[])
    }

    pub(crate) fn mk_string_ctx(&mut self, bytes: &[u8], ctx: &[Ctx]) -> Word {
        let i = self.intern_bytes(bytes);
        let c = self.intern_ctx(ctx);
        self.mk_string_over(i, c)
    }

    /// Content hash of string bytes for the `strings` table. The table is
    /// keyed by this 64-bit value so a probe compares integers and the
    /// bytes are read only on a hit; a full collision of distinct contents
    /// (about 1 in 2^64 per pair) just skips the sharing.
    #[inline]
    fn str_hash(bytes: &[u8]) -> u64 {
        symbol::fx_bytes(bytes).max(1)
    }

    /// The recorded content equal to `bytes`, if any.
    #[inline]
    fn str_lookup(&self, hash: u64, bytes: &[u8]) -> Option<Interned> {
        self.strings
            .get(&hash)
            .filter(|e| e.bytes == bytes)
            .map(|e| Interned {
                bytes: e.bytes,
                word: e.word,
                hash,
            })
    }

    /// Record `b` under `hash`; the entry it collides with, if any, keeps
    /// its own content. A full table records nothing more, so a fold that
    /// makes a million unique strings cannot grow it without bound.
    #[inline]
    fn str_record(&mut self, hash: u64, b: &'static [u8]) -> Interned {
        if self.strings.len() >= STRINGS_CAP {
            return Interned {
                bytes: b,
                word: Word::EMPTY,
                hash: 0,
            };
        }
        let e = self.strings.entry(hash).or_insert(StrEntry {
            bytes: b,
            word: Word::EMPTY,
        });
        Interned {
            bytes: b,
            word: Word::EMPTY,
            hash: if ptr::eq(e.bytes, b) { hash } else { 0 },
        }
    }

    /// The arena copy of `bytes`, made once per distinct content, and the
    /// context-free string object over it if one exists.
    #[inline]
    pub(crate) fn intern_bytes(&mut self, bytes: &[u8]) -> Interned {
        let hash = Self::str_hash(bytes);
        if let Some(i) = self.str_lookup(hash, bytes) {
            return i;
        }
        self.stats.note(Stat::Bytes, bytes.len());
        let b = self.alloc_bytes(bytes);
        self.str_record(hash, b)
    }

    /// Like `intern_bytes` for bytes that live as long as the session
    /// already, such as a slice of another string: recorded without a copy.
    pub(crate) fn intern_static(&mut self, bytes: &'static [u8]) -> Interned {
        let hash = Self::str_hash(bytes);
        if let Some(i) = self.str_lookup(hash, bytes) {
            return i;
        }
        self.str_record(hash, bytes)
    }

    /// Like `intern_bytes` for the concatenation of `parts`: the pieces are
    /// joined in the arena and given back when the content is known.
    pub(crate) fn intern_concat(&mut self, parts: &[&[u8]]) -> Interned {
        let m = self.mark();
        let b = self.alloc_concat(parts);
        let hash = Self::str_hash(b);
        if let Some(i) = self.str_lookup(hash, b) {
            // SAFETY: the content was already interned, so `b` is dead from
            // here on and nothing else was allocated since `m`.
            unsafe { self.release(m) };
            return i;
        }
        self.stats.note(Stat::Bytes, b.len());
        self.str_record(hash, b)
    }

    /// The string object over interned bytes: for an empty context the
    /// shared object (made and recorded on first use), else a fresh object
    /// sharing the bytes.
    #[inline]
    pub(crate) fn mk_string_over(&mut self, i: Interned, ctx: &'static [Ctx]) -> Word {
        if !ctx.is_empty() {
            return self.mk_string_static(i.bytes, ctx);
        }
        if i.word != Word::EMPTY {
            return i.word;
        }
        let w = self.mk_string_static(i.bytes, &[]);
        if i.hash != 0
            && let Some(e) = self.strings.get_mut(&i.hash)
        {
            e.word = w;
        }
        w
    }

    /// Bytes for a string object whose bytes were already copied (from
    /// a `Vec` built by a builtin): interned by content.
    pub(crate) fn mk_string_shared(&mut self, bytes: &[u8], ctx: &'static [Ctx]) -> Word {
        let i = self.intern_bytes(bytes);
        self.mk_string_over(i, ctx)
    }

    /// A sorted, deduplicated context slice, shared by content.
    pub(crate) fn intern_ctx(&mut self, ctx: &[Ctx]) -> &'static [Ctx] {
        if ctx.is_empty() {
            return &[];
        }
        if let Some(&c) = self.ctxs.get(ctx) {
            return c;
        }
        self.stats.note(Stat::Ctx, size_of_val(ctx));
        let c: &'static [Ctx] = self.alloc_slice(ctx);
        self.ctxs.insert(c);
        c
    }

    pub(crate) fn mk_path(&mut self, path: &[u8]) -> Word {
        self.stats
            .note(Stat::Path, size_of::<PathObj>() + path.len());
        let p = self.alloc_bytes(path);
        Word::from_ref(self.alloc(PathObj {
            kind: Kind::Path,
            path: p,
        }))
    }

    /// Allocate a list of `n` cells, all EMPTY. Fill through `cells_for_init()`.
    pub(crate) fn alloc_list(&mut self, n: usize) -> &'static ListObj {
        self.alloc_list_as(n, Stat::List)
    }

    /// Bytes a list of `n` cells needs, or `None` when `n` is past what a
    /// `ListObj` can address or the count overflows. A builtin that takes
    /// the length from the program checks this and reports out of memory.
    pub(crate) fn list_bytes(n: usize) -> Option<usize> {
        if n > u32::MAX as usize {
            return None;
        }
        n.checked_mul(size_of::<Cell>())?
            .checked_add(size_of::<ListObj>())
    }

    /// `alloc_list` with a stats bucket naming the producer.
    pub(crate) fn alloc_list_as(&mut self, n: usize, bucket: Stat) -> &'static ListObj {
        if n == 0
            && let Some(l) = self.empty_list
        {
            return l;
        }
        let bytes = Self::list_bytes(n).expect("list size checked by the caller");
        self.stats.note(bucket, bytes);
        let p = self.alloc_raw(bytes, 8) as *mut ListObj;
        // SAFETY: fresh allocation sized for header plus n cells.
        unsafe {
            p.write(ListObj {
                kind: Kind::List,
                flags: Default::default(),
                len: n as u32,
            });
            let cells = p.add(1) as *mut u64;
            ptr::write_bytes(cells, 0, n);
            #[cfg(feature = "stats2")]
            self.stats.census.note_list(p);
            if n == 0 {
                self.empty_list = Some(&*p);
            }
            &*p
        }
    }

    /// The IR cache identifies a named global by its address, including
    /// when its value is an empty list.
    pub(crate) fn mk_global_list(&mut self, items: &[Word]) -> Word {
        if !items.is_empty() {
            return self.mk_list(items);
        }
        let literal = self.empty_list.take();
        let global = self.mk_list(items);
        self.empty_list = literal;
        global
    }

    pub(crate) fn mk_list(&mut self, items: &[Word]) -> Word {
        self.mk_list_filled(items.len(), |cells| {
            for (c, w) in cells.iter().zip(items) {
                c.set(*w);
            }
        })
    }

    /// A list of `n` cells that `fill` sets before anything else sees it.
    pub(crate) fn mk_list_filled(&mut self, n: usize, fill: impl FnOnce(&[Cell])) -> Word {
        let l = self.alloc_list_as(n, Stat::List);
        fill(l.cells_for_init());
        Word::from_ref(l)
    }

    /// `alloc_attrs` with a stats bucket naming the producer.
    pub(crate) fn alloc_attrs_as(&mut self, n: usize, bucket: Stat) -> &'static mut AttrsObj {
        let size = AttrsObj::flat_bytes(n);
        self.stats.note(bucket, size);
        let p = self.alloc_raw(size, 8) as *mut AttrsObj;
        // SAFETY: fresh allocation sized for header plus n attrs.
        unsafe {
            p.write(AttrsObj {
                kind: Kind::Attrs,
                origin: bucket.attrs_origin(),
                flags: Default::default(),
                leaves: 1,
                len: AtomicU32::new(n as u32),
            });
            #[cfg(feature = "stats2")]
            self.stats.census.note_attrs(p, bucket.attrs_origin(), n);
            &mut *p
        }
    }

    /// `a // b` as a union over the flat leaves of both sides; the caller
    /// checked the leaf budget (`leaf_count`).
    pub(crate) fn alloc_union(&mut self, a: &'static AttrsObj, b: &'static AttrsObj) -> Word {
        Word::from_ref(self.alloc_layers([a, b], Stat::AttrsUpd, || {}))
    }

    /// Fresh outer bindings with the same member slots, as for a no-op removeAttrs.
    pub(crate) fn copy_attr_bindings(&mut self, a: &'static AttrsObj) -> Word {
        if a.is_empty() {
            return Word::from_ref(a);
        }
        let out = self.alloc_layers([a], Stat::AttrsRemove, || {});
        out.len.store(a.len_raw(), Ordering::Relaxed);
        if let [flat] = out.leaf_sets() {
            out.union().flat.set(Word::from_ref(*flat));
        }
        Word::from_ref(out)
    }

    /// `hook` runs between counting the leaves and copying them, where
    /// another worker can flatten an operand. Only the test passes one.
    #[inline]
    fn alloc_layers<const N: usize>(
        &mut self,
        sets: [&'static AttrsObj; N],
        bucket: Stat,
        hook: impl FnOnce(),
    ) -> &'static AttrsObj {
        let n = sets.iter().map(|s| leaf_count(s)).sum();
        debug_assert!(n <= MAX_LEAVES as usize);
        hook();
        let size = AttrsObj::union_bytes(n);
        self.stats.note(bucket, size);
        let p = self.alloc_raw(size, 8) as *mut AttrsObj;
        // SAFETY: fresh allocation sized for header, tail and n pointers. An
        // operand flattened since then has fewer leaves, never more.
        unsafe {
            p.write(AttrsObj {
                kind: Kind::AttrsUnion,
                origin: bucket.attrs_origin(),
                flags: Default::default(),
                leaves: n as u8,
                len: AtomicU32::new(u32::MAX),
            });
            let tail = p.add(1) as *mut UnionTail;
            tail.write(UnionTail {
                flat: Cell::new(Word::EMPTY),
            });
            let mut leaves = tail.add(1) as *mut &'static AttrsObj;
            for side in sets {
                for_each_leaf(side, |leaf| {
                    leaves.write(leaf);
                    leaves = leaves.add(1);
                });
            }
            // fewer than `n` when a worker flattened an operand since the count
            (*p).leaves = leaves.offset_from(tail.add(1).cast()) as u8;
            #[cfg(feature = "stats2")]
            self.stats.census.note_attrs(
                p,
                bucket.attrs_origin(),
                sets.iter().map(|s| s.len_unmarked()).sum(),
            );
            &*p
        }
    }

    /// The set as one flat slice: itself for a flat set, else the cached
    /// or freshly merged copy of the union.
    pub(crate) fn flat(&mut self, a: &'static AttrsObj) -> &'static AttrsObj {
        if a.kind == Kind::Attrs {
            return a;
        }
        let u = a.union();
        if let Some(f) = a.flattened() {
            return f;
        }
        // one merge pass, not two: the entry count is only known after the
        // merge, so the copy is sized at the upper bound (no leaf entry is
        // dropped unless a later leaf repeats its sym) and the tail the
        // duplicates left over is handed back to the bump pointer.
        let cap = a.leaf_sets().iter().map(|l| l.len_raw() as usize).sum();
        let out = self.alloc_attrs_as(cap, Stat::AttrsUpd);
        let mut n = 0;
        if let [l, r] = a.leaf_sets() {
            // `a // b`, the usual union: a two-way merge, the right side
            // winning a tie, skips the loser tree's bookkeeping
            let (l, r) = (l.attrs_raw(), r.attrs_raw());
            let (mut i, mut j) = (0, 0);
            while i < l.len() && j < r.len() {
                let (x, y) = (l[i].sym, r[j].sym);
                if x < y {
                    out.init_from(n, &l[i]);
                    i += 1;
                } else {
                    out.init_from(n, &r[j]);
                    j += 1;
                    if x == y {
                        i += 1;
                    }
                }
                n += 1;
            }
            for e in l[i..].iter().chain(&r[j..]) {
                out.init_from(n, e);
                n += 1;
            }
        } else {
            for e in a.iter_raw() {
                out.init_from(n, e);
                n += 1;
            }
        }
        out.len.store(n as u32, Ordering::Relaxed);
        // SAFETY: nothing was allocated since `out`, and `out` never had
        // more than `n` of its `cap` entries written.
        unsafe { self.shrink_last((cap - n) * size_of::<Attr>(), Stat::AttrsUpd) };
        let out: &'static AttrsObj = out;
        a.len.store(n as u32, Ordering::Relaxed);
        u.flat.set(Word::from_ref(out));
        out
    }

    /// Build attrs from `(sym, pos, word)` triples; sorts and rejects duplicates
    /// (returns the duplicate sym).
    pub(crate) fn mk_attrs(&mut self, entries: &mut [(Sym, Pos, Word)]) -> Result<Word, Sym> {
        entries.sort_by_key(|e| e.0);
        for w in entries.windows(2) {
            if w[0].0 == w[1].0 {
                return Err(w[0].0);
            }
        }
        Ok(self.mk_attrs_sorted(entries))
    }

    /// Entries must already be sorted by sym and unique.
    pub(crate) fn mk_attrs_sorted(&mut self, entries: &[(Sym, Pos, Word)]) -> Word {
        self.mk_attrs_sorted_as(entries, Stat::Attrs)
    }

    pub(crate) fn mk_attrs_sorted_as(
        &mut self,
        entries: &[(Sym, Pos, Word)],
        bucket: Stat,
    ) -> Word {
        if entries.is_empty() {
            if let Some(w) = self.empty_attrs {
                return w;
            }
            let w = Word::from_ref(self.alloc_attrs_as(0, bucket));
            self.empty_attrs = Some(w);
            return w;
        }
        let a = self.alloc_attrs_as(entries.len(), bucket);
        for (i, &(sym, pos, w)) in (0..a.len_raw() as usize).zip(entries) {
            a.init(i, sym, pos, w);
        }
        Word::from_ref(a)
    }

    #[inline]
    pub(crate) fn alloc_env(&mut self, up: Option<&'static EnvObj>, n: usize) -> &'static EnvObj {
        self.stats
            .note(Stat::Env, size_of::<EnvObj>() + n * size_of::<Cell>());
        #[cfg(feature = "stats2")]
        if let Some(u) = up {
            u.mark_captured();
        }
        let p = self.alloc_raw(size_of::<EnvObj>() + n * size_of::<Cell>(), 8) as *mut EnvObj;
        // SAFETY: fresh allocation sized for header plus n cells.
        unsafe {
            p.write(EnvObj {
                #[cfg(not(feature = "stats2"))]
                up: up.map_or(ptr::null(), |e| e as *const EnvObj),
                #[cfg(feature = "stats2")]
                up: AtomicPtr::new(up.map_or(ptr::null_mut(), |e| (e as *const EnvObj).cast_mut())),
            });
            // A relaxed store per slot: LLVM folds plain stores of a
            // run-time count, however unrolled, into a memset call, a sixth
            // of a call-heavy run (`fib`). The env is published later with
            // release ordering, so relaxed is enough here.
            let cells = p.add(1) as *const AtomicU64;
            for i in 0..n {
                (*cells.add(i)).store(0, Ordering::Relaxed);
            }
            #[cfg(feature = "stats2")]
            self.stats.census.note_env(p, n);
            &*p
        }
    }

    #[inline]
    pub(crate) fn mk_thunk(&mut self, env: &'static EnvObj, ir: &'static Ir) -> Word {
        self.stats.note(Stat::Thunk, size_of::<ThunkObj>());
        env.mark_captured();
        let t = self.alloc(ThunkObj {
            code: Cell::new(Word::ptr_to(ir)),
            state: Cell::new(Word::ptr_to(env)),
        });
        let w = Word::thunk_from_ref(t);
        #[cfg(feature = "stats2")]
        self.stats.census.note_thunk_created(w.bits());
        w
    }

    #[inline]
    pub(crate) fn mk_thunk_app(&mut self, func: Word, arg: Word) -> Word {
        debug_assert!(arg != Word::EMPTY && !arg.is_blackhole());
        self.stats.note(Stat::ThunkApp, size_of::<ThunkAppObj>());
        let t = self.alloc(ThunkAppObj {
            code: Cell::new(func),
            state: Cell::new(arg),
        });
        let w = Word::thunk_app_from_ref(t);
        #[cfg(feature = "stats2")]
        self.stats.census.note_thunk_created(w.bits());
        w
    }

    #[inline]
    pub(crate) fn mk_thunk_app2(&mut self, func: Word, arg1: Word, arg2: Word) -> Word {
        debug_assert!(arg2 != Word::EMPTY && !arg2.is_blackhole());
        self.stats.note(Stat::ThunkApp2, size_of::<ThunkApp2Obj>());
        let t = self.alloc(ThunkApp2Obj {
            code: Cell::new(func),
            arg1,
            state: Cell::new(arg2),
        });
        let w = Word::thunk_app2_from_ref(t);
        #[cfg(feature = "stats2")]
        self.stats.census.note_thunk_created(w.bits());
        w
    }

    /// `mapAttrs f src` for a flat `src` of at most `MAP_MAX_IDX + 1`
    /// entries: the result's cells are the thunks, no object per entry.
    pub(crate) fn mk_map_attrs(&mut self, f: Word, src: &'static AttrsObj) -> Word {
        debug_assert!(!src.is_union() && src.len() <= Word::MAP_MAX_IDX + 1);
        let n = src.len();
        let out: *mut AttrsObj = self.alloc_attrs_as(n, Stat::AttrsMap);
        let size = size_of::<MapDesc>() + n * size_of::<Cell>();
        self.stats.note(Stat::ThunkMap, size);
        // SAFETY: `out` is a fresh arena set that lives forever; the
        // descriptor only reads it after the fill below.
        let out_ref: &'static AttrsObj = unsafe { &*out };
        let desc = self.alloc_raw(size, 8) as *mut MapDesc;
        // SAFETY: fresh allocation sized for the header plus n state cells.
        unsafe {
            desc.write(MapDesc {
                f,
                src,
                out: out_ref,
            });
            let states = desc.add(1) as *mut Cell;
            for i in 0..n {
                states.add(i).write(Cell::new(Word::NULL));
            }
        }
        for (i, a) in src.attrs_raw().iter().enumerate() {
            // SAFETY: exclusive access to the fresh set during the fill.
            unsafe {
                let w = Word::thunk_map_from_ref(&*desc, i);
                (*out).init(i, a.sym, Pos::NONE, w);
                #[cfg(feature = "stats2")]
                self.stats.census.note_thunk_created(w.bits());
            }
        }
        Word::from_ref(out_ref)
    }

    pub(crate) fn mk_lambda(&mut self, env: &'static EnvObj, lam: &'static LambdaIr) -> Word {
        self.stats.note(Stat::Lambda, size_of::<LambdaObj>());
        env.mark_captured();
        #[cfg(feature = "stats2")]
        {
            self.stats.census.lambda_closed += lam.closed as u64;
        }
        Word::lambda_from_ref(self.alloc(LambdaObj { env, lam }))
    }

    pub(crate) fn mk_primop(&mut self, name: &'static str, arity: u8, f: PrimFn, sym: Sym) -> Word {
        Word::from_ref(self.alloc(PrimOpObj {
            kind: Kind::PrimOp,
            arity,
            name,
            sym,
            f,
        }))
    }

    pub(crate) fn mk_primop_app(&mut self, op: &'static PrimOpObj, args: &[Word]) -> Word {
        self.stats.note(
            Stat::PrimOpApp,
            size_of::<PrimOpAppObj>() + size_of_val(args),
        );
        let args = self.alloc_slice(args);
        Word::from_ref(self.alloc(PrimOpAppObj {
            kind: Kind::PrimOpApp,
            op,
            args,
        }))
    }
}

/// Sort and dedup a context vector, then move it to the arena.
pub(crate) fn ctx_to_arena(arena: &mut Arena, mut v: Vec<Ctx>) -> &'static [Ctx] {
    if v.is_empty() {
        return &[];
    }
    v.sort();
    v.dedup();
    arena.intern_ctx(&v)
}

impl AttrsObj {
    /// Write entry `i` of a set from `alloc_attrs`. Callers fill every entry
    /// in sorted order before handing the set out.
    #[inline]
    pub(crate) fn init(&mut self, i: usize, sym: Sym, pos: Pos, w: Word) {
        debug_assert!(i < self.len_raw() as usize);
        // SAFETY: `alloc_attrs` reserved `len` entries after the header;
        // `write` does not read the uninitialised slot.
        unsafe {
            let p = (self as *mut AttrsObj).add(1) as *mut Attr;
            ptr::write(
                p.add(i),
                Attr {
                    sym,
                    pos,
                    cell: Cell::new(w),
                },
            )
        }
    }

    #[inline]
    pub(crate) fn init_from(&mut self, i: usize, a: &Attr) {
        self.init(i, a.sym, a.pos, a.cell.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use hegel::generators as gs;
    use std::collections::BTreeMap;
    #[cfg(feature = "stats2")]
    use std::{sync::Barrier, thread};

    /// The leaves of `sets`, folded left to right: the last set holding a sym
    /// wins, as `//` does.
    fn reference(sets: &[Vec<(u32, i64)>]) -> Vec<(u32, i64)> {
        let mut m: BTreeMap<u32, i64> = BTreeMap::new();
        for s in sets {
            for (sym, v) in s {
                m.insert(*sym, *v);
            }
        }
        m.into_iter().collect()
    }

    fn build(arena: &mut Arena, sets: &[Vec<(u32, i64)>]) -> &'static AttrsObj {
        let mut acc: Option<&'static AttrsObj> = None;
        for s in sets {
            let entries: Vec<(Sym, Pos, Word)> = s
                .iter()
                .map(|(sym, v)| (Sym(*sym), Pos::NONE, arena.mk_int(*v)))
                .collect();
            let w = arena.mk_attrs_sorted(&entries);
            // SAFETY: `mk_attrs_sorted` returns a pointer to an arena set.
            let set = unsafe { &*w.ptr::<AttrsObj>() };
            acc = Some(match acc {
                None => set,
                // SAFETY: as above, for the union `alloc_union` returns.
                Some(a) => unsafe { &*arena.alloc_union(a, set).ptr::<AttrsObj>() },
            });
        }
        acc.unwrap()
    }

    fn observed(a: &'static AttrsObj) -> Vec<(u32, i64)> {
        a.iter()
            .map(|e| (e.sym.0, e.cell.get().imm_int_value()))
            .collect()
    }

    #[cfg(feature = "stats2")]
    #[test]
    fn census_queries_preserve_intervening_marks() {
        let mut arena = Arena::new();
        let a = build(&mut arena, &[vec![(1, 1), (3, 3)], vec![(2, 2), (3, 4)]]);
        assert_eq!(a.len_raw(), u32::MAX);
        assert_eq!(a.flags.load(Ordering::Relaxed), 0);
        let begin = Barrier::new(2);
        let marked = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                begin.wait();
                assert!(a.get(Sym(1)).is_some());
                a.iter();
                marked.wait();
            });
            // an unmarked view, held while another worker uses the set
            let entries = a.iter_raw();
            begin.wait();
            marked.wait();
            assert_eq!(entries.count(), 3);
            assert_eq!(a.len_unmarked(), 3);
            arena.flat(a);
        });
        assert_eq!(a.flags.load(Ordering::Relaxed), 0x81);
    }

    #[cfg(feature = "stats2")]
    #[test]
    fn reporting_unknown_union_does_not_mark_it_used() {
        let mut arena = Arena::new();
        let a = build(&mut arena, &[vec![(1, 1)], vec![(1, 2)]]);
        assert_eq!(a.len_raw(), u32::MAX);
        let mut first = String::new();
        arena.stats.census.report(&mut first);
        let mut row = first
            .lines()
            .map(str::split_whitespace)
            .find(|r| r.clone().next() == Some("upd"))
            .unwrap();
        // The overlapping leaves contribute one distinct key.
        assert_eq!(row.nth(2), Some("1"));
        let bytes = arena.stats.bytes[Stat::AttrsUpd as usize].to_string();
        let usage = first
            .lines()
            .find(|line| line.trim_start().starts_with("upd:"))
            .unwrap();
        assert_eq!(usage.split_whitespace().nth(1), Some(bytes.as_str()));
        assert_eq!(a.flags.load(Ordering::Relaxed), 0);
        let mut second = String::new();
        arena.stats.census.report(&mut second);
        assert_eq!(a.flags.load(Ordering::Relaxed), 0);
        // the lookup counters after it are global, and other tests move them
        assert_eq!(
            first.split("attrset lookups:").next(),
            second.split("attrset lookups:").next()
        );
    }

    #[cfg(feature = "stats2")]
    #[test]
    fn selection_saturation_preserves_iteration_mark() {
        let mut arena = Arena::new();
        for mark_first in [false, true] {
            let a = build(&mut arena, &[vec![(1, 1)]]);
            if mark_first {
                a.iter();
            }
            for _ in 0..130 {
                assert!(a.get(Sym(1)).is_some());
            }
            assert_eq!(a.flags.load(Ordering::Relaxed) & 0x7f, 0x7f);
            a.iter();
            assert!(a.get(Sym(1)).is_some());
            assert_eq!(a.flags.load(Ordering::Relaxed), 0xff);
        }
    }

    /// Three leaves or more take a branch of `flat` that two do not.
    #[cfg(feature = "stats2")]
    #[test]
    fn flattening_many_leaves_sets_no_mark() {
        let mut arena = Arena::new();
        let a = build(&mut arena, &[vec![(1, 1)], vec![(2, 2)], vec![(3, 3)]]);
        let flat = arena.flat(a);
        assert_eq!(a.flags.load(Ordering::Relaxed), 0);
        assert_eq!(flat.flags.load(Ordering::Relaxed), 0);
    }

    #[cfg(feature = "stats2")]
    #[test]
    fn marked_root_env_keeps_null_parent() {
        let mut arena = Arena::new();
        let root = arena.alloc_env(None, 0);
        root.mark_read();
        root.mark_captured();
        assert_eq!(root.marks(), 3);
        assert!(root.up().is_none());
    }

    #[cfg(feature = "stats2")]
    #[test]
    fn concurrent_env_marks_preserve_parent_pointer() {
        let mut arena = Arena::new();
        let parent = arena.alloc_env(None, 0);
        let child = arena.alloc_env(Some(parent), 0);
        thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..1000 {
                    child.mark_read();
                    assert!(ptr::eq(child.up().unwrap(), parent));
                }
            });
            scope.spawn(|| {
                for _ in 0..1000 {
                    child.mark_captured();
                    assert!(ptr::eq(child.up().unwrap(), parent));
                }
            });
        });
        assert_eq!(child.marks(), 3);
        assert!(ptr::eq(child.up().unwrap(), parent));
    }

    #[test]
    fn union_header_uses_written_leaves_when_flattening_changes_capacity() {
        let mut arena = Arena::new();
        let sets = vec![vec![(1, 10)], vec![(2, 20)], vec![(3, 30)]];
        let a = build(&mut arena, &sets);
        let b = build(&mut arena, &[vec![(2, 99)]]);
        let capacity = leaf_count(a) + leaf_count(b);
        assert_eq!(capacity, 4);
        // a second arena stands for the other worker
        let mut worker = Arena::new();
        #[cfg(feature = "stats2")]
        let bytes_before = arena.stats.bytes[Stat::AttrsUpd as usize];
        let out = arena.alloc_layers([a, b], Stat::AttrsUpd, || {
            worker.flat(a);
        });
        // before any traversal, which would read uninitialized slots
        assert_eq!(out.leaves, 2);
        assert_eq!(observed(out), vec![(1, 10), (2, 99), (3, 30)]);
        #[cfg(feature = "stats2")]
        {
            assert_eq!(
                arena.stats.bytes[Stat::AttrsUpd as usize] - bytes_before,
                AttrsObj::union_bytes(capacity) as u64
            );
            assert_eq!(out.initialized_bytes(), AttrsObj::union_bytes(2));
        }
    }

    /// A union of up to `MAX_LEAVES` sets with any overlap, against a fold of
    /// the same sets: iteration, the flat copy and lookup all give the fold.
    #[hegel::test(test_cases = 500)]
    fn a_union_reads_like_a_fold(tc: hegel::TestCase) {
        let syms = || gs::btree_sets(gs::integers::<u32>().max_value(19)).max_size(12);
        let leaves = tc.draw(gs::vecs(syms()).min_size(1).max_size(MAX_LEAVES as usize));
        let sets: Vec<Vec<(u32, i64)>> = leaves
            .iter()
            .enumerate()
            .map(|(leaf, syms)| {
                syms.iter()
                    .map(|s| (*s, (leaf * 1000 + *s as usize) as i64))
                    .collect()
            })
            .collect();
        let mut arena = Arena::new();
        let a = build(&mut arena, &sets);
        let want = reference(&sets);
        assert_eq!(observed(a), want);
        assert_eq!(a.len(), want.len());
        for sym in 0..21 {
            let got = a.get(Sym(sym)).map(|e| e.cell.get().imm_int_value());
            let want = want.iter().find(|(s, _)| *s == sym).map(|(_, v)| *v);
            assert_eq!(got, want, "lookup of {sym}");
        }
        let flat = arena.flat(a);
        assert_eq!(observed(flat), want);
        assert_eq!(flat.len_raw() as usize, want.len());
    }
}

#[cfg(test)]
mod alloc_tests {
    use super::*;

    #[test]
    fn a_list_too_long_to_address_has_no_size() {
        assert_eq!(Arena::list_bytes(0), Some(size_of::<ListObj>()));
        assert_eq!(
            Arena::list_bytes(3),
            Some(size_of::<ListObj>() + 3 * size_of::<Cell>())
        );
        assert_eq!(Arena::list_bytes(u32::MAX as usize + 1), None);
        assert_eq!(Arena::list_bytes(i64::MAX as usize), None);
    }

    #[test]
    fn a_full_string_table_records_no_more_but_still_shares() {
        let mut arena = Arena::new();
        let first = arena.mk_string(b"");
        for i in 1..STRINGS_CAP + 10 {
            arena.mk_string(format!("s{i}").as_bytes());
        }
        assert_eq!(arena.strings.len(), STRINGS_CAP);
        assert_eq!(arena.mk_string(b""), first);
        let late = format!("s{}", STRINGS_CAP + 5);
        let w = arena.mk_string(late.as_bytes());
        assert_eq!(w.as_string().unwrap().bytes, late.as_bytes());
    }

    #[test]
    fn a_static_slice_is_interned_without_a_copy() {
        let mut arena = Arena::new();
        let whole = arena.intern_bytes(b"hello world").bytes;
        let i = arena.intern_static(&whole[6..]);
        assert_eq!(i.bytes.as_ptr(), whole[6..].as_ptr());
        assert_eq!(
            arena.intern_bytes(b"world").bytes.as_ptr(),
            i.bytes.as_ptr()
        );
    }

    #[test]
    fn a_speculated_thunk_is_forced_but_not_demanded() {
        let mut arena = Arena::new();
        let t = arena.mk_thunk_app(Word::NULL, Word::imm_int(1));
        let st = t.thunk_state_cell();
        assert!(t.thunk_unforced(st.get()));
        assert!(!t.thunk_speculated(st.get()));
        let done = t.thunk_finish(Word::imm_int(7), false);
        assert!(!t.thunk_unforced(done));
        assert!(t.thunk_speculated(done));
        assert_eq!(t.thunk_value(done).imm_int_value(), 7);
        let done = t.thunk_finish(Word::imm_int(7), true);
        assert!(!t.thunk_unforced(done));
        assert!(!t.thunk_speculated(done));
    }
}

#[cfg(test)]
mod layout {
    use super::*;

    /// `sym`, for a profile frame, must stay free: it sits in the padding
    /// after `arity`, and every primop is one of these.
    #[test]
    fn a_primop_pays_nothing_for_its_symbol() {
        assert_eq!(size_of::<PrimOpObj>(), 32);
    }
}
