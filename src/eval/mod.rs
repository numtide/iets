//! Tree-walking evaluator over the resolved IR.

pub mod coerce;
pub mod error;
pub mod report;
pub mod search_path;

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::ptr;
use std::str::from_utf8;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use std::{fs, io, mem};

pub(crate) use error::{Detail, HeapEnv};
pub use error::{Error, ErrorKind, EvalResult, Frame, Pos};

use crate::build::outputs::Pulled;
use crate::build::realise::{self, Realiser};
use crate::builtins::derivation::DrvState;
use crate::builtins::{self, store_hooks};
use crate::compile::cache::{self, IrCache};
use crate::compile::ir::{
    AttrElemIr, AttrsIr, BindIr, BindScope, Ir, IrRef, LambdaIr, LetIr, ParamIr, SelectIr,
};
use crate::compile::{self, Compiler, Globals};
use crate::events::{self, Field, Group};
use crate::lint::allow::Allows;
use crate::lint::coerce::{or_non_attrs, read_through_copy};
use crate::lint::{self, Diag, Lints, purity};
use crate::parallel::shared::{ArenaUse, Counts, Files, SharedMap, SymWords, Totals};
use crate::profile::{self, Stack};
use crate::remote::worker::{Options, Transport};
use crate::runtime::arena::{self, STAT_NAMES, Stat};
#[cfg(feature = "stats2")]
use crate::runtime::census;
use crate::runtime::{
    Arena, AttrsObj, Cell, Ctx, EnvObj, Kind, ListObj, MAX_LEAVES, StringObj, ThunkObj, UNION_MIN,
    Value, ValueType, Word, ctx_to_arena, leaf_count,
};
use crate::session::Session;
use crate::source::LazyStore;
use crate::store::locate;
use crate::store::narinfo::Fetched;
use crate::store::path::{StorePath, split_store_path, store_dir};
use crate::store::source::{SourceOrigin, SrcPath};
use crate::syntax::ast::{Ast, FileId};
use crate::syntax::symbol::{FxHashMap, FxHashSet, Interner, Sym};
use crate::trace::{self, Trace, store};
use crate::{argv, config, parallel, syntax};

#[cfg(not(target_os = "wasi"))]
pub const MAX_CALL_DEPTH: u32 = 10000;
/// A page cannot set the stack of WebAssembly, and what runs out of it ends
/// the instance: stop while that can still be an error. This value holds in
/// the web workers of Firefox 158 and Chromium 156 with the most stack that
/// parsing, `fromJSON` or a regex can add at the limit. Chromium trapped at
/// 1250. On this target `deeper` counts more than calls, so plain recursion
/// stops at about 250 Nix calls.
#[cfg(target_os = "wasi")]
pub const MAX_CALL_DEPTH: u32 = 1000;

/// Virtual path prefix for the embedded corepkgs (`<nix/fetchurl.nix>`).
pub struct CorePkgs;
impl CorePkgs {
    pub const PREFIX: &[u8] = b"/__corepkgs__/";
}

pub struct FileInfo {
    #[cfg(feature = "stats2")]
    census_id: usize,
    pub path: Vec<u8>,
    pub base: u32,
    pub line_starts: Vec<u32>,
    /// The `# iets: allow` lines, set once the file is parsed or its IR
    /// cache entry loaded, before any of its IR runs.
    allows: OnceLock<Allows>,
    /// The source and its tree, read and parsed again for the first finding
    /// in the file (`lint::site`).
    parsed: OnceLock<Option<(Vec<u8>, Ast)>>,
    /// The source of a text that is not a file (`-E`, `--arg`, the
    /// embedded corepkgs), all small, for an error's source lines.
    pub(crate) text: Option<Box<[u8]>>,
    /// The CRC-32 of the source the evaluation read, to know a second read
    /// of the file for its report or a lint's site is that source.
    crc: u32,
    /// Which file on disk the evaluation read (`sys::fs::opened_id`), so
    /// that a second read of another file, a link swapped in, is not that
    /// source: the CRC is no secret, and a swap can be made to match it.
    pub(crate) disk_id: Option<(u64, u64)>,
}

impl FileInfo {
    pub(crate) fn new(path: Vec<u8>, src: &[u8], base: u32) -> FileInfo {
        FileInfo {
            #[cfg(feature = "stats2")]
            census_id: census::next_file_id(),
            path,
            base,
            line_starts: FileInfo::line_table(src),
            allows: OnceLock::new(),
            parsed: OnceLock::new(),
            text: None,
            crc: crc32fast::hash(src),
            disk_id: None,
        }
    }

    /// The offset of each line's first byte in `src`.
    pub fn line_table(src: &[u8]) -> Vec<u32> {
        newline_starts(src).unwrap_or_else(|| syntax::line_starts(src))
    }

    /// Whether `src`, read again from the file `disk_id`, is the source the
    /// evaluation read: a file changed since, even to text of the same
    /// lines, is not, nor is another file in its place.
    pub(crate) fn holds(&self, src: &[u8], disk_id: Option<(u64, u64)>) -> bool {
        self.disk_id.is_none_or(|d| disk_id == Some(d)) && crc32fast::hash(src) == self.crc
    }

    /// Every compile of one path sees the same source, so a second set
    /// (a helper fiber compiling the file again) carries the same table.
    pub fn set_allows(&self, allows: Allows) {
        let _ = self.allows.set(allows);
    }

    #[inline]
    pub fn allows(&self) -> &Allows {
        self.allows.get().unwrap_or(Allows::EMPTY)
    }

    /// The source `read` gives and its tree; `None` when there is no source
    /// to read or it does not parse.
    pub fn parsed(&self, read: impl FnOnce() -> Option<Vec<u8>>) -> Option<&(Vec<u8>, Ast)> {
        let parse = || {
            let src = read()?;
            let ast = syntax::parse(&src, FileId(0), &mut Interner::new()).ok()?;
            Some((src, ast))
        };
        self.parsed.get_or_init(parse).as_ref()
    }

    /// 1-based line and column of a byte offset.
    pub fn line_col(&self, offset: u32) -> (u32, u32) {
        let line = match self.line_starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i - 1,
        };
        (line as u32 + 1, offset - self.line_starts[line] + 1)
    }
}

/// `syntax::line_starts` for a source with no `\r`, or `None` if it has
/// one. One pass in 64-byte blocks, each compared into a bit mask: a
/// `memchr` call per line, after a scan for `\r`, cost twice as much.
fn newline_starts(src: &[u8]) -> Option<Vec<u32>> {
    let mut starts = Vec::with_capacity(src.len() / 32 + 2);
    starts.push(0u32);
    let (blocks, rest) = src.as_chunks::<64>();
    let mut off = 0u32;
    for b in blocks {
        let (mut nl, r) = masks64(b);
        if r {
            return None;
        }
        while nl != 0 {
            starts.push(off + nl.trailing_zeros() + 1);
            nl &= nl - 1;
        }
        off += 64;
    }
    for (k, &c) in rest.iter().enumerate() {
        match c {
            b'\n' => starts.push(off + k as u32 + 1),
            b'\r' => return None,
            _ => {}
        }
    }
    Some(starts)
}

/// The newline positions and whether the block needs CR-aware handling.
#[cfg(target_arch = "x86_64")]
#[inline]
fn masks64(b: &[u8; 64]) -> (u64, bool) {
    let mut nl = 0u64;
    // SAFETY: SSE2 is part of x86_64, and each load reads 16 bytes of `b`.
    unsafe {
        let (n, r) = (_mm_set1_epi8(b'\n' as i8), _mm_set1_epi8(b'\r' as i8));
        let mut cr = _mm_setzero_si128();
        for i in 0..4 {
            let v = _mm_loadu_si128(b.as_ptr().add(16 * i).cast::<__m128i>());
            nl |= u64::from(_mm_movemask_epi8(_mm_cmpeq_epi8(v, n)) as u16) << (16 * i);
            cr = _mm_or_si128(cr, _mm_cmpeq_epi8(v, r));
        }
        (nl, _mm_movemask_epi8(cr) != 0)
    }
}

/// As on x86_64, with NEON. NEON has no movemask: each compare is anded
/// with its lane's bit, and three pairwise adds fold 64 lanes into 8 bytes.
/// The loop of `masks64_scalar` vectorizes to 8-byte compares here and ran
/// at 2.8 GB/s on hackage-packages.nix, this at 7.2 (Apple M4).
#[cfg(target_arch = "aarch64")]
#[inline]
fn masks64(b: &[u8; 64]) -> (u64, bool) {
    // SAFETY: NEON is part of aarch64, and the load reads the 64 bytes of `b`.
    unsafe {
        let v = vld1q_u8_x4(b.as_ptr());
        let (n, r) = (vdupq_n_u8(b'\n'), vdupq_n_u8(b'\r'));
        let nl = bits64([
            vceqq_u8(v.0, n),
            vceqq_u8(v.1, n),
            vceqq_u8(v.2, n),
            vceqq_u8(v.3, n),
        ]);
        let cr = vorrq_u8(
            vorrq_u8(vceqq_u8(v.0, r), vceqq_u8(v.1, r)),
            vorrq_u8(vceqq_u8(v.2, r), vceqq_u8(v.3, r)),
        );
        (nl, vmaxvq_u8(cr) != 0)
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
fn masks64(b: &[u8; 64]) -> (u64, bool) {
    masks64_scalar(b)
}

/// The 64 lanes of four compares, 0xff or 0, as the bits of a `u64`.
#[cfg(target_arch = "aarch64")]
#[inline]
fn bits64(m: [uint8x16_t; 4]) -> u64 {
    // SAFETY: NEON is part of aarch64, and the load reads the 16 bytes of `w`.
    unsafe {
        let w = vld1q_u8([1u8, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128].as_ptr());
        let lo = vpaddq_u8(vandq_u8(m[0], w), vandq_u8(m[1], w));
        let hi = vpaddq_u8(vandq_u8(m[2], w), vandq_u8(m[3], w));
        let m = vpaddq_u8(lo, hi);
        vgetq_lane_u64::<0>(vreinterpretq_u64_u8(vpaddq_u8(m, m)))
    }
}

/// `masks64` a byte at a time: the other targets', and the tests' reference.
#[cfg(any(test, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
#[inline]
fn masks64_scalar(b: &[u8; 64]) -> (u64, bool) {
    let (mut nl, mut cr) = (0u64, false);
    for (j, &c) in b.iter().enumerate() {
        nl |= u64::from(c == b'\n') << j;
        cr |= c == b'\r';
    }
    (nl, cr)
}

/// The symbols Nix 2.36.0 creates before any other, in its order
/// (eval.hh, `StaticEvalSymbols::preallocate`). A set's attributes are in
/// symbol order, and `==` on two sets compares them in that order, so
/// which of a differing and a throwing attribute it meets first depends on
/// it: `{ a = 1; meta = throw "t"; } == { a = 2; meta = 1; }` throws in
/// Nix. The names must stay first and in this order.
const NIX_STATIC_SYMBOLS: [&[u8]; 53] = [
    b"<with>",
    b"outPath",
    b"drvPath",
    b"type",
    b"meta",
    b"name",
    b"value",
    b"system",
    b"__overrides",
    b"outputs",
    b"outputName",
    b"__ignoreNulls",
    b"file",
    b"line",
    b"column",
    b"__functor",
    b"__toString",
    b"right",
    b"wrong",
    b"__structuredAttrs",
    b"__json",
    b"allowedReferences",
    b"allowedRequisites",
    b"disallowedReferences",
    b"disallowedRequisites",
    b"maxSize",
    b"maxClosureSize",
    b"builder",
    b"args",
    b"__contentAddressed",
    b"__impure",
    b"outputHash",
    b"outputHashAlgo",
    b"outputHashMode",
    b"recurseForDerivations",
    b"description",
    b"self",
    b"",
    b"startSet",
    b"operator",
    b"key",
    b"path",
    b"prefix",
    b"outputSpecified",
    b"requiredSystemFeatures",
    b"__sub",
    b"__lessThan",
    b"__mul",
    b"__div",
    b"or",
    b"__findFile",
    b"__nixPath",
    b"body",
];

/// Interned symbols the evaluator needs by name.
#[derive(Clone)]
pub struct WellKnown {
    pub out_path: Sym,
    pub rev_count: Sym,
    pub drv_path: Sym,
    pub type_: Sym,
    pub functor: Sym,
    pub to_string: Sym,
    pub name: Sym,
    pub value: Sym,
    pub file: Sym,
    pub line: Sym,
    pub column: Sym,
    pub success: Sym,
    pub right: Sym,
    pub wrong: Sym,
    pub version: Sym,
    pub path: Sym,
    pub prefix: Sym,
}

/// Clone gives a fiber its own evaluator: shared tables by handle, a
/// fresh arena, private counters (see docs/explanation/evaluation.md).
#[derive(Clone)]
pub struct Evaluator {
    pub(crate) arena: Arena,
    pub interner: Interner,
    /// The symbol prefix every evaluator with these builtins starts with.
    initial_symbols: usize,
    pub files: Files,
    pub globals: Globals,
    pub root_env: &'static EnvObj,
    /// Resolved path -> lazy import thunk (`parallel::import_thunk`).
    import_cache: SharedMap<Vec<u8>, Word>,
    /// The same thunks by the path `import` was given, as eval.cc's
    /// `importResolutionCache`: a file imported from many places is
    /// resolved once, not stat'ed again on every call. Only a resolution
    /// that succeeded is kept.
    import_by_given: SharedMap<Vec<u8>, Word>,
    /// `(prefix, path)` entries, `-I` first then `NIX_PATH`.
    search_path: Vec<(Vec<u8>, Vec<u8>)>,
    pub call_depth: u32,
    /// The `tryEval` calls this fiber is inside. An error they catch is
    /// never shown, so it leaves no frames (`Evaluator::frame`).
    pub(crate) try_depth: u32,
    /// `__toString` calls this fiber made coercing a value, for
    /// `derivationStrict` to tell which attributes ran one.
    pub to_string_calls: u32,
    /// `MAX_CALL_DEPTH`, or 0 in a profiled run: the call path's one
    /// compare picks the profiled copy.
    call_limit: u32,
    pub s: WellKnown,
    pub builtins_word: Word,
    /// Store path prefix, for `builtins.storeDir` and store path checks.
    pub store_dir: Vec<u8>,
    current_system: &'static str,
    pub nr_thunks: u64,
    pub nr_function_calls: u64,
    conditional_set: Option<(&'static LambdaIr, IrRef)>,
    pub nr_store_adds: u64,
    pub t_compile: Duration,
    /// Where `drv.nr_derivations`, and with `IETS_STATS` those counters, go
    /// when this fiber finishes a task. Shared, so a count covers every fiber.
    totals: Arc<Totals>,
    /// `IETS_STATS`: a stats line will read the arena totals and the
    /// counters, so a switch folds them. Nothing else does, so a normal run
    /// skips the fold (`fold_counters` keeps the derivations).
    fold_arenas: bool,
    /// One shared context-free string per symbol, made on first use.
    sym_strings: SymWords,
    /// Source path -> virtual store path, like Nix's `srcToStore`.
    pub src_to_store: SharedMap<Vec<u8>, &'static [u8]>,
    /// Every store path this evaluation added or a fetch found on disk: the
    /// paths a pure evaluation may read (eval.cc:allowPath).
    pub known: SharedMap<StorePath, Known>,
    /// Locked `narHash` -> flake input name, from the lock file, for messages
    /// about an input that must be fetched.
    pub input_names: SharedMap<String, String>,
    /// Project marker path -> present, for `lint::purity`: every path a
    /// derivation holds walks its ancestors, which repeat across derivations.
    pub project_markers: SharedMap<Vec<u8>, bool>,
    /// Lint levels (docs/reference/lints.md).
    lint_config: lint::Config,
    /// `project_dir`, found once: the lint roots do not change, and each
    /// error's report asks.
    pub(crate) project_dir: OnceLock<Option<Vec<u8>>>,
    pub(crate) lint_enabled: lint::allow::Mask,
    /// The warnings emitted so far.
    pub lints: Lints,
    pub drv: DrvState,
    /// Import-from-derivation builds.
    pub realise: Realiser,
    pub par: parallel::Ctx,
    /// This fiber's shadow stack for the sampled profile.
    prof: Stack,
    /// Read-set recorder for the tracing cache; off unless the run has an entry to write.
    trace: Trace,
    /// Compiled-IR cache for imported files; `None` when disabled.
    ir_cache: Option<Arc<IrCache>>,
    /// The eval store, opened on the first flake input that is missing from it
    /// (`crate::source`).
    pub store: LazyStore,
    /// `==` by Nix's exact rules, not by the shortcut that two equal forced
    /// values are equal. Only the eval fuzz target turns it on, to tell that
    /// known divergence from others (docs/reference/divergences.md).
    #[doc(hidden)]
    pub nix_eq: bool,
    /// `pure-eval` (docs/reference/settings.md).
    pure: bool,
    /// `restrict-eval` (eval.cc:EvalState::checkSourcePath / checkURI).
    restrict_eval: bool,
    /// `allowed-uris` prefixes enforced when `restrict_eval` is true.
    allowed_uris: Arc<[String]>,
    /// `EvalConfig::allowed_roots`.
    roots: Arc<[Root]>,
    /// Paths [`Evaluator::beneath_root`] proved, true when with the last
    /// link followed.
    beneath: SharedMap<Vec<u8>, bool>,
    /// The session this evaluator was made in: its settings and its log.
    /// A field, not a thread-local lookup, because the fan-out checks read
    /// it on the hot path (docs/reference/library.md).
    session: Arc<Session>,
}

/// A position in a record, `file:line:column`, the way an error names one.
pub enum At<'a> {
    Known(&'a [u8], u32, u32),
    None,
}

impl Field for At<'_> {
    fn write(self, out: &mut Vec<u8>) {
        let start = out.len();
        match self {
            At::Known(file, line, col) => {
                out.extend_from_slice(file);
                for n in [line, col] {
                    out.push(b':');
                    events::push_u64(out, n as u64);
                }
            }
            At::None => out.extend_from_slice("«none»".as_bytes()),
        }
        events::quote_in_place(out, start);
    }
}

/// What an evaluation knows about one store path.
#[derive(Clone, Default)]
pub struct Known {
    /// Where the content lives when this evaluation added the path; `None`
    /// for a path that is simply on disk.
    pub origin: Option<SourceOrigin>,
    /// The lock node name when the path is the flake root or a locked input:
    /// a tree whose files are the user's or an input's (lint scope) and whose
    /// paths are not re-copies.
    pub flake: Option<String>,
    /// Copied from a local path by this evaluation (`read-through-copy`).
    pub copy: bool,
    /// The tree of the flake on the command line. A fetch from the local
    /// file system reads below its directory through this copy
    /// (`builtins::store_hooks::local_source`).
    pub root: bool,
    /// From `builtins.fetchClosure`: a build sends it to a store that lacks it.
    pub fetched: Option<Arc<Fetched>>,
    /// A realised output read from the outputs cache. Not an origin: the
    /// builder has it, so no upload ships it.
    pub pulled: Option<Arc<Pulled>>,
    /// The reference the tree was fetched from (`source::shown_ref`), for
    /// the sources an error names.
    pub from: Option<Arc<str>>,
}

impl SharedMap<StorePath, Known> {
    pub fn origin(&self, p: &StorePath) -> Option<SourceOrigin> {
        self.lock().get(p)?.origin.clone()
    }

    /// Where a read under `p` goes instead of the store. The flag is true for
    /// a copied output.
    pub fn at(&self, p: &StorePath) -> Option<(SrcPath, bool)> {
        let t = self.lock();
        let k = t.get(p)?;
        match (&k.origin, &k.pulled) {
            (Some(o), _) => Some((o.at.clone(), false)),
            (None, Some(p)) => Some((SrcPath::fs(p.root.clone(), None), true)),
            (None, None) => None,
        }
    }

    /// The copy reads under `p` go to.
    pub fn pulled(&self, p: &StorePath) -> Option<Arc<Pulled>> {
        self.lock().get(p)?.pulled.clone()
    }

    pub fn add_pulled(&self, p: StorePath, pulled: Arc<Pulled>) {
        self.lock().entry(p).or_default().pulled = Some(pulled);
    }

    pub fn add(&self, p: StorePath, o: SourceOrigin) {
        self.lock().entry(p).or_default().origin = Some(o);
    }

    /// A path that is simply on disk: pure evaluation may read it.
    pub fn add_on_disk(&self, p: StorePath) {
        self.lock().entry(p).or_default();
    }

    pub fn add_fetched(&self, p: StorePath, f: Arc<Fetched>) {
        self.lock().entry(p).or_default().fetched = Some(f);
    }

    pub fn all_fetched(&self) -> HashMap<StorePath, Arc<Fetched>> {
        (self.lock().iter())
            .filter_map(|(p, k)| k.fetched.clone().map(|v| (p.clone(), v)))
            .collect()
    }

    pub fn fetched(&self, p: &StorePath) -> Option<Arc<Fetched>> {
        self.lock().get(p)?.fetched.clone()
    }

    pub fn add_copy(&self, p: StorePath, o: SourceOrigin) {
        let mut t = self.lock();
        let k = t.entry(p).or_default();
        k.origin = Some(o);
        k.copy = true;
    }

    /// The length of the `/nix/store/<base>` prefix of `path` and what the
    /// table has for that store path.
    pub fn under(&self, path: &[u8]) -> Option<(usize, Known)> {
        let (base, rest) = split_store_path(path)?;
        let sp = StorePath::from_base_name(from_utf8(base).ok()?).ok()?;
        Some((path.len() - rest.len(), self.get(&sp)?))
    }

    /// Records where `p` was fetched from, when its entry has no record
    /// yet. It adds no entry: an entry makes a path readable under
    /// pure-eval.
    pub fn set_from(&self, p: &StorePath, from: String) {
        if let Some(k) = self.lock().get_mut(p) {
            k.from.get_or_insert_with(|| from.into());
        }
    }

    /// The root is named before any input is fetched and keeps its name.
    pub fn name_flake(&self, p: &StorePath, name: String) {
        if let Some(k) = self.lock().get_mut(p) {
            k.flake.get_or_insert(name);
        }
    }

    pub fn mark_root(&self, p: &StorePath) {
        if let Some(k) = self.lock().get_mut(p) {
            k.root = true;
        }
    }

    /// The root tree and the local directory it stands for.
    pub fn root_tree(&self) -> Option<(StorePath, PathBuf)> {
        let t = self.lock();
        let (p, k) = t.iter().find(|(_, k)| k.root)?;
        let dir = k.origin.as_ref()?.at.local()?;
        Some((p.clone(), dir))
    }

    /// The locked trees no local directory stands for, by lock node name.
    pub fn inputs(&self) -> Vec<(StorePath, String)> {
        self.lock()
            .iter()
            .filter(|(_, k)| k.origin.as_ref().and_then(|o| o.at.local()).is_none())
            .filter_map(|(p, k)| k.flake.clone().map(|v| (p.clone(), v)))
            .collect()
    }

    /// Every source this evaluation added to the (virtual) store and where its content is.
    pub fn origins(&self) -> HashMap<StorePath, SourceOrigin> {
        self.lock()
            .iter()
            .filter_map(|(p, k)| k.origin.clone().map(|v| (p.clone(), v)))
            .collect()
    }
}

macro_rules! bail {
    ($kind:expr, $pos:expr, $($arg:tt)*) => {
        return Err($crate::eval::Error::boxed_fmt($kind, format_args!($($arg)*), $pos))
    };
}
use crate::sys;
use crate::trace::Kind as FileKind;
pub(crate) use bail;
#[cfg(target_arch = "aarch64")]
use std::arch::aarch64::{
    uint8x16_t, vandq_u8, vceqq_u8, vdupq_n_u8, vgetq_lane_u64, vld1q_u8, vld1q_u8_x4, vmaxvq_u8,
    vorrq_u8, vpaddq_u8, vreinterpretq_u64_u8,
};
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
    _mm_setzero_si128,
};
use std::hint;

/// Binds a handler's node: `eval` dispatches on the variant, so no other
/// reaches the handler.
macro_rules! node {
    ($pat:pat = $ir:expr) => {
        let $pat = $ir else {
            // SAFETY: see above.
            unsafe { hint::unreachable_unchecked() }
        };
    };
}

/// Everything fixed before evaluation starts. A field set after `try_run` clones
/// the evaluator is one fiber's alone, so there is no setter (docs/explanation/evaluation.md).
///
/// ```compile_fail
/// let mut ev = iets::eval::Evaluator::new();
/// ev.pure = true;
/// ```
#[derive(Clone)]
pub struct EvalConfig {
    system: &'static str,
    pure: bool,
    restrict_eval: bool,
    allowed_uris: Vec<String>,
    project_root: Option<Vec<u8>>,
    /// [`EvalConfig::allowed_roots`], computed once so that the tracing-cache
    /// key and the evaluator agree. The setters it depends on clear it.
    allowed_roots: OnceLock<Vec<Vec<u8>>>,
    session: Arc<Session>,
    search_path: Vec<(Vec<u8>, Vec<u8>)>,
    lints: lint::Config,
    ir_cache: Option<Arc<IrCache>>,
    keep_aterm: bool,
    drv_source: bool,
    keep_site: bool,
    dump_dir: Option<PathBuf>,
    trace: bool,
    trace_store: Option<store::Store>,
    builds: bool,
    builder: realise::Builder,
    builder_options: Option<Options>,
}

impl Default for EvalConfig {
    /// In the session this thread entered (docs/reference/library.md).
    fn default() -> EvalConfig {
        EvalConfig {
            system: config::DEFAULT_SYSTEM,
            pure: false,
            restrict_eval: false,
            allowed_uris: Vec::new(),
            project_root: None,
            allowed_roots: OnceLock::new(),
            session: Session::current(),
            search_path: Vec::new(),
            lints: Default::default(),
            ir_cache: None,
            keep_aterm: true,
            drv_source: false,
            keep_site: true,
            dump_dir: None,
            trace: false,
            trace_store: None,
            builds: false,
            builder: realise::Builder::Configured,
            builder_options: None,
        }
    }
}

fn prefetch_store_entries(entries: &[(Vec<u8>, Vec<u8>)], session: &Arc<Session>) {
    for (_, p) in entries {
        if let Some((base, _)) = split_store_path(p)
            && let Ok(s) = str::from_utf8(base)
            && let Ok(sp) = StorePath::from_base_name(s)
        {
            locate::prefetch_references(sp, session.clone());
        }
    }
}

impl EvalConfig {
    pub fn new() -> EvalConfig {
        EvalConfig::default()
    }

    pub fn system(mut self, system: &str) -> EvalConfig {
        if system != self.system {
            self.system = Box::leak(system.into());
        }
        self
    }

    /// `pure-eval` (docs/reference/settings.md).
    pub fn pure(mut self, pure: bool) -> EvalConfig {
        self.pure = pure;
        self.allowed_roots.take();
        self
    }

    /// The value [`EvalConfig::pure`] settled on. The tracing-cache key needs
    /// it, because the flag of a frontend is not the whole answer.
    pub fn is_pure(&self) -> bool {
        self.pure
    }

    pub fn restrict_eval(mut self, restrict: bool) -> EvalConfig {
        self.restrict_eval = restrict;
        self.allowed_roots.take();
        self
    }

    pub fn is_restrict_eval(&self) -> bool {
        self.restrict_eval
    }

    pub fn allowed_uris(mut self, uris: Vec<String>) -> EvalConfig {
        self.allowed_uris = uris;
        self
    }

    pub fn configured_allowed_uris(&self) -> &[String] {
        &self.allowed_uris
    }

    /// The directories a confined evaluation may read, besides store paths.
    /// Under `pure-eval`: the project root, so a checkout without a flake
    /// evaluates (docs/explanation/flakes-and-sources.md). Under
    /// `restrict-eval`: the local `-I` / `NIX_PATH` entries, as written and
    /// with symlinks resolved. With both: none, because `pure-eval` clears
    /// the search path.
    pub(crate) fn allowed_roots(&self) -> &[Vec<u8>] {
        self.allowed_roots
            .get_or_init(|| self.compute_allowed_roots())
    }

    fn compute_allowed_roots(&self) -> Vec<Vec<u8>> {
        let mut roots = Vec::new();
        match (self.pure, self.restrict_eval) {
            (true, false) => roots.extend(self.project_root.clone()),
            (false, true) => {
                for (_, p) in &self.search_path {
                    if search_path::is_url(p) || !p.starts_with(b"/") {
                        continue;
                    }
                    let lexical = compile::canon_path(p);
                    let real = sys::fs::canonicalize(&sys::path_from_internal(&lexical))
                        .map(|r| sys::path_to_internal(&r));
                    roots.push(lexical);
                    if let Ok(real) = real
                        && !roots.contains(&real)
                    {
                        roots.push(real);
                    }
                }
            }
            _ => {}
        }
        roots
    }

    pub fn configured_project_root(&self) -> Option<&[u8]> {
        self.project_root.as_deref()
    }

    /// The project a pure evaluation may read below, with no flake
    /// (`crate::project`). The path must be absolute and hold no trailing
    /// slash, as `crate::project::find` returns it.
    pub fn project_root(mut self, root: Option<Vec<u8>>) -> EvalConfig {
        self.project_root = root;
        self.allowed_roots.take();
        self
    }

    /// A host that keeps one session per evaluator needs no thread-local
    /// at all (docs/reference/library.md).
    pub fn session(mut self, session: Arc<Session>) -> EvalConfig {
        self.session = session;
        self
    }

    /// `(prefix, path)` entries, `-I` first then `NIX_PATH`.
    pub fn search_path(mut self, entries: Vec<(Vec<u8>, Vec<u8>)>) -> EvalConfig {
        self.search_path = entries;
        self.allowed_roots.take();
        self
    }

    pub fn lints(mut self, config: lint::Config) -> EvalConfig {
        self.lints = config;
        self
    }

    pub(crate) fn configured_search_path(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.search_path
    }

    pub(crate) fn configured_lints(&self) -> &lint::Config {
        &self.lints
    }

    pub fn lint_root(mut self, dir: &[u8]) -> EvalConfig {
        self.lints.add_root(dir);
        self
    }

    /// Compiled-IR cache for imported files; `None` when disabled.
    pub fn ir_cache(mut self, cache: Option<Arc<IrCache>>) -> EvalConfig {
        self.ir_cache = cache;
        self
    }

    /// Build what an import from derivation needs (`build::realise`). Off,
    /// only an output already in the store is read.
    pub fn builds(mut self, on: bool) -> EvalConfig {
        self.builds = on;
        self
    }

    /// `--builder`. `None` falls back to the `builder` setting, then to
    /// nix.conf's `store`.
    pub fn builder(mut self, url: Option<String>) -> EvalConfig {
        self.builder = url.map_or(realise::Builder::Configured, realise::Builder::Url);
        self
    }

    /// The command's own store as the builder, with every parameter of its
    /// URL.
    pub fn builder_transport(mut self, transport: Transport) -> EvalConfig {
        self.builder = realise::Builder::Transport(transport);
        self
    }

    /// The command's `SetOptions`, so an import builds with the same
    /// settings as its roots. `None` takes them from nix.conf.
    pub fn builder_options(mut self, options: Option<Options>) -> EvalConfig {
        self.builder_options = options;
        self
    }

    /// Keep the ATerm text of every derivation for instantiation, the
    /// cache, `--dump-drvs` and `build`. Off for runs that only print
    /// paths: 331 MB on the outpaths chunk (docs/explanation/evaluation.md).
    pub fn keep_aterm(mut self, keep: bool) -> EvalConfig {
        self.keep_aterm = keep;
        self
    }

    /// Without `keep_aterm`: keep what each derivation was made of, so an
    /// import from derivation can render the ATerms it uploads
    /// (`builtins::derivation::materialize`).
    pub fn keep_drv_source(mut self, keep: bool) -> EvalConfig {
        self.drv_source = keep;
        self
    }

    /// Find each derivation's source position (`DrvInfo::pos`), which only
    /// build progress lines and `eval-jobs --provenance` show; the search
    /// walks the attributes of every derivation.
    pub fn keep_site(mut self, keep: bool) -> EvalConfig {
        self.keep_site = keep;
        self
    }

    /// `iets eval --dump-drvs DIR`: every created derivation is written as
    /// `DIR/<drv basename>` in ATerm form.
    pub fn dump_dir(mut self, dir: PathBuf) -> EvalConfig {
        self.dump_dir = Some(dir);
        self
    }

    /// Record the read set, for the tracing cache.
    pub fn trace(mut self, on: bool) -> EvalConfig {
        self.trace = on;
        self
    }

    /// `trace` for a run that has an entry in `store`. The store also
    /// keeps what follows from a revision (`source::scm::rev_count`).
    pub fn trace_in(mut self, store: Option<&store::Store>) -> EvalConfig {
        self.trace = store.is_some();
        self.trace_store = store.cloned();
        self
    }

    #[inline]
    pub fn current_system(&self) -> &'static str {
        self.system
    }

    /// The session the evaluator will adopt.
    pub fn configured_session(&self) -> &Arc<Session> {
        &self.session
    }

    /// Start the native store lookups shared by subsequent uses of this session.
    pub(crate) fn prefetch_search_path(&self) {
        if !self.pure {
            prefetch_store_entries(&self.search_path, &self.session);
        }
    }

    /// `system` and `pure-eval` shape the builtins, so they are fixed
    /// before `builtins::install` (docs/reference/settings.md).
    pub fn build(self) -> Evaluator {
        self.prefetch_search_path();
        // the evaluator's session, which a stats line reads too
        let fold_arenas = self.session.settings().stats >= 1;
        let mut arena = Arena::in_heap(self.session.heap.clone());
        let mut interner = Interner::in_heap(self.session.heap.clone());
        for name in NIX_STATIC_SYMBOLS {
            interner.intern(name);
        }
        let root_env = arena.alloc_env(None, 0);
        let s = WellKnown {
            out_path: interner.intern(b"outPath"),
            rev_count: interner.intern(b"revCount"),
            drv_path: interner.intern(b"drvPath"),
            type_: interner.intern(b"type"),
            functor: interner.intern(b"__functor"),
            to_string: interner.intern(b"__toString"),
            name: interner.intern(b"name"),
            value: interner.intern(b"value"),
            file: interner.intern(b"file"),
            line: interner.intern(b"line"),
            column: interner.intern(b"column"),
            success: interner.intern(b"success"),
            right: interner.intern(b"right"),
            wrong: interner.intern(b"wrong"),
            version: interner.intern(b"version"),
            path: interner.intern(b"path"),
            prefix: interner.intern(b"prefix"),
        };
        let roots = (self.allowed_roots().iter())
            .map(|path| Root {
                path: path.clone(),
                dir: OnceLock::new(),
            })
            .collect();
        let search_path = if self.pure {
            Vec::new()
        } else {
            self.search_path
        };
        let mut ev = Evaluator {
            arena,
            interner,
            initial_symbols: 0,
            files: Files::in_heap(self.session.heap.clone()),
            globals: Globals {
                table: FxHashMap::default(),
                builtins: None,
            },
            root_env,
            import_cache: Default::default(),
            import_by_given: Default::default(),
            // a pure evaluation keeps the empty one (eval.cc:EvalState)
            search_path,
            call_depth: 0,
            try_depth: 0,
            to_string_calls: 0,
            call_limit: if self.session.profile.on() {
                0
            } else {
                MAX_CALL_DEPTH
            },
            s,
            builtins_word: Word::NULL,
            store_dir: store_dir().as_bytes().to_vec(),
            current_system: self.system,
            nr_thunks: 0,
            nr_function_calls: 0,
            conditional_set: None,
            nr_store_adds: 0,
            t_compile: Duration::ZERO,
            totals: Default::default(),
            fold_arenas,
            sym_strings: SymWords::new(),
            src_to_store: Default::default(),
            known: Default::default(),
            input_names: Default::default(),
            project_markers: Default::default(),
            lint_enabled: self.lints.enabled_anywhere(),
            lint_config: self.lints,
            project_dir: OnceLock::new(),
            lints: Default::default(),
            drv: DrvState::new(
                self.keep_aterm,
                self.keep_site,
                self.dump_dir,
                self.drv_source,
            ),
            realise: Realiser::new(self.builds, self.builder, self.builder_options),
            par: Default::default(),
            prof: Default::default(),
            trace: if self.trace {
                Trace::enabled_in(self.trace_store)
            } else {
                Default::default()
            },
            ir_cache: self.ir_cache,
            store: Default::default(),
            nix_eq: false,
            pure: self.pure,
            restrict_eval: self.restrict_eval,
            allowed_uris: self.allowed_uris.into(),
            roots,
            beneath: Default::default(),
            session: self.session,
        };
        builtins::install(&mut ev);
        ev.initial_symbols = ev.interner.len();
        if ev.session.profile.on() {
            ev.prof = Stack::sampling();
            ev.session.profile.names(&ev.files, &ev.interner);
        }
        ev
    }
}

/// A directory a confined evaluation may read. [`Evaluator::beneath_root`]
/// opens `dir` on first use.
struct Root {
    path: Vec<u8>,
    dir: OnceLock<Option<fs::File>>,
}

/// Whether `path` is `root` or below it. A root of "/" holds every
/// absolute path.
fn under(path: &[u8], root: &[u8]) -> bool {
    let root: &[u8] = root.strip_suffix(b"/").unwrap_or(root);
    path.starts_with(root) && (path.len() == root.len() || path[root.len()] == b'/')
}

impl Evaluator {
    pub fn new() -> Evaluator {
        EvalConfig::new().build()
    }

    #[inline]
    pub fn pure(&self) -> bool {
        self.pure
    }

    #[inline]
    pub fn restrict_eval(&self) -> bool {
        self.restrict_eval
    }

    /// True when filesystem reads must stay within an allow list (`pure-eval`
    /// or `restrict-eval`).
    #[inline]
    pub fn confined(&self) -> bool {
        self.pure || self.restrict_eval
    }

    #[inline]
    pub fn allowed_uris(&self) -> &[String] {
        &self.allowed_uris
    }

    fn root_of(&self, path: &[u8]) -> Option<&Root> {
        self.roots.iter().find(|root| under(path, &root.path))
    }

    /// Whether `path` is an allowed root or below one
    /// (`EvalConfig::allowed_roots`).
    pub fn in_allowed_root(&self, path: &[u8]) -> bool {
        self.root_of(path).is_some()
    }

    /// Whether the kernel shows that `path`, in a root by its text, resolves
    /// inside it too (`sys::beneath`).
    pub fn beneath_root(&self, path: &[u8], follow: bool) -> bool {
        let Some(root) = self.root_of(path) else {
            return false;
        };
        if self.beneath.get(path).is_some_and(|full| full || !follow) {
            return true;
        }
        let dir =
            (root.dir).get_or_init(|| fs::File::open(sys::path_from_internal(&root.path)).ok());
        let at: &[u8] = root.path.strip_suffix(b"/").unwrap_or(&root.path);
        let rel = &path[at.len()..];
        let rel = rel.strip_prefix(b"/").unwrap_or(rel);
        let found = dir
            .as_ref()
            .and_then(|d| sys::beneath(d, &sys::path_from_internal(rel), follow));
        // a missing entry may yet appear as a link
        if found == Some(true) {
            self.beneath.insert(path.to_vec(), follow);
        }
        found.is_some()
    }

    #[inline]
    pub fn current_system(&self) -> &'static str {
        self.current_system
    }

    #[inline]
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    #[inline]
    pub fn search_path(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.search_path
    }

    #[inline]
    pub fn lint_config(&self) -> &lint::Config {
        &self.lint_config
    }

    #[inline]
    pub fn trace(&self) -> &Trace {
        &self.trace
    }

    /// Runs `f` with no lint and no read set: work the run did once already.
    pub(crate) fn muted<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let lints = mem::replace(&mut self.lint_enabled, 0);
        let trace = mem::take(&mut self.trace);
        let r = f(self);
        self.lint_enabled = lints;
        self.trace = trace;
        r
    }

    #[inline]
    pub fn ir_cache(&self) -> Option<&Arc<IrCache>> {
        self.ir_cache.as_ref()
    }

    /// Register a source file: only its path and line table are kept, so
    /// 40 MB of nixpkgs text does not stay resident. `disk_id` is which
    /// file on disk gave `src`.
    pub fn add_file(&mut self, path: &[u8], src: &[u8], disk_id: Option<(u64, u64)>) -> FileId {
        self.files.add(path, src, disk_id)
    }

    /// The file holding `pos` and the offset inside it.
    pub fn file_of(&self, pos: Pos) -> Option<(&FileInfo, u32)> {
        self.files.file_of(pos)
    }

    pub fn describe_pos(&self, pos: Pos) -> String {
        match self.file_of(pos) {
            Some((f, off)) => {
                let (l, c) = f.line_col(off);
                format!("{}:{}:{}", String::from_utf8_lossy(&f.path), l, c)
            }
            _ => "«none»".to_string(),
        }
    }

    /// Parse and compile a source text. `path` is the file name used for
    /// positions; `base_dir` resolves relative path literals.
    pub fn compile_source(
        &mut self,
        path: &[u8],
        src: impl AsRef<[u8]>,
        base_dir: &[u8],
        extra_scope: Option<&[Sym]>,
    ) -> EvalResult<IrRef> {
        let src = src.as_ref();
        let file = self.files.add_text(path, src);
        let lints = self.compile_lints(path);
        self.compile_source_inner(file, src, base_dir, extra_scope, Some(&lints))
            .map(|(ir, _, _)| ir)
    }

    /// `compile_source` for the file at `path`, without the IR cache.
    fn compile_path(
        &mut self,
        path: &[u8],
        src: Vec<u8>,
        disk_id: Option<(u64, u64)>,
        base_dir: &[u8],
        extra_scope: Option<&[Sym]>,
    ) -> EvalResult<IrRef> {
        let file = self.add_file(path, &src, disk_id);
        let lints = self.compile_lints(path);
        self.compile_source_inner(file, &src, base_dir, extra_scope, Some(&lints))
            .map(|(ir, _, _)| ir)
    }

    /// `compile_source` for an embedded source (corepkgs, `call-flake.nix`):
    /// never linted.
    pub fn compile_internal(&mut self, path: &[u8], src: &[u8]) -> EvalResult<IrRef> {
        let file = self.files.add_text(path, src);
        self.compile_source_inner(file, src, b"/", None, None)
            .map(|(ir, _, _)| ir)
    }

    /// `compile_source` plus whether to bypass the IR cache and the lint
    /// diagnostics, already reported.
    fn compile_source_inner(
        &mut self,
        file: FileId,
        src: &[u8],
        base_dir: &[u8],
        extra_scope: Option<&[Sym]>,
        lints: Option<&lint::Config>,
    ) -> EvalResult<(IrRef, bool, Vec<Diag>)> {
        let base = self.files[file.0 as usize].base;
        let ast = syntax::parse(src, file, &mut self.interner)
            .map_err(|e| Error::boxed(ErrorKind::Parse, e.msg, Pos(base + e.span.start)))?;
        let parsed = self.interner.file_symbols.as_ref().map_or(0, |s| s.len());
        self.files[file.0 as usize].set_allows(ast.allows.clone());
        let t0 = Instant::now();
        let before = self.arena.bytes_allocated;
        let mut c = Compiler::new(
            &ast,
            &mut self.arena,
            &mut self.interner,
            &self.globals,
            base,
            base_dir,
            lints,
        );
        let r = c.compile_root(extra_scope);
        let used_home = c.used_home.get();
        let diags = mem::take(&mut c.diags);
        self.arena
            .stats
            .note(Stat::Ir, self.arena.bytes_allocated - before);
        #[cfg(feature = "stats2")]
        self.arena
            .stats
            .census
            .ir_by_file
            .push((file.0, (self.arena.bytes_allocated - before) as u64));
        self.t_compile += sys::elapsed(t0);
        if used_home {
            self.trace.env(b"HOME");
        }
        let ir = r?;
        if self.prof.on() {
            self.session.profile.note_ir(ir);
        }
        self.report_diags(&diags);
        // Recursive bindings and formal defaults compile in symbol order.
        // If folding them interns a name the parser never saw, which name
        // comes first can depend on the imports preceding this file.
        // The same compilation order can also change the order of warnings.
        let bypass_ir = used_home
            || diags.len() > 1
            || self.interner.file_symbols.as_ref().is_some_and(|symbols| {
                symbols
                    .iter()
                    .skip(parsed)
                    .any(|s| s.0 as usize >= self.initial_symbols)
            });
        Ok((ir, bypass_ir, diags))
    }

    /// `compile_source` for an imported file, through the IR cache when it is on.
    /// An entry is keyed on the source and the compile-time lint levels the file
    /// gets after the scope rule, so a store file under `scope = "root"` keys like
    /// an unlinted one. It carries the compile's lint warnings, which a load
    /// reports again, and the file's `# iets: allow` table for the runtime lints.
    /// Files with `~/` paths or an explicit base other than `dir_of(path)` bypass
    /// it. Embedded corepkgs are never linted.
    pub fn compile_file(
        &mut self,
        path: &[u8],
        src: Vec<u8>,
        disk_id: Option<(u64, u64)>,
        base_dir: &[u8],
    ) -> EvalResult<IrRef> {
        if path.starts_with(CorePkgs::PREFIX) {
            return self.compile_internal(path, &src);
        }
        let Some(cache) = self.ir_cache.clone() else {
            return self.compile_path(path, src, disk_id, base_dir, None);
        };
        if src.len() < cache.min_size || base_dir != dir_of(path) {
            return self.compile_path(path, src, disk_id, base_dir, None);
        }
        let t0 = Instant::now();
        let lints = self.compile_lints(path);
        let key = cache.key(
            path,
            &src,
            self.current_system,
            &self.store_dir,
            &lints.compile_key(),
            self.pure(),
        );
        let file = self.add_file(path, &src, disk_id);
        let base = self.files[file.0 as usize].base;
        if let Some(bytes) = cache.read(&key) {
            let before = self.arena.bytes_allocated;
            let span = u32::try_from(src.len()).unwrap_or(u32::MAX);
            let loaded = cache::deserialize(self, &bytes, base, span, cache.stats);
            self.arena
                .stats
                .note(Stat::Ir, self.arena.bytes_allocated - before);
            if loaded.is_none() {
                cache.discard_rejected(&key, Some(&bytes));
            }
            if let Some((ir, diags, allows)) = loaded {
                self.files[file.0 as usize].set_allows(allows);
                self.report_diags(&diags);
                if self.prof.on() {
                    self.session.profile.note_ir(ir);
                }
                if cache.stats {
                    errln!(
                        "ir-cache load {} {} {}us",
                        String::from_utf8_lossy(path),
                        src.len(),
                        t0.elapsed().as_micros()
                    );
                }
                return Ok(ir);
            }
        }
        self.interner.file_symbols = Some(Box::default());
        let compiled = self.compile_source_inner(file, &src, base_dir, None, Some(&lints));
        let symbols = self.interner.file_symbols.take().expect("compiling a file");
        let (ir, bypass_ir, diags) = compiled?;
        let t1 = Instant::now();
        let allows = self.files[file.0 as usize].allows();
        let stored = !bypass_ir
            && cache::serialize_file(self, ir, base, &diags, allows, *symbols)
                .is_some_and(|bytes| cache.store(&key, &bytes));
        if cache.stats {
            let (action, phase) = if stored {
                ("store", "write")
            } else {
                ("compile", "cache")
            };
            errln!(
                "ir-cache {action} {} {}us ({phase} {}us)",
                String::from_utf8_lossy(path),
                (t1 - t0).as_micros(),
                t1.elapsed().as_micros()
            );
        }
        Ok(ir)
    }

    /// Evaluate a string expression (`-E`), in `crate::argv`'s encoding.
    pub fn eval_string(&mut self, src: &str, base_dir: &[u8]) -> EvalResult<Word> {
        self.eval_bytes(&argv::bytes(src), base_dir)
    }

    pub(crate) fn eval_bytes(&mut self, src: &[u8], base_dir: &[u8]) -> EvalResult<Word> {
        let ir = self.compile_source(b"\xc2\xabstring\xc2\xbb", src, base_dir, None)?;
        let root = self.root_env;
        self.eval(root, ir)
    }

    /// `import`: parse, compile, evaluate and cache a file.
    pub fn eval_file(&mut self, path: &[u8], pos: Pos) -> EvalResult<Word> {
        if let Some(w) = self.import_by_given.get(path) {
            // the lint is the call site's, so it runs on every call
            read_through_copy(self, path, pos)?;
            return self.force(w);
        }
        let resolved = self.resolve_import_path(path, pos)?;
        // parallel: one lazy thunk per file; forcing it does the work once
        let w = match self.import_cache.get(&resolved) {
            Some(w) => w,
            None => {
                let t = parallel::import_thunk(self, &resolved, pos);
                self.import_cache.get_or_insert(resolved, t)
            }
        };
        self.import_by_given.insert(path.to_vec(), w);
        self.force(w)
    }

    /// Like `eval_file` but with `scope` attrs bound above the globals; not
    /// cached.
    pub fn scoped_import(
        &mut self,
        scope: &'static AttrsObj,
        path: &[u8],
        pos: Pos,
    ) -> EvalResult<Word> {
        let resolved = self.resolve_import_path(path, pos)?;
        let (src, disk_id) = self.read_source(&resolved, pos)?;
        let names: Vec<Sym> = scope.iter().map(|a| a.sym).collect();
        let dir = dir_of(&resolved).to_vec();
        let ir = self.compile_path(&resolved, src, disk_id, &dir, Some(&names))?;
        let env = self.arena.alloc_env(Some(self.root_env), names.len());
        for (slot, a) in env.slots_n(names.len()).iter().zip(scope.iter()) {
            slot.set(a.cell.get());
        }
        self.eval(env, ir)
    }

    fn resolve_import_path(&mut self, path: &[u8], pos: Pos) -> EvalResult<Vec<u8>> {
        let mut p = path.to_vec();
        if p.starts_with(CorePkgs::PREFIX) {
            return Ok(p);
        }
        store_hooks::confine(self, &p, store_hooks::Follow::Full, pos)?;
        // Only a final host link changes the base of relative imports
        // (eval.cc:resolveExprPath). Ancestors keep their lexical spelling.
        let mut hops = 0;
        let is_dir = loop {
            let located = store_hooks::locate(self, &p);
            let virtual_tree = located.is_some();
            let at = store_hooks::check(self, located, &p, store_hooks::Follow::Full, pos)?;
            if hops == 0 {
                read_through_copy(self, &p, pos)?;
            }
            if virtual_tree {
                break at.is_dir(self);
            }
            match at.stat(self, false) {
                Ok(FileKind::Symlink) => {}
                kind => break kind.map(|k| k == FileKind::Directory),
            }
            let Some(target) = self.trace().read_link(&p).map_err(|e| {
                Error::boxed(
                    ErrorKind::Io,
                    format!(
                        "resolving import '{}': {}",
                        String::from_utf8_lossy(&p),
                        crate::error::io_text(&e)
                    ),
                    pos,
                )
            })?
            else {
                break at.is_dir(self);
            };
            if hops == 1024 {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "infinite symlink recursion in path '{}'",
                    String::from_utf8_lossy(path)
                );
            }
            hops += 1;
            let joined = if target.starts_with(b"/") {
                target
            } else {
                let mut dir = dir_of(&p).to_vec();
                dir.push(b'/');
                dir.extend_from_slice(&target);
                dir
            };
            p = compile::canon_path(&joined);
        };
        match is_dir {
            Ok(true) => p.extend_from_slice(b"/default.nix"),
            Ok(false) => {}
            Err(e) => bail!(
                ErrorKind::Io,
                pos,
                "getting status of '{}': {}",
                String::from_utf8_lossy(&p),
                crate::error::io_text(&e)
            ),
        }
        Ok(p)
    }

    /// `<name>` lookup.
    pub fn find_file(
        &mut self,
        entries: &[(Vec<u8>, Vec<u8>)],
        name: &[u8],
        pos: Pos,
    ) -> EvalResult<Vec<u8>> {
        self.demand_during_dump()?;
        for (prefix, path) in entries {
            // search-path.cc:Prefix::suffixIfPotentialMatch: the whole prefix
            // must match, so a prefix may hold a slash
            let n = prefix.len();
            let sep = n > 0 && n < name.len();
            if (sep && name[n] != b'/') || !name.starts_with(prefix) {
                continue;
            }
            let suffix = &name[if sep { n + 1 } else { n }..];
            if search_path::is_url(path) {
                bail!(
                    ErrorKind::Unsupported,
                    pos,
                    "the search path entry '{}' is a URL, which iets does not fetch",
                    String::from_utf8_lossy(path)
                );
            }
            // the allowed roots are normalized, so `/a/./b` would not match
            let path = match path.starts_with(b"/") {
                true => compile::canon_path(path),
                false => path.clone(),
            };
            store_hooks::open(self, &path, pos)?;
            let mut candidate = path.clone();
            if !suffix.is_empty() {
                candidate.push(b'/');
                candidate.extend_from_slice(suffix);
            }
            let cp = compile::canon_path(&candidate);
            let kind = store_hooks::stat(self, &cp, true);
            if kind != trace::Kind::Missing {
                return Ok(cp);
            }
        }
        if let Some(rest) = name.strip_prefix(b"nix/".as_slice())
            && builtins::corepkgs(rest).is_some()
        {
            let mut p = CorePkgs::PREFIX.to_vec();
            p.extend_from_slice(rest);
            return Ok(p);
        }
        if self.pure {
            bail!(
                ErrorKind::Throw,
                pos,
                "cannot look up '<{}>' in pure evaluation mode (use '--impure' to override)",
                String::from_utf8_lossy(name)
            )
        }
        bail!(
            ErrorKind::Throw,
            pos,
            "file '{}' was not found in the Nix search path (add it using $NIX_PATH or -I)",
            String::from_utf8_lossy(name)
        )
    }

    /// The source of an import, and which file on disk gave it.
    pub(crate) fn read_source(
        &self,
        resolved: &[u8],
        pos: Pos,
    ) -> EvalResult<store_hooks::Sourced> {
        if let Some(rest) = resolved.strip_prefix(CorePkgs::PREFIX)
            && let Some(src) = builtins::corepkgs(rest)
        {
            return Ok((src.to_vec(), None));
        }
        match store_hooks::resolve(self, resolved).read_import(self) {
            Ok(s) => Ok(s),
            Err((_, e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                Err(Error::boxed(ErrorKind::Io, e.to_string(), pos))
            }
            Err((_, e)) => bail!(
                ErrorKind::Io,
                pos,
                "opening file '{}': {}",
                String::from_utf8_lossy(resolved),
                e
            ),
        }
    }

    /// Force a word to weak head normal form.
    #[inline]
    pub fn force(&mut self, w: Word) -> EvalResult<Word> {
        if w.is_thunk() {
            self.force_thunk(w)
        } else {
            Ok(w)
        }
    }

    /// Force the word in a cell and write the result back. Only the demand
    /// path writes: a cell that holds a value is a cell the program asked
    /// for, which `==` and the printers read.
    #[inline]
    pub fn force_cell(&mut self, cell: &Cell) -> EvalResult<Word> {
        let w = cell.get();
        if !w.is_thunk() {
            return Ok(w);
        }
        let v = self.force_thunk(w)?;
        if self.par.is_main {
            cell.set(v);
        }
        Ok(v)
    }

    fn force_thunk(&mut self, w: Word) -> EvalResult<Word> {
        if self.par.on {
            return parallel::force_thunk(self, w); // parallel: claim protocol
        }
        let state = w.thunk_state_cell();
        let st = state.get();
        if st.is_blackhole() {
            let cell = state as *const _ as u64;
            return Err(Error::recursion(self.thunk_pos(w), cell));
        }
        if !w.thunk_unforced(st) {
            if st == Word::SPECULATED_FX {
                state.set(Word::EMPTY);
                parallel::force::release(self, state);
            }
            return Ok(w.thunk_value());
        }
        state.set(Word::BLACKHOLE);
        #[cfg(feature = "stats2")]
        {
            self.arena.stats.census.forced[match w.thunk_kind() {
                Kind::Thunk => 0,
                Kind::ThunkApp => 1,
                Kind::ThunkApp2 => 2,
                _ => 3,
            }] += 1;
            self.arena.stats.census.note_thunk_forced(w.bits());
        }
        let v = self.deeper(Pos::NONE, |ev| ev.run_thunk(w, st));
        match v {
            Ok(v) => {
                debug_assert!(!v.is_thunk());
                let done = w.thunk_finish(v, true);
                state.set(done);
                Ok(v)
            }
            Err(e) => {
                state.set(st);
                let mut e = self.thunk_frame(e, w);
                e.close_cycle(state as *const _ as u64);
                Err(e)
            }
        }
    }

    /// Evaluate a claimed thunk from its payload word `st`.
    #[inline]
    pub fn run_thunk(&mut self, w: Word, st: Word) -> EvalResult<Word> {
        if self.prof.on() {
            self.run_thunk_profiled(w, st)
        } else {
            self.run_thunk_plain(w, st)
        }
    }

    /// `run_thunk_plain` under a frame for the thunk.
    #[cold]
    #[inline(never)]
    fn run_thunk_profiled(&mut self, w: Word, st: Word) -> EvalResult<Word> {
        let d = self.prof.depth();
        match w.thunk_kind() {
            Kind::Thunk => {
                self.prof_take();
                self.prof.enter(profile::thunk_frame(w.as_thunk().ir()));
            }
            // `apply` pushes the function's own frame
            Kind::ThunkApp | Kind::ThunkApp2 => {}
            _ => {
                let (md, i) = w.map_desc();
                self.prof_take();
                self.prof
                    .enter(profile::attr_frame(md.out.attrs_raw()[i].sym));
            }
        }
        let v = self.run_thunk_plain(w, st);
        self.prof_leave(d);
        v
    }

    #[inline]
    fn run_thunk_plain(&mut self, w: Word, st: Word) -> EvalResult<Word> {
        match w.thunk_kind() {
            Kind::Thunk => {
                let t = w.as_thunk();
                self.eval(ThunkObj::env_of(st), t.ir())
            }
            Kind::ThunkApp => {
                let f = w.as_thunk_app().code.get();
                self.apply(f, &[st], Pos::NONE)
            }
            Kind::ThunkApp2 => {
                let t = w.as_thunk_app2();
                self.apply(t.code.get(), &[t.arg1, st], Pos::NONE)
            }
            _ => {
                let (d, i) = w.map_desc();
                let name = self.sym_string(d.out.attrs_raw()[i].sym);
                let v = d.src.attrs_raw()[i].cell.get();
                self.apply(d.f, &[name, v], Pos::NONE)
            }
        }
    }

    /// Position of a claimed or unforced thunk, for the recursion error.
    pub fn thunk_pos(&self, w: Word) -> Pos {
        match w.thunk_kind() {
            Kind::Thunk => error_pos(w.as_thunk().ir()),
            _ => Pos::NONE,
        }
    }

    /// `e` leaving the force of the thunk `w`, with the frame of where `w`
    /// is, unless it will be caught; only `--show-trace` shows it.
    #[inline]
    pub(crate) fn thunk_frame(&self, e: Box<Error>, w: Word) -> Box<Error> {
        match self.caught(&e) {
            true => e,
            false => self.push_thunk_frame(e, w),
        }
    }

    #[cold]
    #[inline(never)]
    fn push_thunk_frame(&self, mut e: Box<Error>, w: Word) -> Box<Error> {
        let pos = self.thunk_pos(w);
        if !pos.is_none() {
            e.push(Frame::Thunk { pos });
        }
        e
    }

    /// Wrap `ir` for lazy evaluation in `env`, sharing existing values and
    /// thunks for cheap expressions.
    #[inline]
    pub fn maybe_thunk(&mut self, env: &'static EnvObj, ir: IrRef) -> Word {
        match ir {
            Ir::Const(w) => *w,
            Ir::Local { depth, idx, .. } => {
                let w = env.local_slot(*depth, *idx).get();
                // a slot of the env under construction (`let x = x;`): thunk it
                // so forcing reports infinite recursion instead of reading EMPTY
                if w == Word::EMPTY {
                    self.nr_thunks += 1;
                    return self.arena.mk_thunk(env, ir);
                }
                w
            }
            Ir::Lambda(l) => self.arena.mk_lambda(env, l),
            // `n - 1` on an already-forced int cannot fail except on
            // overflow, so compute it now instead of allocating a thunk
            Ir::Sub(l, r, _) => match (self.forced_int(env, l), self.forced_int(env, r)) {
                (Some(a), Some(b)) => match a.checked_sub(b) {
                    Some(v) if Word::fits_imm(v) => Word::imm_int(v),
                    _ => self.mk_thunk_counted(env, ir),
                },
                _ => self.mk_thunk_counted(env, ir),
            },
            Ir::Concat {
                force_string: false,
                parts,
                ..
            } if parts.len() == 2 => match (
                self.forced_int(env, parts[0]),
                self.forced_int(env, parts[1]),
            ) {
                (Some(a), Some(b)) => match a.checked_add(b) {
                    Some(v) if Word::fits_imm(v) => Word::imm_int(v),
                    _ => self.mk_thunk_counted(env, ir),
                },
                _ => self.mk_thunk_counted(env, ir),
            },
            // `x.y` on an attrset that is already forced: the attr's cell
            // holds the value that a fresh thunk would only look up, so
            // share it. Missing attrs and unforced subjects keep the lazy
            // path and its error position.
            Ir::Select(s) => match self.shared_select(env, s.subject, s.path, s.default) {
                Some(w) => w,
                None => self.mk_thunk_counted(env, ir),
            },
            Ir::Select1 {
                subject,
                sym,
                default,
                ..
            } => match self.shared_select(env, subject, &[AttrElemIr::Static(*sym)], *default) {
                Some(w) => w,
                None => self.mk_thunk_counted(env, ir),
            },
            _ => self.mk_thunk_counted(env, ir),
        }
    }

    #[inline]
    fn mk_thunk_counted(&mut self, env: &'static EnvObj, ir: IrRef) -> Word {
        self.nr_thunks += 1;
        self.arena.mk_thunk(env, ir)
    }

    fn shared_select(
        &mut self,
        env: &'static EnvObj,
        subject: IrRef,
        path: &[AttrElemIr],
        default: Option<IrRef>,
    ) -> Option<Word> {
        let mut w = Self::peek(env, subject)?;
        for elem in path {
            let AttrElemIr::Static(sym) = elem else {
                return None;
            };
            if !matches!(w.heap_kind(), Some(Kind::Attrs | Kind::AttrsUnion)) {
                return None;
            }
            match w.as_attrs()?.get(*sym) {
                Some(a) => {
                    w = a.cell.get();
                    if w == Word::EMPTY {
                        return None;
                    }
                }
                None => {
                    w = self.maybe_thunk(env, default?);
                    break;
                }
            }
        }
        // the subject may be forced or not here depending on which fiber got
        // to it first, so share only what `==` cannot tell from a fresh thunk
        (!w.is_thunk() && w.value_type() != ValueType::Function).then_some(w)
    }

    /// What a constant or a local holds, without evaluating anything.
    #[inline]
    fn peek(env: &'static EnvObj, ir: IrRef) -> Option<Word> {
        match ir {
            Ir::Const(w) => Some(*w),
            Ir::Local { depth, idx, .. } => Some(env.try_local_slot(*depth, *idx)?.get()),
            _ => None,
        }
    }

    /// The value of a cheap operand if it is already a forced integer.
    #[inline]
    fn forced_int(&self, env: &'static EnvObj, ir: IrRef) -> Option<i64> {
        let w = Self::peek(env, ir)?;
        if w.is_imm_int() {
            Some(w.imm_int_value())
        } else {
            None
        }
    }

    /// Recursively force lists and attrs (`--strict`).
    pub fn force_deep(&mut self, w: Word) -> EvalResult<Word> {
        if self.par.on {
            return parallel::force_deep(self, w); // parallel: fan-out walk
        }
        let mut seen = FxHashSet::default();
        let w = self.force(w)?;
        self.force_deep_inner(w, &mut seen)?;
        Ok(w)
    }

    fn force_deep_inner(&mut self, w: Word, seen: &mut FxHashSet<u64>) -> EvalResult<()> {
        match w.view() {
            Value::Attrs(a) => {
                if !seen.insert(w.bits()) {
                    return Ok(());
                }
                for attr in a.iter() {
                    // the frame is for an error anywhere below the attribute,
                    // as in Nix's `forceValueDeep` and the parallel walk
                    self.force_cell(&attr.cell)
                        .and_then(|v| self.deeper(Pos::NONE, |ev| ev.force_deep_inner(v, seen)))
                        .map_err(|e| {
                            let (pos, sym) = (attr.pos, attr.sym);
                            self.frame(e, Frame::Attr { pos, sym })
                        })?;
                }
            }
            Value::List(l) => {
                if !seen.insert(w.bits()) {
                    return Ok(());
                }
                for (i, c) in l.cells().iter().enumerate() {
                    self.force_cell(c)
                        .and_then(|v| self.deeper(Pos::NONE, |ev| ev.force_deep_inner(v, seen)))
                        .map_err(|e| self.frame(e, Frame::list_index(Pos::NONE, i)))?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn type_error<T>(&self, expected: &str, got: Word, pos: Pos, ctx: &str) -> EvalResult<T> {
        let mut e = Error::new(
            ErrorKind::Type,
            format!(
                "expected {} but found {}: {}",
                expected,
                got.value_type().name(),
                crate::print::show_value_short(self, got)
            ),
            pos,
        );
        if !ctx.is_empty() {
            e.add_trace(pos, ctx);
        }
        Err(Box::new(e))
    }

    #[inline]
    pub fn force_attrs(&mut self, w: Word, pos: Pos, ctx: &str) -> EvalResult<&'static AttrsObj> {
        let w = self.force(w)?;
        match w.view() {
            Value::Attrs(a) => Ok(a),
            _ => self.type_error("a set", w, pos, ctx),
        }
    }

    #[inline]
    pub fn force_list(&mut self, w: Word, pos: Pos, ctx: &str) -> EvalResult<&'static ListObj> {
        let w = self.force(w)?;
        match w.view() {
            Value::List(l) => Ok(l),
            _ => self.type_error("a list", w, pos, ctx),
        }
    }

    #[inline]
    pub fn force_int(&mut self, w: Word, pos: Pos, ctx: &str) -> EvalResult<i64> {
        let w = self.force(w)?;
        match w.view() {
            Value::Int(i) => Ok(i),
            _ => self.type_error("an integer", w, pos, ctx),
        }
    }

    pub fn force_float(&mut self, w: Word, pos: Pos, ctx: &str) -> EvalResult<f64> {
        let w = self.force(w)?;
        match w.view() {
            Value::Int(i) => Ok(i as f64),
            Value::Float(f) => Ok(f),
            _ => self.type_error("a float", w, pos, ctx),
        }
    }

    #[inline]
    pub fn force_bool(&mut self, w: Word, pos: Pos, ctx: &str) -> EvalResult<bool> {
        let w = self.force(w)?;
        match w.view() {
            Value::Bool(b) => Ok(b),
            _ => self.type_error("a Boolean", w, pos, ctx),
        }
    }

    /// Force a string, returning the object (with context).
    #[inline]
    pub fn force_string(&mut self, w: Word, pos: Pos, ctx: &str) -> EvalResult<&'static StringObj> {
        let w = self.force(w)?;
        match w.view() {
            Value::String(s) => Ok(s),
            _ => self.type_error("a string", w, pos, ctx),
        }
    }

    /// Force a string that must not carry context.
    pub fn force_string_no_ctx(
        &mut self,
        w: Word,
        pos: Pos,
        ctx: &str,
    ) -> EvalResult<&'static [u8]> {
        Ok(self.force_string_obj_no_ctx(w, pos, ctx)?.bytes)
    }

    fn force_string_obj_no_ctx(
        &mut self,
        w: Word,
        pos: Pos,
        ctx: &str,
    ) -> EvalResult<&'static StringObj> {
        let s = self.force_string(w, pos, ctx)?;
        if let Some(first) = s.ctx.iter().find(|c| c.is_store()) {
            let mut e = Error::new(
                ErrorKind::Eval,
                format!(
                    "the string '{}' is not allowed to refer to a store path (such as '{}')",
                    String::from_utf8_lossy(s.bytes),
                    crate::print::ctx_display(first)
                ),
                pos,
            );
            if !ctx.is_empty() {
                e.add_trace(pos, ctx);
            }
            return Err(Box::new(e));
        }
        Ok(s)
    }

    pub fn force_function(&mut self, w: Word, pos: Pos, ctx: &str) -> EvalResult<Word> {
        let w = self.force(w)?;
        match w.view() {
            Value::Lambda(_) | Value::PrimOp(_) | Value::PrimOpApp(_) => Ok(w),
            Value::Attrs(a) if a.get(self.s.functor).is_some() => Ok(w),
            _ => self.type_error("a function", w, pos, ctx),
        }
    }

    /// Mirrors eval.cc:EvalState::isDerivation, which lets an error of the
    /// `type` attribute reach the caller.
    pub fn is_derivation(&mut self, w: Word) -> EvalResult<bool> {
        match w.view() {
            Value::Attrs(a) => match a.get(self.s.type_) {
                Some(attr) => {
                    let t = self.force_cell(&attr.cell)?;
                    Ok(t.as_string().is_some_and(|s| s.bytes == b"derivation"))
                }
                None => Ok(false),
            },
            _ => Ok(false),
        }
    }

    pub fn mk_string(&mut self, bytes: &[u8]) -> Word {
        self.arena.mk_string(bytes)
    }

    pub fn mk_int(&mut self, i: i64) -> Word {
        self.arena.mk_int(i)
    }

    pub fn mk_float(&mut self, f: f64) -> Word {
        self.arena.mk_float(f)
    }

    pub fn mk_list(&mut self, items: &[Word]) -> Word {
        self.arena.mk_list(items)
    }

    pub fn mk_attrs(&mut self, entries: &mut [(Sym, Pos, Word)], pos: Pos) -> EvalResult<Word> {
        match self.arena.mk_attrs(entries) {
            Ok(w) => Ok(w),
            Err(dup) => bail!(
                ErrorKind::Eval,
                pos,
                "attribute '{}' already defined",
                self.interner.name_str(dup)
            ),
        }
    }

    pub fn empty_attrs(&mut self) -> Word {
        self.arena.mk_attrs_sorted(&[])
    }

    pub fn sym(&mut self, name: &[u8]) -> Sym {
        self.interner.intern(name)
    }

    /// `force_string_no_ctx` as a symbol. The symbol is kept in the string
    /// object: names passed again and again, such as the literals of a
    /// `removeAttrs` call, are hashed once.
    pub fn force_sym(&mut self, w: Word, pos: Pos, ctx: &str) -> EvalResult<Sym> {
        let s = self.force_string_obj_no_ctx(w, pos, ctx)?;
        if let Some(sym) = s.cached_sym() {
            return Ok(sym);
        }
        let sym = self.interner.intern(s.bytes);
        s.cache_sym(sym);
        Ok(sym)
    }

    /// The string value of a symbol's name. attrNames and mapAttrs hand
    /// out the same object for the same name instead of copying it.
    pub fn sym_string(&mut self, sym: Sym) -> Word {
        let w = self.sym_strings.get(sym);
        if w != Word::EMPTY {
            return w;
        }
        let w = self.arena.mk_string(self.interner.name(sym));
        if let Value::String(s) = w.view() {
            s.cache_sym(sym);
        }
        self.sym_strings.set(sym, w);
        w
    }

    /// `{ file, line, column }` for `__curPos` and `unsafeGetAttrPos`.
    pub fn mk_pos_attrs(&mut self, pos: Pos) -> Word {
        let Some((f, off)) = self.files.file_of(pos) else {
            return Word::NULL;
        };
        if f.path.starts_with(b"\xc2\xab") {
            return Word::NULL;
        }
        let (line, col) = f.line_col(off);
        let file = self.arena.mk_string(&f.path);
        let line = self.mk_int(line as i64);
        let col = self.mk_int(col as i64);
        let mut entries = [
            (self.s.file, Pos::NONE, file),
            (self.s.line, Pos::NONE, line),
            (self.s.column, Pos::NONE, col),
        ];
        self.arena.mk_attrs(&mut entries).expect("distinct keys")
    }

    #[inline]
    pub(crate) fn enter_call(&mut self, pos: Pos) -> EvalResult<()> {
        self.call_depth += 1;
        if self.call_depth > MAX_CALL_DEPTH {
            self.call_depth -= 1;
            return Err(Error::stack_overflow(pos));
        }
        Ok(())
    }

    /// Run `f` one level deeper. Most targets leave this recursion out of the
    /// call depth, as Nix does, and have a stack that can hold it. A browser's
    /// cannot: there, it counts as calls do. So does each `eval`, because
    /// expressions nested in one function body use stack with no call
    /// between them.
    #[inline(always)]
    pub(crate) fn deeper<T>(
        &mut self,
        pos: Pos,
        f: impl FnOnce(&mut Self) -> EvalResult<T>,
    ) -> EvalResult<T> {
        if !cfg!(target_os = "wasi") {
            return f(self);
        }
        self.enter_call(pos)?;
        let r = f(self);
        self.call_depth -= 1;
        r
    }

    /// Apply `func` to `args` left to right. Returns a forced value.
    /// `call_limit` is the depth limit, or 0 in a profiled run, so one
    /// compare serves both and the shadow stack costs a run without a
    /// profile nothing.
    pub fn apply(&mut self, func: Word, args: &[Word], pos: Pos) -> EvalResult<Word> {
        if self.call_depth >= self.call_limit {
            return self.apply_slow(func, args, pos);
        }
        self.call_depth += 1;
        let r = self.apply_inner::<false>(func, args, pos);
        self.call_depth -= 1;
        r
    }

    /// A call at the depth limit, which fails, or of a profiled run, with
    /// the frames of the shadow stack.
    #[inline(never)]
    fn apply_slow(&mut self, func: Word, args: &[Word], pos: Pos) -> EvalResult<Word> {
        self.enter_call(pos)?;
        let depth = self.prof.depth();
        let r = self.apply_inner::<true>(func, args, pos);
        self.prof.unwind(depth);
        self.call_depth -= 1;
        r
    }

    /// Takes a sample when the tick thread asked for one. The arena is
    /// touched only here, so a call that is not sampled does not read it.
    #[inline]
    fn prof_take(&mut self) {
        if self.prof.due(&self.session.profile) {
            let bytes = self.arena.bytes_since_sample();
            let cpu = profile::cpu_us_since_sample();
            self.prof.take(&self.session.profile, bytes, cpu);
        }
    }

    /// Enters a frame for a call of `name` at `pos`, and answers the depth
    /// the caller returns to.
    #[inline]
    fn prof_enter(&mut self, pos: Pos, name: Option<Sym>) -> usize {
        let d = self.prof.depth();
        self.prof_take();
        self.prof.enter(profile::frame(pos, name));
        d
    }

    /// Enters a frame for a call of the builtin `sym` at `pos`.
    #[inline]
    fn prof_enter_op(&mut self, pos: Pos, sym: Sym) -> usize {
        let d = self.prof.depth();
        self.prof_take();
        self.prof.enter(profile::primop_frame(pos, sym));
        d
    }

    /// Samples before unwinding, so the time goes to the frames that ran.
    #[inline]
    fn prof_leave(&mut self, depth: usize) {
        self.prof_take();
        self.prof.unwind(depth);
    }

    fn apply_inner<const PROF: bool>(
        &mut self,
        func: Word,
        args: &[Word],
        pos: Pos,
    ) -> EvalResult<Word> {
        let mut cur = self.force(func)?;
        let mut args = args;
        let mut functors = 0u32;
        while !args.is_empty() {
            match cur.view() {
                Value::Lambda(l) => {
                    let (mut fenv, mut lam) = (l.env, l.lam);
                    loop {
                        // `lam` and the lambdas in its body that extend its
                        // frame (`a: b: e`) take their args in one env
                        let mut last = lam;
                        let mut n = 1;
                        while n < args.len()
                            && let Ir::Lambda(inner) = last.body
                            && inner.base > 0
                        {
                            last = inner;
                            n += 1;
                        }
                        let env2 = if lam.no_env {
                            fenv
                        } else {
                            if PROF {
                                self.frame_env_cold(fenv, lam, last.frame)
                            } else {
                                self.frame_env(fenv, lam, last.frame)
                            }
                        };
                        let mut cur_lam = lam;
                        let mut d = 0;
                        for (i, a) in args[..n].iter().enumerate() {
                            if i > 0 {
                                let Ir::Lambda(inner) = cur_lam.body else {
                                    unreachable!("the walk above found a lambda");
                                };
                                cur_lam = inner;
                                if PROF {
                                    self.prof_leave(d);
                                }
                            }
                            self.nr_function_calls += 1;
                            if PROF {
                                d = self.prof_enter(pos, cur_lam.name);
                            }
                            if !cur_lam.no_env {
                                if PROF {
                                    self.bind_params_cold(env2, cur_lam, *a, pos)?;
                                } else {
                                    self.bind_params(env2, cur_lam, *a, pos)?;
                                }
                            }
                        }
                        args = &args[n..];
                        // `a: b: e` applied to two arguments with `b` in an
                        // env of its own: bind `b` without the closure
                        if !args.is_empty()
                            && let Ir::Lambda(inner) = last.body
                        {
                            if PROF {
                                self.prof_leave(d);
                            }
                            (fenv, lam) = (env2, inner);
                            continue;
                        }
                        cur = self.eval(env2, last.body).map_err(|e| {
                            let (lam, name) = (last.pos, last.name);
                            self.frame(
                                e,
                                Frame::Call {
                                    lam,
                                    name,
                                    site: pos,
                                },
                            )
                        })?;
                        if PROF {
                            self.prof_leave(d);
                        }
                        break;
                    }
                }
                Value::PrimOp(op) => {
                    let arity = op.arity as usize;
                    if args.len() < arity {
                        return Ok(self.arena.mk_primop_app(op, args));
                    }
                    let d = if PROF {
                        self.prof_enter_op(pos, op.sym)
                    } else {
                        0
                    };
                    cur = (op.f)(self, &args[..arity], pos).map_err(|e| {
                        self.frame(
                            e,
                            Frame::Builtin {
                                name: op.name,
                                site: pos,
                            },
                        )
                    })?;
                    if PROF {
                        self.prof_leave(d);
                    }
                    args = &args[arity..];
                }
                Value::PrimOpApp(app) => {
                    let op = app.op;
                    let arity = op.arity as usize;
                    let need = arity - app.args.len();
                    if args.len() < need {
                        let mut all = app.args.to_vec();
                        all.extend_from_slice(args);
                        return Ok(self.arena.mk_primop_app(op, &all));
                    }
                    let mut all: [Word; 8] = [Word::EMPTY; 8];
                    all[..app.args.len()].copy_from_slice(app.args);
                    all[app.args.len()..arity].copy_from_slice(&args[..need]);
                    let d = if PROF {
                        self.prof_enter_op(pos, op.sym)
                    } else {
                        0
                    };
                    cur = (op.f)(self, &all[..arity], pos).map_err(|e| {
                        self.frame(
                            e,
                            Frame::Builtin {
                                name: op.name,
                                site: pos,
                            },
                        )
                    })?;
                    if PROF {
                        self.prof_leave(d);
                    }
                    args = &args[need..];
                }
                Value::Attrs(a) => {
                    let Some(functor) = a.get(self.s.functor) else {
                        bail!(
                            ErrorKind::Type,
                            pos,
                            "attempt to call something which is not a function but a set: {}",
                            crate::print::show_value_short(self, cur)
                        );
                    };
                    // eval.cc:callFunction recurses through the functor, so
                    // its call depth bounds the chain; this loop counts the
                    // chain itself, against the same limit, and a functor
                    // that gives back a functor ends there
                    functors += 1;
                    if functors > MAX_CALL_DEPTH {
                        return Err(Error::stack_overflow(pos));
                    }
                    let f = self.force_cell(&functor.cell)?;
                    cur = self.apply(f, &[cur], pos)?;
                }
                _ => bail!(
                    ErrorKind::Type,
                    pos,
                    "attempt to call something which is not a function but {}: {}",
                    cur.value_type().name(),
                    crate::print::show_value_short(self, cur)
                ),
            }
        }
        Ok(cur)
    }

    /// An env of `size` slots for a call of `lam` in the closure env
    /// `fenv`. A lambda that extends its parent's frame starts from a copy
    /// of the parent's slots, above the parent's env.
    #[inline(always)]
    fn frame_env(
        &mut self,
        fenv: &'static EnvObj,
        lam: &'static LambdaIr,
        size: u32,
    ) -> &'static EnvObj {
        if lam.base == 0 {
            return self.arena.alloc_env(Some(fenv), size as usize);
        }
        let n = lam.base as usize;
        let env2 = self.arena.alloc_env(fenv.up(), size as usize);
        for (to, from) in env2.slots_n(n).iter().zip(fenv.slots_n(n)) {
            to.set(from.get());
        }
        env2
    }

    /// `frame_env` for the profiled call path, which keeps its helpers
    /// out of line so the hot one alone inlines them.
    #[inline(never)]
    fn frame_env_cold(
        &mut self,
        fenv: &'static EnvObj,
        lam: &'static LambdaIr,
        size: u32,
    ) -> &'static EnvObj {
        self.frame_env(fenv, lam, size)
    }

    #[inline(never)]
    fn bind_params_cold(
        &mut self,
        env2: &'static EnvObj,
        lam: &'static LambdaIr,
        arg: Word,
        pos: Pos,
    ) -> EvalResult<()> {
        self.bind_params(env2, lam, arg, pos)
    }

    /// `lam`'s params from `arg`, in `env2` from slot `lam.base` on.
    #[inline(always)]
    fn bind_params(
        &mut self,
        env2: &'static EnvObj,
        lam: &'static LambdaIr,
        arg: Word,
        pos: Pos,
    ) -> EvalResult<()> {
        let base = lam.base as usize;
        match &lam.param {
            ParamIr::Ident => env2.slot(base).set(arg),
            ParamIr::Formals {
                has_bind,
                formals,
                ellipsis,
            } => {
                let slots = &env2.slots_n(base + lam.nslots())[base..];
                let attrs = self
                    .force_attrs(
                        arg,
                        lam.pos,
                        "while evaluating the value passed for the lambda argument",
                    )
                    .map_err(|e| match pos.is_none() {
                        true => e,
                        false => self.frame(e, Frame::CallSite { site: pos }),
                    })?;
                let mut i = 0;
                if *has_bind {
                    slots[0].set(arg);
                    i = 1;
                }
                let mut used = 0;
                for f in formals.iter() {
                    match attrs.get(f.sym) {
                        Some(a) => {
                            used += 1;
                            slots[i].set(a.cell.get());
                        }
                        None => match f.default {
                            Some(d) => {
                                let w = self.maybe_thunk(env2, d);
                                slots[i].set(w);
                            }
                            None => {
                                let mut e = Error::new(
                                    ErrorKind::Type,
                                    format!(
                                        "function '{}' called without required argument '{}'",
                                        self.lambda_name(lam),
                                        self.interner.name_str(f.sym)
                                    ),
                                    lam.pos,
                                );
                                e.push(Frame::CallSite { site: pos });
                                return Err(Box::new(e));
                            }
                        },
                    }
                    i += 1;
                }
                if !*ellipsis && used != attrs.len() {
                    for a in attrs.iter() {
                        if formals.binary_search_by(|f| f.sym.cmp(&a.sym)).is_err() {
                            let mut e = Error::new(
                                ErrorKind::Type,
                                format!(
                                    "function '{}' called with unexpected argument '{}'",
                                    self.lambda_name(lam),
                                    self.interner.name_str(a.sym)
                                ),
                                lam.pos,
                            );
                            e.push(Frame::CallSite { site: pos });
                            let d = Detail::UnexpectedArg { lam, name: a.sym };
                            return Err(Box::new(e).with_detail(d));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn lambda_name(&self, lam: &LambdaIr) -> String {
        match lam.name {
            Some(n) => self.interner.name_str(n).to_string(),
            None => "anonymous lambda".to_string(),
        }
    }

    #[inline]
    pub fn call1(&mut self, f: Word, a: Word, pos: Pos) -> EvalResult<Word> {
        self.apply(f, &[a], pos)
    }

    #[inline]
    pub fn call2(&mut self, f: Word, a: Word, b: Word, pos: Pos) -> EvalResult<Word> {
        self.apply(f, &[a, b], pos)
    }

    /// `eval` with a constant or a forced variable read in place: the
    /// commonest operands, which would otherwise pay a call into the
    /// dispatcher. For operands; a tail position calls `eval`.
    #[inline(always)]
    fn eval_fast(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        match ir {
            Ir::Const(w) => return Ok(*w),
            Ir::Local { depth, idx, .. } => {
                let w = env.local_slot(*depth, *idx).get();
                if !w.is_thunk() {
                    return Ok(w);
                }
            }
            _ => {}
        }
        self.eval(env, ir)
    }

    /// Evaluate `ir` in `env` to weak head normal form.
    pub fn eval(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        if cfg!(target_os = "wasi") {
            return self.deeper(Pos::NONE, |ev| ev.dispatch(env, ir));
        }
        self.dispatch(env, ir)
    }

    /// One small handler per node kind, tail-called: each recursion pays
    /// for its own kind's frame, not for the largest arm's.
    #[inline(always)]
    fn dispatch(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        match ir {
            Ir::Const(w) => Ok(*w),
            Ir::Local { .. } => self.eval_k_local(env, ir),
            Ir::WithVar { .. } => self.eval_k_with_var(env, ir),
            Ir::CurPos(..) => self.eval_k_cur_pos(env, ir),
            Ir::Concat { .. } => self.eval_k_concat(env, ir),
            Ir::SearchPath { .. } => self.eval_k_search_path(env, ir),
            Ir::Select(..) => self.eval_k_select(env, ir),
            Ir::SelectCount(..) => self.eval_k_select_count(env, ir),
            Ir::Select1 { .. } => self.eval_k_select1(env, ir),
            Ir::HasAttr { .. } => self.eval_k_has_attr(env, ir),
            Ir::Attrs(..) => self.eval_k_attrs(env, ir),
            Ir::List(..) => self.eval_k_list(env, ir),
            Ir::Lambda(..) => self.eval_k_lambda(env, ir),
            Ir::Apply { .. } => self.eval_k_apply(env, ir),
            Ir::ApplyConditionalSet { .. } => self.eval_k_conditional_set(env, ir),
            Ir::Let(..) => self.eval_k_let(env, ir),
            Ir::With { .. } => self.eval_k_with(env, ir),
            Ir::If { .. } => self.eval_k_if(env, ir),
            Ir::Assert { .. } => self.eval_k_assert(env, ir),
            Ir::Not(..) => self.eval_k_not(env, ir),
            Ir::Neg(..) => self.eval_k_neg(env, ir),
            Ir::Eq(..) => self.eval_k_eq(env, ir),
            Ir::Ne(..) => self.eval_k_ne(env, ir),
            Ir::Lt(..) => self.eval_k_lt(env, ir),
            Ir::Ge(..) => self.eval_k_ge(env, ir),
            Ir::And(..) => self.eval_k_and(env, ir),
            Ir::Or(..) => self.eval_k_or(env, ir),
            Ir::Impl(..) => self.eval_k_impl(env, ir),
            Ir::Update(..) => self.eval_k_update(env, ir),
            Ir::ConcatLists(..) => self.eval_k_concat_lists(env, ir),
            Ir::Sub(..) => self.eval_k_sub(env, ir),
            Ir::Mul(..) => self.eval_k_mul(env, ir),
            Ir::Div(..) => self.eval_k_div(env, ir),
        }
    }

    #[inline(never)]
    fn eval_k_local(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Local { depth, idx, .. } = ir);
        self.force_cell(env.local_slot(*depth, *idx))
    }

    #[inline(never)]
    fn eval_k_with_var(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::WithVar { sym, withs, pos } = ir);
        self.eval_with_var(env, *sym, withs, *pos)
    }

    #[inline(never)]
    fn eval_k_cur_pos(&mut self, _env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::CurPos(pos) = ir);
        Ok(self.mk_pos_attrs(*pos))
    }

    #[inline(never)]
    fn eval_k_concat(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(
            Ir::Concat {
                force_string,
                parts,
                pos
            } = ir
        );
        self.eval_concat(env, *force_string, parts, *pos)
    }

    #[inline(never)]
    fn eval_k_search_path(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::SearchPath { name, pos } = ir);
        let n = self.eval(env, name)?;
        let n = self.force_string_no_ctx(n, *pos, PATH_SEGMENT)?;
        let entries = self.search_path.clone();
        let p = self.find_file(&entries, n, *pos)?;
        Ok(self.arena.mk_path(&p))
    }

    #[inline(never)]
    fn eval_k_select(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Select(s) = ir);
        self.eval_select(env, s.subject, s.path, s.default, s.pos)
    }

    #[inline(never)]
    fn eval_k_select_count(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::SelectCount(s) = ir);
        self.eval_select_count(env, s)
    }

    #[inline(never)]
    fn eval_k_select1(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(
            Ir::Select1 {
                subject,
                sym,
                default,
                pos
            } = ir
        );
        self.eval_select1(env, subject, *sym, *default, *pos)
    }

    #[inline(never)]
    fn eval_k_has_attr(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::HasAttr { subject, path } = ir);
        let mut v = self.eval_fast(env, subject)?;
        for elem in path.iter() {
            let attrs = self.force(v)?;
            let name = self.attr_name(env, elem)?;
            match attrs.as_attrs().and_then(|a| a.get(name)) {
                Some(a) => v = a.cell.get(),
                None => return Ok(Word::FALSE),
            }
        }
        Ok(Word::TRUE)
    }

    #[inline(never)]
    fn eval_k_attrs(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Attrs(a) = ir);
        self.eval_attrs(env, a)
    }

    #[inline(never)]
    fn eval_k_list(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::List(items) = ir);
        let l = self.arena.alloc_list_as(items.len(), Stat::ListLit);
        for (c, item) in l.cells_for_init().iter().zip(items.iter()) {
            let w = self.maybe_thunk(env, item);
            c.set(w);
        }
        Ok(Word::from_ref(l))
    }

    #[inline(never)]
    fn eval_k_lambda(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Lambda(l) = ir);
        Ok(self.arena.mk_lambda(env, l))
    }

    #[inline(never)]
    fn eval_k_apply(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Apply { func, args, pos } = ir);
        let f = self.eval_fast(env, func)?;
        self.apply_args(env, f, args, *pos)
    }

    #[inline(never)]
    fn eval_k_conditional_set(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::ApplyConditionalSet { func, args, pos } = ir);
        node!(
            [
                Ir::HasAttr {
                    subject,
                    path: [AttrElemIr::Static(key)]
                },
                selected
            ] = *args
        );
        let f = self.eval_fast(env, func)?;
        // An ordinary read of a boxed local updates its slot. The update is
        // visible even if the thunk was already forced through an alias.
        if self.call_limit.saturating_sub(self.call_depth) > 2
            && let Some(source) = Self::peek(env, subject)
            && matches!(source.heap_kind(), Some(Kind::Attrs | Kind::AttrsUnion))
            && let Some(receiver) = source.as_attrs()
            && let Some(empty) = self.conditional_set_else(f)
        {
            self.nr_function_calls += 2;
            return self.eval_fast(
                env,
                if receiver.get(*key).is_some() {
                    selected
                } else {
                    empty
                },
            );
        }
        self.apply_args(env, f, args, *pos)
    }

    #[inline]
    fn apply_args(
        &mut self,
        env: &'static EnvObj,
        f: Word,
        args: &[IrRef],
        pos: Pos,
    ) -> EvalResult<Word> {
        if args.len() <= 8 {
            let mut buf: [Word; 8] = [Word::EMPTY; 8];
            for (i, a) in args.iter().enumerate() {
                buf[i] = self.maybe_thunk(env, a);
            }
            self.apply(f, &buf[..args.len()], pos)
        } else {
            let v: Vec<Word> = args.iter().map(|a| self.maybe_thunk(env, a)).collect();
            self.apply(f, &v, pos)
        }
    }

    /// The fallback of a closed `c: a: if c then a else {}` on the actual callee.
    fn conditional_set_else(&mut self, word: Word) -> Option<IrRef> {
        let Value::Lambda(closure) = word.view() else {
            return None;
        };
        let outer = closure.lam;
        if let Some((lambda, empty)) = self.conditional_set
            && ptr::eq(lambda, outer)
        {
            return Some(empty);
        }
        let Ir::Lambda(inner) = outer.body else {
            return None;
        };
        if !outer.closed
            || outer.no_env
            || outer.base != 0
            || inner.no_env
            || !matches!(outer.param, ParamIr::Ident)
            || !matches!(inner.param, ParamIr::Ident)
        {
            return None;
        }
        let Ir::If {
            cond, then, else_, ..
        } = inner.body
        else {
            return None;
        };
        let empty = match else_ {
            Ir::Attrs(a) => {
                a.binds.is_empty()
                    && a.dynamic.is_empty()
                    && !a.rec
                    && a.from.is_empty()
                    && a.overrides.is_none()
            }
            Ir::Const(w) => !w.is_thunk() && w.as_attrs().is_some_and(|a| a.is_empty()),
            _ => false,
        };
        if empty
            && matches!(cond, Ir::Local { depth, idx: 0, .. } if *depth == u32::from(inner.base == 0))
            && matches!(then, Ir::Local { depth: 0, idx, .. } if *idx == inner.base)
        {
            self.conditional_set = Some((outer, *else_));
            Some(*else_)
        } else {
            None
        }
    }

    #[inline(never)]
    fn eval_k_let(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Let(l) = ir);
        let env2 = if l.base == LetIr::OWN_ENV {
            self.alloc_rec_env(env, l.binds, l.from, false)
        } else {
            // the lambda's call made the slots; `inherit x` reads
            // its params, which live in the same env
            self.fill_rec_slots(env, env, l.base as usize, l.binds, l.from, false);
            env
        };
        self.eval(env2, l.body)
    }

    #[inline(never)]
    fn eval_k_with(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::With { scope, body, .. } = ir);
        let env2 = self.arena.alloc_env(Some(env), 1);
        let w = self.maybe_thunk(env, scope);
        env2.slot(0).set(w);
        self.eval(env2, body)
    }

    #[inline(never)]
    fn eval_k_if(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(
            Ir::If {
                cond,
                then,
                else_,
                ..
            } = ir
        );
        let c = self.eval_bool(env, cond, ir, false, "while evaluating a branch condition")?;
        self.eval(env, if c { then } else { else_ })
    }

    #[inline(never)]
    fn eval_k_assert(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Assert { cond, body, pos } = ir);
        if !self.eval_bool(
            env,
            cond,
            ir,
            false,
            "in the condition of the assert statement",
        )? {
            let e = Error::boxed(ErrorKind::Assert, "assertion failed", *pos);
            let env = HeapEnv(env);
            return Err(e.with_detail(Detail::Assert { env, cond }));
        }
        self.eval(env, body)
    }

    #[inline(never)]
    fn eval_k_not(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Not(e, _) = ir);
        let b = self.eval_bool(env, e, ir, false, "in the argument of the not operator")?;
        Ok(Word::from_bool(!b))
    }

    #[inline(never)]
    fn eval_k_neg(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Neg(e, pos) = ir);
        let v = self.eval_fast(env, e)?;
        let zero = Word::imm_int(0);
        self.arith(zero, v, ArithOp::Sub, *pos)
    }

    #[inline(never)]
    fn eval_k_eq(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Eq(l, r, pos) = ir);
        let a = self.eval_fast(env, l)?;
        let b = self.eval_fast(env, r)?;
        Ok(Word::from_bool(self.eq_values_top(a, b, *pos)?))
    }

    #[inline(never)]
    fn eval_k_ne(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Ne(l, r, pos) = ir);
        let a = self.eval_fast(env, l)?;
        let b = self.eval_fast(env, r)?;
        Ok(Word::from_bool(!self.eq_values_top(a, b, *pos)?))
    }

    #[inline(never)]
    fn eval_k_lt(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Lt(l, r, pos) = ir);
        let a = self.eval_fast(env, l)?;
        let b = self.eval_fast(env, r)?;
        Ok(Word::from_bool(self.less_than(a, b, *pos)?))
    }

    #[inline(never)]
    fn eval_k_ge(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Ge(l, r, pos) = ir);
        let a = self.eval_fast(env, l)?;
        let b = self.eval_fast(env, r)?;
        Ok(Word::from_bool(!self.less_than(a, b, *pos)?))
    }

    #[inline(never)]
    fn eval_k_and(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::And(l, r, _) = ir);
        let ctx = "in the left operand of the AND (&&) operator";
        if !self.eval_bool(env, l, ir, false, ctx)? {
            return Ok(Word::FALSE);
        }
        let ctx = "in the right operand of the AND (&&) operator";
        let b = self.eval_bool(env, r, ir, true, ctx)?;
        Ok(Word::from_bool(b))
    }

    #[inline(never)]
    fn eval_k_or(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Or(l, r, _) = ir);
        let ctx = "in the left operand of the OR (||) operator";
        if self.eval_bool(env, l, ir, false, ctx)? {
            return Ok(Word::TRUE);
        }
        let ctx = "in the right operand of the OR (||) operator";
        let b = self.eval_bool(env, r, ir, true, ctx)?;
        Ok(Word::from_bool(b))
    }

    #[inline(never)]
    fn eval_k_impl(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Impl(l, r, _) = ir);
        let ctx = "in the left operand of the IMPL (->) operator";
        if !self.eval_bool(env, l, ir, false, ctx)? {
            return Ok(Word::TRUE);
        }
        let ctx = "in the right operand of the IMPL (->) operator";
        let b = self.eval_bool(env, r, ir, true, ctx)?;
        Ok(Word::from_bool(b))
    }

    #[inline(never)]
    fn eval_k_update(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Update(l, r, pos) = ir);
        // the right operand first, as ExprOpUpdate::evalForUpdate
        // (eval.cc): `tryEval (1 // throw "x")` catches the throw
        let b = self.eval_fast(env, r)?;
        let b = self.force(b)?;
        let Value::Attrs(b) = b.view() else {
            // at the operand, whose position is looked up only now
            let ctx = "in the right operand of the update (//) operator";
            return self.type_error("a set", b, operand_pos(r, *pos), ctx);
        };
        let a = self.eval_fast(env, l)?;
        let a = self.force_attrs(a, *pos, "in the left operand of the update (//) operator")?;
        #[cfg(feature = "stats2")]
        let before = (
            census::upd_path(a, b),
            self.arena.bytes_allocated,
            matches!(r, Ir::Update(..)),
        );
        let out = self.update_attrs(a, b);
        #[cfg(feature = "stats2")]
        self.note_upd(a, b, out, *pos, before);
        Ok(out)
    }

    #[inline(never)]
    fn eval_k_concat_lists(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::ConcatLists(l, r, pos) = ir);
        let a = self.eval_fast(env, l)?;
        let b = self.eval_fast(env, r)?;
        let a = self.force_list(
            a,
            *pos,
            "in the left operand of the list concatenation operator",
        )?;
        let b = self.force(b)?;
        let Value::List(b) = b.view() else {
            // at the operand, whose position is looked up only now
            let ctx = "in the right operand of the list concatenation operator";
            return self.type_error("a list", b, operand_pos(r, *pos), ctx);
        };
        self.concat_lists(&[a, b], *pos)
    }

    #[inline(never)]
    fn eval_k_sub(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Sub(l, r, pos) = ir);
        let a = self.eval_fast(env, l)?;
        let b = self.eval_fast(env, r)?;
        self.arith(a, b, ArithOp::Sub, *pos)
    }

    #[inline(never)]
    fn eval_k_mul(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Mul(l, r, pos) = ir);
        let a = self.eval_fast(env, l)?;
        let b = self.eval_fast(env, r)?;
        self.arith(a, b, ArithOp::Mul, *pos)
    }

    #[inline(never)]
    fn eval_k_div(&mut self, env: &'static EnvObj, ir: IrRef) -> EvalResult<Word> {
        node!(Ir::Div(l, r, pos) = ir);
        let a = self.eval_fast(env, l)?;
        let b = self.eval_fast(env, r)?;
        self.arith(a, b, ArithOp::Div, *pos)
    }

    /// What `ir` gives, the condition or an operand of `node` (its right
    /// one when `right`), as a Boolean.
    #[inline]
    fn eval_bool(
        &mut self,
        env: &'static EnvObj,
        ir: IrRef,
        node: IrRef,
        right: bool,
        ctx: &str,
    ) -> EvalResult<bool> {
        let v = self.eval_fast(env, ir)?;
        match v {
            Word::TRUE => Ok(true),
            Word::FALSE => Ok(false),
            _ => Err(self.not_a_bool(env, node, right, v, ctx)),
        }
    }

    /// The error of the condition or operand of `node` that gave `v`, not a
    /// Boolean: at the operand, with a note on the variable or selection it
    /// names. Out of line, and finding the operand and the position in
    /// `node`, so a check that passes keeps no more alive than it did.
    #[cold]
    #[inline(never)]
    fn not_a_bool(
        &self,
        env: &'static EnvObj,
        node: IrRef,
        right: bool,
        v: Word,
        ctx: &str,
    ) -> Box<Error> {
        let (ir, pos) = match node {
            Ir::If { cond, pos, .. } | Ir::Assert { cond, pos, .. } | Ir::Not(cond, pos) => {
                (*cond, *pos)
            }
            Ir::And(l, r, pos) | Ir::Or(l, r, pos) | Ir::Impl(l, r, pos) => {
                (if right { *r } else { *l }, *pos)
            }
            _ => unreachable!("only a condition or a Boolean operator wants a Boolean"),
        };
        let at = operand_pos(ir, pos);
        let Err(e) = self.type_error::<Infallible>("a Boolean", v, at, ctx);
        e.with_detail(operand(env, ir, &[]))
    }

    fn eval_with_var(
        &mut self,
        env: &'static EnvObj,
        sym: Sym,
        withs: &[u32],
        pos: Pos,
    ) -> EvalResult<Word> {
        let mut e = env;
        let mut walked = 0u32;
        for &d in withs {
            for _ in walked..d {
                e = e.up().expect("compile-time depth is valid");
            }
            walked = d;
            e.mark_read();
            let attrs = self.force_attrs(
                e.slot(0).get(),
                pos,
                "while evaluating the first subexpression of a with expression",
            )?;
            e.slot(0).set(Word::from_ref(attrs));
            if let Some(a) = attrs.get(sym) {
                return self.force_cell(&a.cell);
            }
        }
        if let Some(w) = self.globals.table.get(&sym) {
            return self.force(*w);
        }
        Err(self.undefined_with_var(env, sym, withs, pos))
    }

    /// `undefined variable 'NAME'` for a name no `with` held, with the set
    /// of the innermost one, which the lookup forced, for the report's
    /// suggestions.
    #[cold]
    #[inline(never)]
    fn undefined_with_var(
        &self,
        env: &'static EnvObj,
        sym: Sym,
        withs: &[u32],
        pos: Pos,
    ) -> Box<Error> {
        let msg = format!("undefined variable '{}'", self.interner.name_str(sym));
        let e = Error::boxed(ErrorKind::UndefinedVar, msg, pos);
        let innermost = withs.first().and_then(|&d| {
            let mut e = env;
            for _ in 0..d {
                e = e.up()?;
            }
            e.slot(0).get().as_attrs()
        });
        match innermost {
            Some(attrs) => e.with_detail(Detail::MissingAttr { attrs, name: sym }),
            None => e,
        }
    }

    fn attr_name(&mut self, env: &'static EnvObj, elem: &AttrElemIr) -> EvalResult<Sym> {
        match elem {
            AttrElemIr::Static(s) => Ok(*s),
            AttrElemIr::Dynamic(e) => {
                let pos = error_pos(e);
                let v = self.eval(env, e)?;
                self.force_sym(v, pos, "while evaluating an attribute name")
            }
        }
    }

    fn eval_select(
        &mut self,
        env: &'static EnvObj,
        subject: IrRef,
        path: &'static [AttrElemIr],
        default: Option<IrRef>,
        pos: Pos,
    ) -> EvalResult<Word> {
        let mut v = self.eval_fast(env, subject)?;
        let mut elems = path.iter();
        let mut next = elems.next().map(|e| self.attr_name(env, e)).transpose()?;
        while let Some(name) = next {
            let attr = match default {
                Some(d) => match v.as_attrs().and_then(|a| a.get(name)) {
                    Some(a) => a,
                    None => {
                        if v.as_attrs().is_none() {
                            or_non_attrs(self, v, pos)?;
                        }
                        return self.eval(env, d);
                    }
                },
                None => {
                    let attrs = self
                        .force_attrs(v, pos, "while selecting an attribute")
                        .map_err(|e| {
                            let done = &path[..path.len() - 1 - elems.len()];
                            e.explained(pos, operand(env, subject, done))
                        })?;
                    match attrs.get(name) {
                        Some(a) => a,
                        None => return Err(self.missing_attr(attrs, name, pos)),
                    }
                }
            };
            // Nix evaluates the next name before forcing the selected value,
            // but only after this lookup succeeds (a default can stop here).
            next = elems.next().map(|e| self.attr_name(env, e)).transpose()?;
            v = self
                .force_cell(&attr.cell)
                .map_err(|e| self.attr_path_frame(e, env, attr.pos, path))?;
        }
        Ok(v)
    }

    /// `eval_select` for `Ir::SelectCount`. It is a function of its own
    /// because one body for both, with the test of the name compiled out of
    /// `eval_select`, cost 0.16 % of the instructions on nixos-server.
    #[cold]
    #[inline(never)]
    fn eval_select_count(
        &mut self,
        env: &'static EnvObj,
        s: &'static SelectIr,
    ) -> EvalResult<Word> {
        let mut v = self.eval(env, s.subject)?;
        let mut elems = s.path.iter();
        let mut next = elems.next().map(|e| self.attr_name(env, e)).transpose()?;
        while let Some(name) = next {
            let Some(a) = v.as_attrs().and_then(|a| a.get(name)) else {
                let Some(d) = s.default else {
                    let attrs = self
                        .force_attrs(v, s.pos, "while selecting an attribute")
                        .map_err(|e| {
                            let done = &s.path[..s.path.len() - 1 - elems.len()];
                            e.explained(s.pos, operand(env, s.subject, done))
                        })?;
                    return Err(self.missing_attr(attrs, name, s.pos));
                };
                if v.as_attrs().is_none() {
                    or_non_attrs(self, v, s.pos)?;
                }
                return self.eval(env, d);
            };
            // Keep the same name/force order as eval_select, including defaults.
            next = elems.next().map(|e| self.attr_name(env, e)).transpose()?;
            let read = match name == self.s.rev_count {
                true => purity::count_read(self, &a.cell, s.pos),
                false => self.force_cell(&a.cell),
            };
            v = read.map_err(|e| self.attr_path_frame(e, env, a.pos, s.path))?;
        }
        Ok(v)
    }

    /// `eval_select` for the one-static-element case, without the path loop.
    fn eval_select1(
        &mut self,
        env: &'static EnvObj,
        subject: IrRef,
        sym: Sym,
        default: Option<IrRef>,
        pos: Pos,
    ) -> EvalResult<Word> {
        let v = self.eval(env, subject)?;
        let attr = match default {
            Some(d) => match v.as_attrs().and_then(|a| a.get(sym)) {
                Some(a) => a,
                None => {
                    if v.as_attrs().is_none() {
                        or_non_attrs(self, v, pos)?;
                    }
                    return self.eval(env, d);
                }
            },
            None => {
                let attrs = self
                    .force_attrs(v, pos, "while selecting an attribute")
                    .map_err(|e| e.explained(pos, operand(env, subject, &[])))?;
                match attrs.get(sym) {
                    Some(a) => a,
                    None => return Err(self.missing_attr(attrs, sym, pos)),
                }
            }
        };
        self.force_cell(&attr.cell)
            .map_err(|e| self.frame(e, Frame::Attr { pos: attr.pos, sym }))
    }

    /// `attribute 'NAME' missing`, with the set it was looked up in.
    #[cold]
    #[inline(never)]
    pub(crate) fn missing_attr(&self, attrs: &'static AttrsObj, name: Sym, pos: Pos) -> Box<Error> {
        let text = String::from_utf8_lossy(self.interner.name(name));
        let msg = format!("attribute '{text}' missing");
        Error::boxed(ErrorKind::MissingAttr, msg, pos)
            .with_detail(Detail::MissingAttr { attrs, name })
    }

    /// Whether a `tryEval` this fiber is inside will catch `e`: then
    /// nobody sees its trace.
    #[inline]
    fn caught(&self, e: &Error) -> bool {
        self.try_depth > 0 && e.is_catchable()
    }

    /// `e` with the frame `f` on its trace, unless it will be caught.
    #[cold]
    #[inline(never)]
    pub(crate) fn frame(&self, mut e: Box<Error>, f: Frame) -> Box<Error> {
        if !self.caught(&e) {
            e.push(f);
        }
        e
    }

    /// `e` with the context `msg` at `pos` on its trace, unless it will be
    /// caught: the text is made only for an error someone may see.
    #[cold]
    #[inline(never)]
    pub(crate) fn context<M: Into<String>>(
        &self,
        mut e: Box<Error>,
        pos: Pos,
        msg: impl FnOnce() -> M,
    ) -> Box<Error> {
        if !self.caught(&e) {
            e.add_trace(pos, msg());
        }
        e
    }

    /// The frame of a selection through `path` whose attribute, defined at
    /// `pos`, failed. A dynamic name is shown as it is now, which needs
    /// evaluation, so it is rendered here; that is rare.
    #[cold]
    #[inline(never)]
    fn attr_path_frame(
        &mut self,
        mut e: Box<Error>,
        env: &'static EnvObj,
        pos: Pos,
        path: &'static [AttrElemIr],
    ) -> Box<Error> {
        if path.iter().all(|e| matches!(e, AttrElemIr::Static(_))) {
            return self.frame(e, Frame::AttrPath { pos, path });
        }
        if !self.caught(&e) {
            let path = self.show_attr_path(env, path);
            e.add_trace(pos, format!("while evaluating the attribute '{path}'"));
        }
        e
    }

    fn show_attr_path(&mut self, env: &'static EnvObj, path: &[AttrElemIr]) -> String {
        let mut out = String::new();
        for (i, e) in path.iter().enumerate() {
            if i > 0 {
                out.push('.');
            }
            match e {
                AttrElemIr::Static(s) => out.push_str(self.interner.name_str(*s)),
                AttrElemIr::Dynamic(d) => match self.eval(env, d) {
                    Ok(v) if v.as_string().is_some() => {
                        out.push_str(&String::from_utf8_lossy(v.as_string().unwrap().bytes))
                    }
                    _ => out.push_str("\"${...}\""),
                },
            }
        }
        out
    }

    /// Env for `let` and `rec { }`: slots for binds then `from` thunks.
    fn alloc_rec_env(
        &mut self,
        env: &'static EnvObj,
        binds: &'static [BindIr],
        from: &'static [IrRef],
        overrides: bool,
    ) -> &'static EnvObj {
        let env2 = self.arena.alloc_env(Some(env), binds.len() + from.len());
        self.fill_rec_slots(env, env2, 0, binds, from, overrides);
        env2
    }

    /// The binds and `from` thunks of `env2` from slot `base` on; `inherit x`
    /// reads `env`.
    fn fill_rec_slots(
        &mut self,
        env: &'static EnvObj,
        env2: &'static EnvObj,
        base: usize,
        binds: &'static [BindIr],
        from: &'static [IrRef],
        overrides: bool,
    ) {
        let slots = &env2.slots_n(base + binds.len() + from.len())[base..];
        // eval.cc:ExprAttrs::eval takes a real thunk for every binding that
        // is not inherited when `__overrides` is there, so the override
        // reaches the other bindings. The test is out of the loop: the
        // usual set has no `__overrides` and must not pay for one.
        if overrides {
            for (i, b) in binds.iter().enumerate() {
                let w = match b.scope {
                    BindScope::Outer => self.maybe_thunk(env, b.value),
                    _ => self.mk_thunk_counted(env2, b.value),
                };
                slots[i].set(w);
            }
        } else {
            for (i, b) in binds.iter().enumerate() {
                let w = match b.scope {
                    BindScope::Outer => self.maybe_thunk(env, b.value),
                    _ => self.maybe_thunk(env2, b.value),
                };
                slots[i].set(w);
            }
        }
        // a `from` that is a plain variable of this set would copy the slot
        // before the override replaces it
        for (j, f) in from.iter().enumerate() {
            let w = if overrides {
                self.mk_thunk_counted(env2, f)
            } else {
                self.maybe_thunk(env2, f)
            };
            slots[binds.len() + j].set(w);
        }
    }

    fn eval_attrs(&mut self, env: &'static EnvObj, a: &'static AttrsIr) -> EvalResult<Word> {
        if a.dynamic.is_empty() && a.overrides.is_none() {
            return Ok(self.eval_static_attrs(env, a));
        }
        let mut entries: Vec<(Sym, Pos, Word)> =
            Vec::with_capacity(a.binds.len() + a.dynamic.len());
        let dyn_env: &'static EnvObj;
        let mut needs_sort = false;
        if a.rec {
            let env2 = self.alloc_rec_env(env, a.binds, a.from, a.overrides.is_some());
            dyn_env = env2;
            for (i, b) in a.binds.iter().enumerate() {
                entries.push((b.sym, b.pos, env2.slot(i).get()));
            }
            if let Some(oi) = a.overrides {
                let ow = env2.slot(oi as usize).get();
                let overrides =
                    self.force_attrs(ow, a.pos, "while evaluating the `__overrides` attribute")?;
                for o in overrides.iter() {
                    match a.binds.binary_search_by(|b| b.sym.cmp(&o.sym)) {
                        Ok(j) => {
                            entries[j].2 = o.cell.get();
                            env2.slot(j).set(o.cell.get());
                        }
                        Err(_) => entries.push((o.sym, o.pos, o.cell.get())),
                    }
                }
                needs_sort = true;
            }
        } else {
            dyn_env = env;
            let inherit_env = self.inherit_env(env, a.from);
            for b in a.binds.iter() {
                let w = match b.scope {
                    BindScope::From => self.maybe_thunk(inherit_env.unwrap(), b.value),
                    _ => self.maybe_thunk(env, b.value),
                };
                entries.push((b.sym, b.pos, w));
            }
        }
        for d in a.dynamic.iter() {
            let nv = self.eval(dyn_env, d.name)?;
            if nv == Word::NULL {
                continue;
            }
            let name = self.force_string_no_ctx(
                nv,
                d.pos,
                "while evaluating the name of a dynamic attribute",
            )?;
            let sym = self.interner.intern(name);
            if entries.iter().any(|e| e.0 == sym) {
                bail!(
                    ErrorKind::Eval,
                    d.pos,
                    "dynamic attribute '{}' already defined",
                    self.interner.name_str(sym)
                );
            }
            let w = self.maybe_thunk(dyn_env, d.value);
            entries.push((sym, d.pos, w));
            needs_sort = true;
        }
        if needs_sort {
            self.mk_attrs(&mut entries, a.pos)
        } else {
            Ok(self.arena.mk_attrs_sorted(&entries))
        }
    }

    /// The common case: static names only, so the binds are already sorted
    /// and the set is filled in place without a temporary vector.
    fn eval_static_attrs(&mut self, env: &'static EnvObj, a: &'static AttrsIr) -> Word {
        let out = self.arena.alloc_attrs_as(a.binds.len(), Stat::AttrsLit);
        if a.rec {
            let env2 = self.alloc_rec_env(env, a.binds, a.from, false);
            for (i, b) in a.binds.iter().enumerate() {
                out.init(i, b.sym, b.pos, env2.slot(i).get());
            }
        } else {
            let inherit_env = self.inherit_env(env, a.from);
            for (i, b) in a.binds.iter().enumerate() {
                let w = match b.scope {
                    BindScope::From => self.maybe_thunk(inherit_env.unwrap(), b.value),
                    _ => self.maybe_thunk(env, b.value),
                };
                out.init(i, b.sym, b.pos, w);
            }
        }
        Word::from_ref(out)
    }

    /// Env holding the `inherit (e)` source thunks of a non-rec set.
    fn inherit_env(
        &mut self,
        env: &'static EnvObj,
        from: &'static [IrRef],
    ) -> Option<&'static EnvObj> {
        if from.is_empty() {
            return None;
        }
        let ie = self.arena.alloc_env(Some(env), from.len());
        for (j, f) in from.iter().enumerate() {
            let w = self.maybe_thunk(env, f);
            ie.slot(j).set(w);
        }
        Some(ie)
    }

    /// Kept out of `eval` so its buffers do not widen every eval frame.
    #[inline(never)]
    fn eval_concat(
        &mut self,
        env: &'static EnvObj,
        force_string: bool,
        parts: &'static [IrRef],
        pos: Pos,
    ) -> EvalResult<Word> {
        // `+` of numbers is most of the calls: no string buffers for them
        if !force_string && let Some((p0, rest)) = parts.split_first() {
            let v = self.eval_fast(env, p0)?;
            if matches!(v.view(), Value::Int(_) | Value::Float(_)) {
                return self.concat_numbers(env, v, rest, pos);
            }
            return self.concat_strings(env, force_string, parts, pos, Some(v));
        }
        self.concat_strings(env, force_string, parts, pos, None)
    }

    /// The rest of a `+` chain whose first operand `v` is a number.
    fn concat_numbers(
        &mut self,
        env: &'static EnvObj,
        v: Word,
        rest: &[IrRef],
        pos: Pos,
    ) -> EvalResult<Word> {
        let (mut n, mut nf, mut float) = match v.view() {
            Value::Int(i) => (i, 0.0, false),
            // Nix starts the + accumulator at positive zero, even for -0.0.
            Value::Float(f) => (0, 0.0 + f, true),
            _ => unreachable!("concat_numbers starts at a number"),
        };
        for part in rest {
            let v = self.eval(env, part)?;
            // only an error names where the part is: a sum that succeeds
            // never looks
            let ppos = || match error_pos(part) {
                p if p.is_none() => pos,
                p => p,
            };
            match (float, v.view()) {
                (false, Value::Int(i)) => match n.checked_add(i) {
                    Some(x) => n = x,
                    None => bail!(
                        ErrorKind::Eval,
                        ppos(),
                        "integer overflow in adding {} + {}",
                        n,
                        i
                    ),
                },
                (false, Value::Float(f)) => {
                    float = true;
                    nf = n as f64 + f;
                }
                (true, Value::Int(i)) => nf += i as f64,
                (true, Value::Float(f)) => nf += f,
                (false, _) => bail!(
                    ErrorKind::Eval,
                    ppos(),
                    "cannot add {} to an integer",
                    v.value_type().name()
                ),
                (true, _) => bail!(
                    ErrorKind::Eval,
                    ppos(),
                    "cannot add {} to a float",
                    v.value_type().name()
                ),
            }
        }
        Ok(if float {
            self.mk_float(nf)
        } else {
            self.mk_int(n)
        })
    }

    /// `eval_concat` past its first part when that is not a number, or of
    /// an interpolation; `pre` is the first part's value when evaluated.
    fn concat_strings(
        &mut self,
        env: &'static EnvObj,
        force_string: bool,
        parts: &'static [IrRef],
        pos: Pos,
        pre: Option<Word>,
    ) -> EvalResult<Word> {
        let mut first = !force_string;
        let mut first_type = ValueType::String;
        // Interpolations have few parts and coerce to borrowed slices: keep
        // them on the stack and spill to a Vec only past the buffer.
        let mut buf: [&'static [u8]; 16] = [&[]; 16];
        let mut spill = Vec::new();
        let mut ctx: Vec<Ctx> = Vec::new();
        for (k, part) in parts.iter().enumerate() {
            let v = match pre {
                Some(v) if k == 0 => v,
                _ => self.eval(env, part)?,
            };
            let ppos = ir_pos(part);
            // a literal part has no position of its own: the whole concat's stands in
            let ppos = if ppos.is_none() { pos } else { ppos };
            if first {
                first_type = v.value_type();
            }
            let s = self
                .coerce_to_string(
                    v,
                    &mut ctx,
                    ppos,
                    PATH_SEGMENT,
                    false,
                    first_type == ValueType::String,
                    !first,
                )
                .map_err(|e| {
                    match u16::try_from(k) {
                        // a set fails on what its __toString or outPath gives,
                        // which the operand only leads to
                        Ok(failed) if v.as_attrs().is_none() => {
                            e.explained(ppos, concat(env, parts, failed, !force_string))
                        }
                        _ => e,
                    }
                    .moved(ppos, part)
                })?;
            let bytes = match s {
                Cow::Borrowed(bytes) => bytes,
                Cow::Owned(bytes) => self.arena.alloc_bytes(&bytes),
            };
            if k < buf.len() {
                buf[k] = bytes;
            } else {
                if spill.is_empty() {
                    spill.extend_from_slice(&buf);
                }
                spill.push(bytes);
            }
            first = false;
        }
        let pieces = if spill.is_empty() {
            &buf[..parts.len()]
        } else {
            &spill
        };
        if first_type == ValueType::Path {
            if ctx.iter().any(Ctx::is_store) {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "a string that refers to a store path cannot be appended to a path"
                );
            }
            let joined = pieces.concat();
            return Ok(self.arena.mk_path(&compile::canon_path(&joined)));
        }
        let i = self.arena.intern_concat(pieces);
        let ctx = ctx_to_arena(&mut self.arena, ctx);
        Ok(self.arena.mk_string_over(i, ctx))
    }

    /// `a // b`. A large left side is not copied: the result is a union
    /// that probes `b` then `a` (docs/explanation/evaluation.md). Small left sides and
    /// unions past the leaf budget are merged flat in two linear passes:
    /// one to size the result, one to fill it.
    pub fn update_attrs(&mut self, a: &'static AttrsObj, b: &'static AttrsObj) -> Word {
        if a.is_empty() {
            return Word::from_ref(b);
        }
        if b.is_empty() {
            return Word::from_ref(a);
        }
        let a_small = a.kind == Kind::Attrs && a.len() < UNION_MIN;
        if !a_small {
            let a = if leaf_count(a) + leaf_count(b) > MAX_LEAVES as usize {
                self.arena.flat(a)
            } else {
                a
            };
            if leaf_count(a) + leaf_count(b) <= MAX_LEAVES as usize {
                return self.arena.alloc_union(a, b);
            }
        }
        let (aa, bb) = (
            self.arena.flat(a).attrs_raw(),
            self.arena.flat(b).attrs_raw(),
        );
        let (mut i, mut j, mut common) = (0, 0, 0);
        while i < aa.len() && j < bb.len() {
            match aa[i].sym.cmp(&bb[j].sym) {
                Ordering::Less => i += 1,
                Ordering::Greater => j += 1,
                Ordering::Equal => {
                    common += 1;
                    i += 1;
                    j += 1;
                }
            }
        }
        let out = self
            .arena
            .alloc_attrs_as(aa.len() + bb.len() - common, Stat::AttrsUpd);
        let (mut i, mut j, mut k) = (0, 0, 0);
        while i < aa.len() && j < bb.len() {
            match aa[i].sym.cmp(&bb[j].sym) {
                Ordering::Less => {
                    out.init_from(k, &aa[i]);
                    i += 1;
                }
                Ordering::Greater => {
                    out.init_from(k, &bb[j]);
                    j += 1;
                }
                Ordering::Equal => {
                    out.init_from(k, &bb[j]);
                    i += 1;
                    j += 1;
                }
            }
            k += 1;
        }
        for x in &aa[i..] {
            out.init_from(k, x);
            k += 1;
        }
        for x in &bb[j..] {
            out.init_from(k, x);
            k += 1;
        }
        Word::from_ref(out)
    }

    /// Census of one `//`. Merging the operands marks neither of them as
    /// iterated, so each use counts once, as an operand.
    #[cfg(feature = "stats2")]
    fn note_upd(
        &mut self,
        a: &'static AttrsObj,
        b: &'static AttrsObj,
        out: Word,
        pos: Pos,
        (path, bytes, nested): (usize, usize, bool),
    ) {
        let file = self
            .files
            .file_of(pos)
            .map(|(f, _)| (f.census_id, &f.path[..]));
        let bytes = (self.arena.bytes_allocated - bytes) as u64;
        let census = &mut self.arena.stats.census;
        census.upd.nested_right += nested as u64;
        census.note_upd(path, a, b, out, bytes, file);
    }

    /// Each list fits a `ListObj`; their sum need not.
    pub fn concat_lists(&mut self, lists: &[&'static ListObj], pos: Pos) -> EvalResult<Word> {
        let total: u64 = lists.iter().map(|l| u64::from(l.len)).sum();
        if let Some(l) = lists.iter().find(|l| u64::from(l.len) == total) {
            return Ok(Word::from_ref(*l));
        }
        let Some(total) = usize::try_from(total)
            .ok()
            .filter(|&n| Arena::list_bytes(n).is_some())
        else {
            bail!(ErrorKind::Eval, pos, "out of memory");
        };
        let out = self.arena.alloc_list_as(total, Stat::ListConcat);
        let cells = out.cells_for_init();
        let mut k = 0;
        for l in lists {
            for c in l.cells() {
                cells[k].set(c.get());
                k += 1;
            }
        }
        Ok(Word::from_ref(out))
    }

    pub fn arith(&mut self, a: Word, b: Word, op: ArithOp, pos: Pos) -> EvalResult<Word> {
        let a = self.force(a)?;
        let b = self.force(b)?;
        let is_float = matches!(a.view(), Value::Float(_)) || matches!(b.view(), Value::Float(_));
        if is_float {
            let x = self.force_float(a, pos, op.ctx(true))?;
            let y = self.force_float(b, pos, op.ctx(false))?;
            if op == ArithOp::Div && y == 0.0 {
                bail!(ErrorKind::Eval, pos, "division by zero");
            }
            return Ok(self.mk_float(match op {
                ArithOp::Add => x + y,
                ArithOp::Sub => x - y,
                ArithOp::Mul => x * y,
                ArithOp::Div => x / y,
            }));
        }
        let x = self.force_int(a, pos, op.ctx(true))?;
        let y = self.force_int(b, pos, op.ctx(false))?;
        let r = match op {
            ArithOp::Add => x.checked_add(y),
            ArithOp::Sub => x.checked_sub(y),
            ArithOp::Mul => x.checked_mul(y),
            ArithOp::Div => {
                if y == 0 {
                    bail!(ErrorKind::Eval, pos, "division by zero");
                }
                x.checked_div(y)
            }
        };
        match r {
            Some(v) => Ok(self.mk_int(v)),
            None => bail!(
                ErrorKind::Eval,
                pos,
                "integer overflow in {} {} {} {}",
                op.verb(),
                x,
                op.symbol(),
                y
            ),
        }
    }
}

impl Default for Evaluator {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
}

impl ArithOp {
    fn verb(self) -> &'static str {
        match self {
            ArithOp::Add => "adding",
            ArithOp::Sub => "subtracting",
            ArithOp::Mul => "multiplying",
            ArithOp::Div => "dividing",
        }
    }
    fn symbol(self) -> &'static str {
        match self {
            ArithOp::Add => "+",
            ArithOp::Sub => "-",
            ArithOp::Mul => "*",
            ArithOp::Div => "/",
        }
    }
    fn ctx(self, first: bool) -> &'static str {
        match (self, first) {
            (ArithOp::Add, true) => "while evaluating the first argument of the addition",
            (ArithOp::Add, false) => "while evaluating the second argument of the addition",
            (ArithOp::Sub, true) => "while evaluating the first argument of the subtraction",
            (ArithOp::Sub, false) => "while evaluating the second argument of the subtraction",
            (ArithOp::Mul, true) => "while evaluating the first of the multiplication",
            (ArithOp::Mul, false) => "while evaluating the second argument of the multiplication",
            (ArithOp::Div, true) => "while evaluating the first operand of the division",
            (ArithOp::Div, false) => "while evaluating the second operand of the division",
        }
    }
}

/// What the report of a selection reads, when the value `subject.path` is
/// not a set.
fn operand(env: &'static EnvObj, subject: IrRef, path: &'static [AttrElemIr]) -> Detail {
    let env = HeapEnv(env);
    Detail::Operand { env, subject, path }
}

/// What the report of a concatenation whose operand at `failed` is not a
/// string reads; `join` for a `+`, whose first operand made it a join.
fn concat(env: &'static EnvObj, parts: &'static [IrRef], failed: u16, join: bool) -> Detail {
    let env = HeapEnv(env);
    Detail::Concat {
        env,
        parts,
        failed,
        join,
    }
}

/// Best-effort position of an IR node. A variable has none here: the lints
/// of a string's coercion are sited where the string starts, the line an
/// `# iets: allow` covers. `error_pos` gives a variable its own.
pub fn ir_pos(ir: &Ir) -> Pos {
    match ir {
        Ir::WithVar { pos, .. }
        | Ir::CurPos(pos)
        | Ir::Concat { pos, .. }
        | Ir::SearchPath { pos, .. }
        | Ir::Select1 { pos, .. }
        | Ir::Apply { pos, .. }
        | Ir::ApplyConditionalSet { pos, .. }
        | Ir::With { pos, .. }
        | Ir::If { pos, .. }
        | Ir::Assert { pos, .. }
        | Ir::Not(_, pos)
        | Ir::Neg(_, pos)
        | Ir::Eq(_, _, pos)
        | Ir::Ne(_, _, pos)
        | Ir::Lt(_, _, pos)
        | Ir::Ge(_, _, pos)
        | Ir::And(_, _, pos)
        | Ir::Or(_, _, pos)
        | Ir::Impl(_, _, pos)
        | Ir::Update(_, _, pos)
        | Ir::ConcatLists(_, _, pos)
        | Ir::Sub(_, _, pos)
        | Ir::Mul(_, _, pos)
        | Ir::Div(_, _, pos) => *pos,
        Ir::Attrs(a) => a.pos,
        Ir::Lambda(l) => l.pos,
        Ir::Select(s) | Ir::SelectCount(s) => s.pos,
        Ir::Let(l) => ir_pos(l.body),
        Ir::Const(_) | Ir::Local { .. } | Ir::HasAttr { .. } | Ir::List(_) => Pos::NONE,
    }
}

/// The position an error raised at `ir` names: `ir_pos`, and a variable's
/// own.
pub fn error_pos(ir: &Ir) -> Pos {
    match ir {
        Ir::Local { pos, .. } => *pos,
        Ir::Let(l) => error_pos(l.body),
        ir => ir_pos(ir),
    }
}

/// Where an error about the operand `ir` of an operation at `op` is: the
/// operand's own position, or the operation's for a literal, which has
/// none.
fn operand_pos(ir: &Ir, op: Pos) -> Pos {
    match error_pos(ir) {
        p if p.is_none() => op,
        p => p,
    }
}

pub fn dir_of(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(0) => b"/",
        Some(i) => &path[..i],
        None => b".",
    }
}

/// The context of a part of a string or path that did not coerce, as Nix
/// words it; the report leaves it out where the error itself is.
pub(crate) const PATH_SEGMENT: &str = "while evaluating a path segment";

/// Whether `path` names iets's own Nix code, such as
/// `«derivation-internal»`: a pseudo-file other than the command's own
/// text, `«string»` or `«arg»`.
pub fn own_code(path: &[u8]) -> bool {
    path.starts_with("\u{ab}".as_bytes())
        && path != "\u{ab}string\u{bb}".as_bytes()
        && path != "\u{ab}arg\u{bb}".as_bytes()
}

impl Evaluator {
    /// `--arg`/`--argstr` handling: call a formals lambda with the matching
    /// subset of `args`, unwrapping `__functor` sets first. The result is
    /// in weak head normal form, including when no call is needed.
    pub fn auto_call(&mut self, fun: Word, args: Word) -> EvalResult<Word> {
        let mut fun = self.force(fun)?;
        // As eval.cc:autoCallFunction. Bounded like `apply`.
        let mut functors = 0u32;
        while let Some(a) = fun.as_attrs()
            && let Some(functor) = a.get(self.s.functor)
        {
            functors += 1;
            if functors > MAX_CALL_DEPTH {
                return Err(Error::stack_overflow(Pos::NONE));
            }
            let f = self.force_cell(&functor.cell)?;
            fun = self.apply(f, &[fun], Pos::NONE)?;
        }
        let Value::Lambda(l) = fun.view() else {
            return Ok(fun);
        };
        let ParamIr::Formals {
            formals, ellipsis, ..
        } = &l.lam.param
        else {
            return Ok(fun);
        };
        let all = self.force(args)?;
        let args = self.force_attrs(all, Pos::NONE, "")?;
        // eval.cc:autoCallFunction: formals that take extra arguments get
        // every one of them, not only the ones they name
        if *ellipsis {
            return self.apply(fun, &[all], Pos::NONE);
        }
        let mut entries: Vec<(Sym, Pos, Word)> = Vec::new();
        for f in formals.iter() {
            match args.get(f.sym) {
                Some(a) => entries.push((f.sym, a.pos, a.cell.get())),
                None if f.default.is_some() => {}
                None => bail!(
                    ErrorKind::Eval,
                    f.pos,
                    "cannot evaluate a function that has an argument without a value ('{}')",
                    self.interner.name_str(f.sym)
                ),
            }
        }
        let a = self.arena.mk_attrs_sorted(&entries);
        self.apply(fun, &[a], Pos::NONE)
    }
}

impl Evaluator {
    /// Thunks, calls, derivations and compile time of the whole run: this
    /// fiber's own counters plus every fiber that folded into the totals.
    /// Read it, not the fields, to report a number. Without `IETS_STATS`
    /// only the derivations are folded, so only they cover the whole run.
    pub fn counts(&self) -> Counts {
        let t = self.totals.get();
        Counts {
            thunks: t.thunks + self.nr_thunks,
            calls: t.calls + self.nr_function_calls,
            derivations: t.derivations + self.drv.nr_derivations,
            store_adds: t.store_adds + self.nr_store_adds,
            compile: t.compile + self.t_compile,
        }
    }

    /// Count a store path this evaluation made, and name it on the event
    /// stream: what Nix would `addToStore` or `addTextToStore`. `size` is
    /// the NAR size of a tree, the byte count of a flat add or a text.
    pub fn note_store_add(
        &mut self,
        sp: &StorePath,
        kind: &'static str,
        size: u64,
        from: &SrcPath,
        pos: Pos,
    ) {
        self.nr_store_adds += 1;
        let Some(mut r) = self.session.events.rec(Group::Store, "store-add") else {
            return;
        };
        r.set("path", sp)
            .set("kind", kind)
            .set("size", size)
            .set("from", from)
            .set("at", self.at(pos));
    }

    /// `pos` as a record field, without the `String` [`Self::describe_pos`]
    /// builds.
    pub fn at(&self, pos: Pos) -> At<'_> {
        match self.file_of(pos) {
            Some((f, off)) => {
                let (line, col) = f.line_col(off);
                At::Known(&f.path, line, col)
            }
            None => At::None,
        }
    }

    /// Arena use of the whole run: every arena that has folded, plus what
    /// the one this fiber holds has allocated since. Read it, not
    /// `self.arena`, which is this worker's share alone.
    pub fn arena_use(&mut self) -> ArenaUse {
        let mut u = self.totals.arena();
        let mine = self.arena.take_unfolded();
        self.totals.add_arena(&mine);
        u.bytes += mine.bytes;
        u.mapped += mine.mapped;
        for i in 0..arena::NSTATS {
            u.counts[i] += mine.counts[i];
            u.kind_bytes[i] += mine.kind_bytes[i];
        }
        u
    }

    /// Move an arena's new allocation into the run's totals. Only a stats
    /// run reads them, and the scheduler calls this on every fiber switch,
    /// so the flag is the whole reason it costs a run nothing.
    #[inline]
    pub fn fold_arena(&self, arena: &mut arena::Arena) {
        if !self.fold_arenas || !arena.allocated_since_fold() {
            return;
        }
        let u = arena.take_unfolded();
        self.totals.add_arena(&u);
    }

    /// Move this fiber's counters into the run's totals. The scheduler
    /// calls it when a fiber finishes a task or parks, which is why the
    /// counters themselves need no atomics. Only a stats line reads the
    /// thunks, calls, store adds and compile time, so a run without stats
    /// folds the derivations alone, and only when there are any: the totals
    /// are one line every worker writes, on every fiber switch.
    pub fn fold_counters(&mut self) {
        if !self.fold_arenas {
            if self.drv.nr_derivations != 0 {
                self.totals.add_derivations(self.drv.nr_derivations);
                self.drv.nr_derivations = 0;
            }
            return;
        }
        self.totals.add(Counts {
            thunks: self.nr_thunks,
            calls: self.nr_function_calls,
            derivations: self.drv.nr_derivations,
            store_adds: self.nr_store_adds,
            compile: self.t_compile,
        });
        self.clear_local_counts();
    }

    pub(crate) fn clear_local_counts(&mut self) {
        self.nr_thunks = 0;
        self.nr_function_calls = 0;
        self.nr_store_adds = 0;
        self.drv.nr_derivations = 0;
        self.t_compile = Duration::ZERO;
    }

    /// `IETS_STATS=1`: allocation and phase counters on stderr. The arena
    /// figures are the run's, summed over every worker's arena; a fiber
    /// running elsewhere right now has not folded its last task yet.
    pub fn print_stats(&mut self) {
        let a = self.arena_use();
        let c = self.counts();
        errln!(
            "files={} thunks={} calls={} drvs={} store_adds={} arena_bytes={} arena_mapped={} rss_kb={} compile={:?} ir_size={}",
            self.files.len(),
            c.thunks,
            c.calls,
            c.derivations,
            c.store_adds,
            a.bytes,
            a.mapped,
            std::fs::read_to_string("/proc/self/statm")
                .ok()
                .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
                .map_or(0, |pages| pages * (sys::vm::page_size() as u64 / 1024)),
            c.compile,
            size_of::<Ir>()
        );
        for (i, name) in STAT_NAMES.iter().enumerate() {
            errln!(
                "{name:>12} count={:>9} bytes={:>11} ({:.1} MiB)",
                a.counts[i],
                a.kind_bytes[i],
                a.kind_bytes[i] as f64 / (1 << 20) as f64
            );
        }
        let mut line_table = 0usize;
        let mut file_paths = 0usize;
        for i in 0..self.files.len() {
            let f = &self.files[i];
            line_table += f.line_starts.capacity() * 4;
            file_paths += f.path.capacity();
        }
        let mut sym_bytes = 0usize;
        for i in 0..self.interner.len() {
            sym_bytes += self.interner.name(Sym(i as u32)).len();
        }
        let (drvs, aterm_bytes) = {
            let drvs = self.drv.drvs.lock();
            let bytes: usize = drvs
                .values()
                .filter_map(|d| d.aterm.as_ref())
                .map(|a| a.len())
                .sum();
            (drvs.len(), bytes)
        };
        errln!(
            "non-arena: line_tables={line_table} file_paths={file_paths} symbols={} (name bytes {sym_bytes}, map entries ~{}) import_cache={} drvs={drvs} (aterm bytes {aterm_bytes}) regex_cache={}",
            self.interner.len(),
            self.interner.len() * 32,
            self.import_cache.len(),
            crate::builtins::text::regex_cache_len()
        );
        // SAFETY: a null argument prints to stderr.
        #[cfg(not(target_os = "wasi"))]
        unsafe {
            libmimalloc_sys::mi_stats_print(ptr::null_mut())
        };
        if self.session.settings().stats >= 2 {
            #[cfg(feature = "stats2")]
            {
                // the census is about duplicates inside one arena, so unlike
                // the totals above it stays this worker's own
                let mut out = String::new();
                self.arena.stats.census.report(&mut out);
                self.session.log.err(out.as_bytes());
            }
            #[cfg(not(feature = "stats2"))]
            errln!("census: build with --features stats2");
        }
    }
}
