//! Compiled-IR cache on disk. The first compile of a file writes its IR.
//! Later runs load it and do not parse or compile the file again
//! (docs/explanation/caching.md, "The IR cache: the same file, compiled once").
//!
//! The IR depends on the process in three ways, and the entry undoes each:
//!
//! - `Sym` ids: the entry has its own name table, which the load interns
//!   again.
//! - `Pos` values: stored relative to the file, rebased on load.
//! - Constant `Word`s: literals are stored by content. Globals and
//!   `builtins.x` are stored by name and looked up in the live tables, so
//!   `__nixPath` follows the run.
//!
//! Binding frames (`let`, `rec`, formals) are in `Sym` id order. So the
//! loader sorts them again and rewrites every `Local` index through a
//! permutation stack that mirrors the scope pushes of the compiler.

use std::path::{Path, PathBuf};

use super::ir::{
    AttrElemIr, AttrsIr, BindIr, BindScope, DynBindIr, FormalIr, Ir, IrRef, LambdaIr, LetIr,
    ParamIr, SelectIr,
};
use crate::cachefs::{self, Shape};
use crate::eval::{Evaluator, Pos};
use crate::lint::allow::{Allows, Line};
use crate::lint::{Diag, LintId};
use crate::parallel::interner::Spelling;
use crate::runtime::word::{TAG_IMM, TAG_INT};
use crate::runtime::{self, Kind, Word};
use crate::session::Session;
use crate::syntax::symbol::{FileSymbols, FxHashMap, Sym};
use crate::trace::key::BUILD_ID;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use std::{fs, slice};

const MAGIC: &[u8; 8] = b"IETS_IR4";

/// Byte tags of an entry. The values are the format: changing one changes
/// `MAGIC`.
macro_rules! tags {
    ($(#[$m:meta])* enum $name:ident { $($(#[$vm:meta])* $v:ident = $n:literal,)* }) => {
        $(#[$m])*
        #[derive(Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        enum $name {
            $($(#[$vm])* $v = $n,)*
        }

        impl From<$name> for u8 {
            fn from(t: $name) -> u8 {
                t as u8
            }
        }

        impl $name {
            fn from_u8(b: u8) -> Option<Self> {
                match b {
                    $($n => Some(Self::$v),)*
                    _ => None,
                }
            }
        }
    };
}

tags! {
    enum IrTag {
        Const = 0,
        Local = 1,
        WithVar = 2,
        CurPos = 3,
        Concat = 4,
        SearchPath = 5,
        Select = 6,
        Select1 = 7,
        HasAttr = 8,
        Attrs = 9,
        List = 10,
        Lambda = 11,
        Apply = 12,
        Let = 13,
        With = 14,
        If = 15,
        Assert = 16,
        Not = 17,
        Neg = 18,
        Eq = 19,
        Ne = 20,
        Lt = 21,
        // 22 and 23 were > and <=, which compile to Lt and Ge.
        Ge = 24,
        And = 25,
        Or = 26,
        Impl = 27,
        Update = 28,
        ConcatLists = 29,
        Sub = 30,
        Mul = 31,
        Div = 32,
        SelectCount = 33,
    }
}

tags! {
    enum ConstTag {
        /// Small int, bool or null.
        Imm = 0,
        Str = 1,
        Path = 2,
        Float = 3,
        Int = 4,
        Global = 5,
        /// A `builtins` attribute.
        Builtin = 6,
        EmptyList = 7,
        EmptyAttrs = 8,
    }
}

tags! {
    enum ParamTag {
        Ident = 0,
        Formals = 1,
        /// An identifier the body never names: no frame.
        IdentNoEnv = 2,
    }
}

tags! {
    /// `BindScope`.
    enum ScopeTag {
        Own = 0,
        Outer = 1,
        From = 2,
    }
}

tags! {
    enum ElemTag {
        Static = 0,
        Dynamic = 1,
    }
}

pub struct IrCache {
    root: PathBuf,
    /// Sources below this size compile faster than their entry loads.
    pub min_size: usize,
    /// `IETS_IR_STATS=1`: one line per file on stderr.
    pub stats: bool,
    /// The store is swept at most once per process, on the first write.
    swept: AtomicBool,
    /// Entries read, over every fiber: the cache is one handle shared by all
    /// of them, so this counts the whole run.
    hits: AtomicU64,
}

impl IrCache {
    /// `--cache-dir DIR`, else `IETS_CACHE_DIR`, else `$XDG_CACHE_HOME/iets`,
    /// else `~/.cache/iets`; the entries live in its `ir/` subdirectory, so
    /// the directory the user names is never a removal target. `None` when
    /// that subdirectory is not iets's to write in.
    pub fn locate(override_dir: Option<&str>, timings: bool) -> Option<IrCache> {
        let session = Session::current();
        let set = session.settings();
        let root = cachefs::root(override_dir)?.join("ir");
        if !cachefs::prepare(&root, Shape::ShardedFiles, timings) {
            return None;
        }
        Some(IrCache {
            root,
            min_size: set.ir_min,
            stats: set.ir_stats,
            swept: AtomicBool::new(false),
            hits: AtomicU64::new(0),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Everything the compiler folds out of the evaluator's configuration is
    /// here, or the entry of one configuration answers another one. The folds
    /// store a constant by content, so `system`, `store_dir` and `pure` (which
    /// removes the `impureOnly` names) are in the key; `nixVersion` and
    /// `langVersion` follow the build id. Every other constant is looked up by name
    /// on load, and a `~/` literal is never cached. `lint_key` is
    /// `lint::Config::compile_key`, whose warnings the entry carries.
    pub fn key(
        &self,
        path: &[u8],
        src: &[u8],
        system: &str,
        store_dir: &[u8],
        lint_key: &str,
        pure: bool,
    ) -> String {
        let mut h = blake3::Hasher::new();
        for part in [
            BUILD_ID.as_bytes(),
            path,
            system.as_bytes(),
            store_dir,
            lint_key.as_bytes(),
            &[u8::from(pure)][..],
        ] {
            // Public byte/string inputs may contain NUL; delimiters are ambiguous.
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part);
        }
        h.update(src);
        h.finalize().to_hex().to_string()
    }

    fn entry(&self, key: &str) -> PathBuf {
        self.root.join(&key[..2]).join(&key[2..])
    }

    /// A hit marks the entry as used from the same `fstat` that sizes the
    /// read, and only when the mark is due (`cachefs::touch_open`). The
    /// integrity check is verified before the caller decodes anything, and an
    /// entry that fails it is poisoned like one that does not decode.
    pub fn read(&self, key: &str) -> Option<Vec<u8>> {
        let (f, md) = cachefs::open_entry(&self.entry(key)).file()?;
        let Ok(Some(bytes)) = Self::read_checked(key, &f, md.len()) else {
            drop(f);
            self.discard_rejected(key, None);
            return None;
        };
        cachefs::touch_open(&f, md.modified().ok());
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(bytes)
    }

    fn read_checked(key: &str, mut file: &fs::File, len: u64) -> io::Result<Option<Vec<u8>>> {
        let mut bytes = Vec::with_capacity(len as usize + 1);
        file.read_to_end(&mut bytes)?;
        let Some(n) = bytes.len().checked_sub(cachefs::SUM) else {
            return Ok(None);
        };
        if bytes[n..] != cachefs::checksum(key, &[&bytes[..n]]) {
            return Ok(None);
        }
        bytes.truncate(n);
        Ok(Some(bytes))
    }

    /// How many entries this run read, the `ir-cache load` lines of
    /// `IETS_IR_STATS=1` less the ones that failed to decode.
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// Skips the write when a sibling process holds the store lock: the file
    /// is compiled again next run, which is cheaper than waiting here.
    pub fn write(&self, key: &str, bytes: &[u8]) {
        self.store(key, bytes);
    }

    pub(crate) fn store(&self, key: &str, bytes: &[u8]) -> bool {
        let path = self.entry(key);
        let dir = path.parent().expect("entry has a parent");
        let _ = cachefs::create_dir(dir);
        let name = &key[2..];
        let stored = if let Some(_lock) = cachefs::write_lock(&self.root) {
            let sum = cachefs::checksum(key, &[bytes]);
            cachefs::write_atomic(dir, name, &[bytes, &sum]).is_ok()
        } else {
            if self.stats {
                errln!("ir-cache skip {name} (could not acquire the store lock)");
            }
            false
        };
        if !self.swept.swap(true, Ordering::Relaxed) {
            cachefs::maybe_sweep(&self.root, Shape::ShardedFiles, self.stats);
        }
        stored
    }

    /// Recheck under the writer lock. Preserve any valid replacement whose
    /// bytes differ from the payload that failed to decode.
    pub(crate) fn discard_rejected(&self, key: &str, rejected: Option<&[u8]>) {
        let Some(_lock) = cachefs::write_lock(&self.root) else {
            return;
        };
        let path = self.entry(key);
        let Some((file, md)) = cachefs::open_entry(&path).file() else {
            return;
        };
        let Ok(current) = Self::read_checked(key, &file, md.len()) else {
            return;
        };
        drop(file);
        if current.is_none() || current.as_deref() == rejected {
            let _ = fs::remove_file(path);
        }
    }

    /// Remove the entry currently at this key.
    pub fn discard(&self, key: &str) {
        let _ = fs::remove_file(self.entry(key));
    }
}

fn put_u32(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_u64(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

struct Ser {
    out: Vec<u8>,
    symbols: FileSymbols,
    base: u32,
    /// Heap constant word -> (is a global, its name); built from the live tables.
    rev: FxHashMap<u64, (bool, Sym)>,
    ok: bool,
}

/// The entry for `ir`, the lint warnings its compile produced and the
/// file's `# iets: allow` table, or `None` when a constant cannot be named.
pub fn serialize(
    ev: &Evaluator,
    ir: IrRef,
    base: u32,
    diags: &[Diag],
    allows: &Allows,
) -> Option<Vec<u8>> {
    serialize_file(ev, ir, base, diags, allows, FileSymbols::default())
}

/// Include names the parser or compiler saw even when folding removed
/// their IR. Interning the name table then replays the source order on load.
pub(crate) fn serialize_file(
    ev: &Evaluator,
    ir: IrRef,
    base: u32,
    diags: &[Diag],
    allows: &Allows,
    symbols: FileSymbols,
) -> Option<Vec<u8>> {
    let mut rev = FxHashMap::default();
    if let Some(b) = ev.globals.builtins {
        for a in b.iter() {
            rev.insert(a.cell.get().bits(), (false, a.sym));
        }
    }
    for (sym, w) in &ev.globals.table {
        rev.insert(w.bits(), (true, *sym));
    }
    let mut s = Ser {
        out: Vec::with_capacity(1 << 16),
        symbols,
        base,
        rev,
        ok: true,
    };
    s.node(ir);
    if !s.ok {
        return None;
    }
    put_u32(&mut s.out, diags.len() as u32);
    for d in diags {
        s.out.push(d.id as u8);
        s.pos(d.pos);
        put_bytes(&mut s.out, d.msg.as_bytes());
    }
    put_u32(&mut s.out, allows.lines().len() as u32);
    for l in allows.lines() {
        put_u32(&mut s.out, l.start);
        put_u32(&mut s.out, l.end);
        put_u64(&mut s.out, l.mask);
    }
    let mut file = Vec::with_capacity(s.out.len() + 16 * s.symbols.len() + 16);
    file.extend_from_slice(MAGIC);
    put_u32(&mut file, s.symbols.len() as u32);
    for sym in &s.symbols {
        put_bytes(&mut file, ev.interner.name(*sym));
    }
    file.extend_from_slice(&s.out);
    Some(file)
}

impl Ser {
    fn sym(&mut self, s: Sym) {
        let (id, _) = self.symbols.insert_full(s);
        put_u32(&mut self.out, id as u32);
    }

    fn pos(&mut self, p: Pos) {
        let v = if p.is_none() {
            u32::MAX
        } else {
            debug_assert!(p.0 >= self.base);
            p.0 - self.base
        };
        put_u32(&mut self.out, v);
    }

    fn tag(&mut self, t: impl Into<u8>) {
        self.out.push(t.into());
    }

    fn opt_sym(&mut self, s: Option<Sym>) {
        self.out.push(u8::from(s.is_some()));
        if let Some(s) = s {
            self.sym(s);
        }
    }

    fn opt_node(&mut self, ir: Option<IrRef>) {
        self.out.push(u8::from(ir.is_some()));
        if let Some(ir) = ir {
            self.node(ir);
        }
    }

    fn nodes(&mut self, irs: &[IrRef]) {
        put_u32(&mut self.out, irs.len() as u32);
        for ir in irs {
            self.node(ir);
        }
    }

    fn elems(&mut self, path: &[AttrElemIr]) {
        put_u32(&mut self.out, path.len() as u32);
        for e in path {
            match e {
                AttrElemIr::Static(s) => {
                    self.tag(ElemTag::Static);
                    self.sym(*s);
                }
                AttrElemIr::Dynamic(ir) => {
                    self.tag(ElemTag::Dynamic);
                    self.node(ir);
                }
            }
        }
    }

    fn word(&mut self, w: Word) {
        if w.is_ptr() {
            match w.heap_kind() {
                Some(Kind::String) => {
                    let s = w.as_string().expect("string kind");
                    if !s.ctx.is_empty() {
                        self.ok = false;
                        return;
                    }
                    self.tag(ConstTag::Str);
                    put_bytes(&mut self.out, s.bytes);
                    return;
                }
                Some(Kind::Path) => {
                    let p = match w.view() {
                        runtime::Value::Path(p) => p,
                        _ => unreachable!(),
                    };
                    self.tag(ConstTag::Path);
                    put_bytes(&mut self.out, p.path);
                    return;
                }
                Some(Kind::Float) => {
                    let f = match w.view() {
                        runtime::Value::Float(f) => f,
                        _ => unreachable!(),
                    };
                    self.tag(ConstTag::Float);
                    self.out.extend_from_slice(&f.to_bits().to_le_bytes());
                    return;
                }
                // the compiler's `[ ]` and `{ }`
                Some(Kind::List)
                    if w.as_list().is_some_and(|l| l.len == 0)
                        && !self.rev.contains_key(&w.bits()) =>
                {
                    self.tag(ConstTag::EmptyList);
                    return;
                }
                Some(Kind::Attrs) if w.as_attrs().is_some_and(|a| a.is_empty()) => {
                    self.tag(ConstTag::EmptyAttrs);
                    return;
                }
                Some(Kind::Int) => {
                    let i = w.as_int().expect("int kind");
                    self.tag(ConstTag::Int);
                    self.out.extend_from_slice(&i.to_le_bytes());
                    return;
                }
                _ => {}
            }
        } else if w.tag() == TAG_INT || w.tag() == TAG_IMM {
            self.tag(ConstTag::Imm);
            put_u64(&mut self.out, w.bits());
            return;
        }
        match self.rev.get(&w.bits()) {
            Some(&(global, sym)) => {
                self.tag(if global {
                    ConstTag::Global
                } else {
                    ConstTag::Builtin
                });
                self.sym(sym);
            }
            None => self.ok = false,
        }
    }

    /// A binding frame: the headers, the `from` count, then the values and
    /// the `from` expressions. The loader needs both counts before it reads
    /// a value, so it can size the slot permutation.
    fn binds(&mut self, binds: &[BindIr], from: &[IrRef]) {
        put_u32(&mut self.out, binds.len() as u32);
        for b in binds {
            self.sym(b.sym);
            self.pos(b.pos);
            self.tag(match b.scope {
                BindScope::Own => ScopeTag::Own,
                BindScope::Outer => ScopeTag::Outer,
                BindScope::From => ScopeTag::From,
            });
        }
        put_u32(&mut self.out, from.len() as u32);
        for b in binds {
            self.node(b.value);
        }
        for f in from {
            self.node(f);
        }
    }

    fn node(&mut self, ir: IrRef) {
        if !self.ok {
            return;
        }
        match ir {
            Ir::Const(w) => {
                self.tag(IrTag::Const);
                self.word(*w);
            }
            Ir::Local { depth, idx } => {
                self.tag(IrTag::Local);
                put_u32(&mut self.out, *depth);
                put_u32(&mut self.out, *idx);
            }
            Ir::WithVar { sym, withs, pos } => {
                self.tag(IrTag::WithVar);
                self.sym(*sym);
                put_u32(&mut self.out, withs.len() as u32);
                for w in withs.iter() {
                    put_u32(&mut self.out, *w);
                }
                self.pos(*pos);
            }
            Ir::CurPos(pos) => {
                self.tag(IrTag::CurPos);
                self.pos(*pos);
            }
            Ir::Concat {
                force_string,
                parts,
                pos,
            } => {
                self.tag(IrTag::Concat);
                self.out.push(*force_string as u8);
                self.nodes(parts);
                self.pos(*pos);
            }
            Ir::SearchPath { name, pos } => {
                self.tag(IrTag::SearchPath);
                self.node(name);
                self.pos(*pos);
            }
            Ir::Select(s) | Ir::SelectCount(s) => {
                self.tag(if matches!(ir, Ir::Select(_)) {
                    IrTag::Select
                } else {
                    IrTag::SelectCount
                });
                self.node(s.subject);
                self.elems(s.path);
                self.opt_node(s.default);
                self.pos(s.pos);
            }
            Ir::Select1 {
                subject,
                sym,
                default,
                pos,
            } => {
                self.tag(IrTag::Select1);
                self.node(subject);
                self.sym(*sym);
                self.opt_node(*default);
                self.pos(*pos);
            }
            Ir::HasAttr { subject, path } => {
                self.tag(IrTag::HasAttr);
                self.node(subject);
                self.elems(path);
            }
            Ir::Attrs(a) => {
                self.tag(IrTag::Attrs);
                self.out.push(a.rec as u8);
                self.pos(a.pos);
                self.binds(a.binds, a.from);
                put_u32(&mut self.out, a.dynamic.len() as u32);
                for d in a.dynamic.iter() {
                    self.node(d.name);
                    self.node(d.value);
                    self.pos(d.pos);
                }
            }
            Ir::List(items) => {
                self.tag(IrTag::List);
                self.nodes(items);
            }
            Ir::Lambda(l) => {
                self.tag(IrTag::Lambda);
                match &l.param {
                    ParamIr::Ident => self.tag(if l.no_env {
                        ParamTag::IdentNoEnv
                    } else {
                        ParamTag::Ident
                    }),
                    ParamIr::Formals {
                        has_bind,
                        formals,
                        ellipsis,
                    } => {
                        self.tag(ParamTag::Formals);
                        self.out.push(*has_bind as u8);
                        self.out.push(*ellipsis as u8);
                        put_u32(&mut self.out, formals.len() as u32);
                        for f in formals.iter() {
                            self.sym(f.sym);
                            self.pos(f.pos);
                        }
                        for f in formals.iter() {
                            self.opt_node(f.default);
                        }
                    }
                }
                self.node(l.body);
                self.pos(l.pos);
                self.opt_sym(l.name);
                self.opt_sym(l.arg);
                self.out.push(l.closed as u8);
            }
            Ir::Apply { func, args, pos } | Ir::ApplyConditionalSet { func, args, pos } => {
                self.tag(IrTag::Apply);
                self.node(func);
                self.nodes(args);
                self.pos(*pos);
            }
            Ir::Let(l) => {
                self.tag(IrTag::Let);
                self.binds(l.binds, l.from);
                self.node(l.body);
            }
            Ir::With { scope, body, pos } => {
                self.tag(IrTag::With);
                self.node(scope);
                self.node(body);
                self.pos(*pos);
            }
            Ir::If {
                cond,
                then,
                else_,
                pos,
            } => {
                self.tag(IrTag::If);
                self.node(cond);
                self.node(then);
                self.node(else_);
                self.pos(*pos);
            }
            Ir::Assert { cond, body, pos } => {
                self.tag(IrTag::Assert);
                self.node(cond);
                self.node(body);
                self.pos(*pos);
            }
            Ir::Not(e, pos) => self.unary(IrTag::Not, e, *pos),
            Ir::Neg(e, pos) => self.unary(IrTag::Neg, e, *pos),
            Ir::Eq(l, r, pos) => self.binary(IrTag::Eq, l, r, *pos),
            Ir::Ne(l, r, pos) => self.binary(IrTag::Ne, l, r, *pos),
            Ir::Lt(l, r, pos) => self.binary(IrTag::Lt, l, r, *pos),
            Ir::Ge(l, r, pos) => self.binary(IrTag::Ge, l, r, *pos),
            Ir::And(l, r, pos) => self.binary(IrTag::And, l, r, *pos),
            Ir::Or(l, r, pos) => self.binary(IrTag::Or, l, r, *pos),
            Ir::Impl(l, r, pos) => self.binary(IrTag::Impl, l, r, *pos),
            Ir::Update(l, r, pos) => self.binary(IrTag::Update, l, r, *pos),
            Ir::ConcatLists(l, r, pos) => self.binary(IrTag::ConcatLists, l, r, *pos),
            Ir::Sub(l, r, pos) => self.binary(IrTag::Sub, l, r, *pos),
            Ir::Mul(l, r, pos) => self.binary(IrTag::Mul, l, r, *pos),
            Ir::Div(l, r, pos) => self.binary(IrTag::Div, l, r, *pos),
        }
    }

    fn unary(&mut self, tag: IrTag, e: IrRef, pos: Pos) {
        self.tag(tag);
        self.node(e);
        self.pos(pos);
    }

    fn binary(&mut self, tag: IrTag, l: IrRef, r: IrRef, pos: Pos) {
        self.tag(tag);
        self.node(l);
        self.node(r);
        self.pos(pos);
    }
}

/// One scope the compiler pushed. The decoder mirrors the compiler's scope
/// stack so it can check every stored index against the env that will hold
/// it: a `Local` past the end of its frame would be an out-of-bounds slot
/// read at evaluation time.
struct Frame {
    /// Slots the env at this depth has.
    slots: usize,
    /// A `with` scope. Only these carry a `WithVar` depth, and only these
    /// hold the set in slot 0.
    with: bool,
    /// The slot permutation of a re-sorted frame, `None` for an unchanged one.
    perm: Option<Vec<u32>>,
}

/// Open `node` calls. Real IR nests far below this; a crafted entry that
/// nests deeper would exhaust the stack.
const MAX_NEST: u32 = 10_000;

struct De<'a, 'e> {
    ev: &'e mut Evaluator,
    data: &'a [u8],
    syms: Vec<Sym>,
    known: usize,
    pending: Vec<(usize, Spelling<'a>)>,
    overrides: Option<usize>,
    rec: bool,
    base: u32,
    /// Byte length of the file this entry belongs to: every stored position
    /// is an offset inside it.
    span: u32,
    /// Items the counted runs may still ask for. Every item of a valid
    /// entry costs at least one byte, so the entry's own length is the
    /// bound, and a crafted count cannot make the arena grow without one.
    budget: usize,
    /// One entry per frame the compiler opened, innermost last.
    frames: Vec<Frame>,
    /// Slots of the innermost frame when the next node is the body of the
    /// lambda that frame belongs to: a lambda or `let` there extends it
    /// (`Compiler::lambda_body`).
    body_of: Option<usize>,
    nest: u32,
    ok: bool,
}

/// The IR of an entry, allocated in the evaluator's arena with positions
/// rebased at `base`, plus its lint warnings and the file's allow table;
/// `None` on a malformed entry, which the caller then discards. `span` is
/// the length of the source the entry was compiled from.
pub fn deserialize(
    ev: &mut Evaluator,
    data: &[u8],
    base: u32,
    span: u32,
    stats: bool,
) -> Option<(IrRef, Vec<Diag>, Allows)> {
    let t0 = Instant::now();
    let mut d = De::open(ev, data, base, span)?;
    let t1 = t0.elapsed();
    let result = d.finish();
    if stats {
        errln!(
            "ir-cache   syms={} {}us nodes {}us",
            d.syms.len(),
            t1.as_micros(),
            (t0.elapsed() - t1).as_micros()
        );
    }
    result
}

impl<'a, 'e> De<'a, 'e> {
    fn open(ev: &'e mut Evaluator, data: &'a [u8], base: u32, span: u32) -> Option<Self> {
        if data.len() < MAGIC.len() || &data[..MAGIC.len()] != MAGIC {
            return None;
        }
        let mut d = De {
            known: ev.interner.len(),
            pending: Vec::new(),
            ev,
            data: &data[MAGIC.len()..],
            syms: Vec::new(),
            overrides: None,
            rec: false,
            base,
            span,
            budget: data.len(),
            frames: Vec::new(),
            body_of: None,
            nest: 0,
            ok: true,
        };
        let n = d.count();
        d.syms.reserve(n);
        for i in 0..n {
            let name = d.bytes()?;
            if name == b"__overrides" {
                d.overrides = Some(i);
            }
            let (known, spelling) = d.ev.interner.prepare(name);
            let sym = match known {
                Some(s) if (s.0 as usize) < d.known => s,
                _ => {
                    // Each occurrence gets a distinct temporary id. A duplicate
                    // in raw input coalesces when we publish it.
                    let id = u32::try_from(d.known.checked_add(d.pending.len())?).ok()?;
                    d.pending.push((i, spelling));
                    Sym(id)
                }
            };
            d.syms.push(sym);
        }
        Some(d)
    }

    fn finish(&mut self) -> Option<(IrRef, Vec<Diag>, Allows)> {
        // Keep two restores from repeatedly invalidating one another's IDs.
        // Other symbol writers stay independent. Refresh stale predictions
        // before building the body and check them again at publication.
        let publishers = (!self.pending.is_empty()).then(|| self.ev.interner.ir_publishers());
        let _guard = publishers.as_ref().map(|lock| lock.lock().unwrap());
        let known = self.ev.interner.len();
        if !self.pending.is_empty() && self.known != known {
            self.known = known;
            let mut next = known;
            for &(i, spelling) in &self.pending {
                self.syms[i] = match self.ev.interner.get(spelling.name) {
                    Some(sym) if (sym.0 as usize) < known => sym,
                    _ => {
                        let id = u32::try_from(next).ok()?;
                        next = next.checked_add(1)?;
                        Sym(id)
                    }
                };
            }
        }
        let payload = self.data;
        let budget = self.budget;
        let (mut ir, diags, allows) = body(self)?;
        let mut changed = false;
        for (i, spelling) in self.pending.drain(..) {
            let actual = self.ev.interner.publish(spelling);
            changed |= actual != self.syms[i];
            self.syms[i] = actual;
        }
        if let Some(log) = &mut self.ev.interner.file_symbols {
            log.extend(self.syms.iter().copied());
        }
        if changed {
            // A concurrent intern changed a proposed id. All names are now stable;
            // relink the checked body, including the affected frame permutations.
            self.data = payload;
            self.budget = budget;
            ir = self.node();
            debug_assert!(
                self.ok,
                "a bijective frame permutation cannot invalidate a slot"
            );
        }
        if self.rec {
            self.ev.interner.intern(b"__overrides");
        }
        Some((ir, diags, allows))
    }
}

fn body(d: &mut De) -> Option<(IrRef, Vec<Diag>, Allows)> {
    let ir = d.node();
    let ndiags = d.count();
    let mut diags = Vec::with_capacity(ndiags.min(1024));
    for _ in 0..ndiags {
        if !d.ok {
            break;
        }
        let id = LintId::from_u8(d.u8());
        let pos = d.pos();
        let msg = String::from_utf8_lossy(d.bytes()?).into_owned();
        match id {
            Some(id) => diags.push(Diag { id, pos, msg }),
            None => d.ok = false,
        }
    }
    let nallows = d.count();
    let mut lines = Vec::with_capacity(nallows.min(1024));
    for _ in 0..nallows {
        if !d.ok {
            break;
        }
        let start = d.u32();
        let end = d.u32();
        let mask = d.u64();
        lines.push(Line { start, end, mask });
    }
    let allows = match Allows::from_sorted(lines) {
        Some(a) => a,
        None => {
            d.ok = false;
            Allows::default()
        }
    };
    (d.ok && d.data.is_empty()).then_some((ir, diags, allows))
}

impl Frame {
    /// Appends `n` slots, permuted by `perm` (relative to the first of
    /// them) when given; the old size is the new slots' base.
    fn extend(&mut self, n: usize, perm: Option<&[u32]>) -> usize {
        let base = self.slots;
        if perm.is_some() || self.perm.is_some() {
            let p = self.perm.get_or_insert_with(|| (0..base as u32).collect());
            match perm {
                Some(q) => p.extend(q.iter().map(|i| i + base as u32)),
                None => p.extend(base as u32..(base + n) as u32),
            }
        }
        self.slots += n;
        base
    }

    fn truncate(&mut self, base: usize) {
        self.slots = base;
        if let Some(p) = &mut self.perm {
            p.truncate(base);
        }
    }
}

impl<'a> De<'a, '_> {
    fn u8(&mut self) -> u8 {
        self.data.split_off_first().copied().unwrap_or_else(|| {
            self.ok = false;
            0
        })
    }

    fn u64(&mut self) -> u64 {
        let mut value = 0;
        for shift in (0..63).step_by(7) {
            let b = self.u8();
            value |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return value;
            }
        }
        let last = self.u8();
        if last > 1 {
            self.ok = false;
            return 0;
        }
        value | u64::from(last) << 63
    }

    fn u32(&mut self) -> u32 {
        if let Some((&b @ 0..=127, rest)) = self.data.split_first() {
            self.data = rest;
            return u32::from(b);
        }
        u32::try_from(self.u64()).unwrap_or_else(|_| {
            self.ok = false;
            0
        })
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32() as usize;
        self.data.split_off(..n).or_else(|| {
            self.ok = false;
            None
        })
    }

    fn sym(&mut self) -> Sym {
        let i = self.u32() as usize;
        match self.syms.get(i) {
            Some(s) => *s,
            None => {
                self.ok = false;
                Sym(0)
            }
        }
    }

    fn existing_sym(&mut self) -> Option<Sym> {
        // A provisional id can never identify a live builtin or global.
        let s = self.sym();
        ((s.0 as usize) < self.known).then_some(s)
    }

    fn pos(&mut self) -> Pos {
        let v = self.u32();
        if v == u32::MAX {
            Pos::NONE
        } else if v > self.span {
            self.ok = false;
            Pos::NONE
        } else {
            Pos(self.base + v)
        }
    }

    fn opt_sym(&mut self) -> Option<Sym> {
        if self.u8() == 0 {
            None
        } else {
            Some(self.sym())
        }
    }

    fn opt_node(&mut self) -> Option<IrRef> {
        if self.u8() == 0 {
            None
        } else {
            Some(self.node())
        }
    }

    /// A count that a run of items follows, against the entry's own item
    /// budget, so a corrupt count cannot reserve gigabytes and a chain of
    /// them cannot do it one level at a time.
    fn count(&mut self) -> usize {
        let n = self.u32() as usize;
        if n > self.budget || n > self.data.len() {
            self.ok = false;
            return 0;
        }
        self.budget -= n;
        n
    }

    /// The arena slice is reserved first and filled as the items decode,
    /// so a list costs no scratch vector.
    fn fill<T>(&mut self, n: usize, mut item: impl FnMut(&mut Self) -> T) -> &'static mut [T] {
        if n == 0 {
            return &mut [];
        }
        let p = self.ev.arena.alloc_raw(n * size_of::<T>(), align_of::<T>()) as *mut T;
        // SAFETY: fresh allocation of n elements; every slot is written
        // below before the slice is made (a failed decode still writes a
        // value; the entry is dropped by the caller).
        unsafe {
            for i in 0..n {
                p.add(i).write(item(self));
            }
            slice::from_raw_parts_mut(p, n)
        }
    }

    fn nodes(&mut self) -> &'static [IrRef] {
        let n = self.count();
        self.fill(n, |d| d.node())
    }

    fn elems(&mut self) -> &'static [AttrElemIr] {
        let n = self.count();
        self.fill(n, |d| match ElemTag::from_u8(d.u8()) {
            Some(ElemTag::Static) => AttrElemIr::Static(d.sym()),
            Some(ElemTag::Dynamic) => AttrElemIr::Dynamic(d.node()),
            None => {
                d.ok = false;
                AttrElemIr::Static(Sym(0))
            }
        })
    }

    fn word(&mut self) -> Word {
        match ConstTag::from_u8(self.u8()) {
            Some(ConstTag::Imm) => match Word::imm_from_bits(self.u64()) {
                Some(w) => w,
                None => {
                    self.ok = false;
                    Word::NULL
                }
            },
            Some(ConstTag::Str) => match self.bytes() {
                Some(b) => self.ev.arena.mk_string(b),
                None => Word::NULL,
            },
            Some(ConstTag::Path) => match self.bytes() {
                Some(b) => self.ev.arena.mk_path(b),
                None => Word::NULL,
            },
            Some(ConstTag::Float) => {
                let mut raw = [0u8; 8];
                for r in raw.iter_mut() {
                    *r = self.u8();
                }
                self.ev
                    .arena
                    .mk_float(f64::from_bits(u64::from_le_bytes(raw)))
            }
            Some(ConstTag::Int) => {
                let mut raw = [0u8; 8];
                for r in raw.iter_mut() {
                    *r = self.u8();
                }
                self.ev.arena.mk_int(i64::from_le_bytes(raw))
            }
            Some(ConstTag::EmptyList) => self.ev.arena.mk_list(&[]),
            Some(ConstTag::EmptyAttrs) => self.ev.arena.mk_attrs_sorted(&[]),
            Some(ConstTag::Global) => {
                match self
                    .existing_sym()
                    .and_then(|s| self.ev.globals.table.get(&s))
                {
                    Some(w) => *w,
                    None => {
                        self.ok = false;
                        Word::NULL
                    }
                }
            }
            Some(ConstTag::Builtin) => {
                match self
                    .existing_sym()
                    .and_then(|s| self.ev.globals.builtins?.get(s))
                {
                    Some(a) => a.cell.get(),
                    None => {
                        self.ok = false;
                        Word::NULL
                    }
                }
            }
            None => {
                self.ok = false;
                Word::NULL
            }
        }
    }

    /// A frame pushed with no permutation and no slots of its own to name.
    fn plain(slots: usize, with: bool) -> Frame {
        Frame {
            slots,
            with,
            perm: None,
        }
    }

    /// The permutation that moves entries from their stored order to
    /// `Sym` order: `perm[old] = new`. `extra` identity slots follow.
    fn perm<T>(items: &[T], sym: impl Fn(&T) -> Sym, extra: usize) -> Option<Vec<u32>> {
        if items.windows(2).all(|w| sym(&w[0]) < sym(&w[1])) {
            return None;
        }
        let mut order: Vec<u32> = (0..items.len() as u32).collect();
        order.sort_by_key(|&i| sym(&items[i as usize]));
        let mut perm = vec![0u32; items.len() + extra];
        for (new, old) in order.iter().enumerate() {
            perm[*old as usize] = new as u32;
        }
        for (i, p) in perm.iter_mut().enumerate().skip(items.len()) {
            *p = i as u32;
        }
        Some(perm)
    }

    fn reorder<T: Clone>(items: &mut [T], perm: Option<Vec<u32>>) {
        if let Some(perm) = perm {
            let stored = items.to_vec();
            for (slot, item) in perm.into_iter().zip(stored) {
                items[slot as usize] = item;
            }
        }
    }

    /// A frame of `n` slots, or `n` more slots of the innermost one when
    /// `extend`; returns the slot the new ones start at.
    fn open_frame(&mut self, extend: bool, n: usize, perm: Option<Vec<u32>>) -> usize {
        match self.frames.last_mut() {
            Some(f) if extend => f.extend(n, perm.as_deref()),
            _ => {
                self.frames.push(Frame {
                    slots: n,
                    with: false,
                    perm,
                });
                0
            }
        }
    }

    /// Undoes `open_frame`.
    fn close_frame(&mut self, extend: bool, at: usize) {
        if extend {
            if let Some(f) = self.frames.last_mut() {
                f.truncate(at);
            }
        } else {
            self.frames.pop();
        }
    }

    fn frame_of(&self, depth: u32) -> Option<&Frame> {
        let n = self.frames.len();
        let i = n.checked_sub(depth as usize + 1)?;
        self.frames.get(i)
    }

    /// A binding frame: `(binds, from)` with the binds in `Sym` order.
    /// `sorted` frames (`let`, `rec`) are pushed while their values and
    /// `from` expressions load; a plain set's `inherit (e)` selects load
    /// under the anonymous from-env instead.
    /// With `extend`, a `let` whose slots extend the innermost frame; the
    /// slot they start at comes back with the binds.
    fn binds(
        &mut self,
        sorted: bool,
        extend: bool,
    ) -> (&'static [BindIr], &'static [IrRef], usize) {
        let n = self.count();
        let out = self.fill(n, |d| BindIr {
            sym: d.sym(),
            pos: d.pos(),
            scope: match ScopeTag::from_u8(d.u8()) {
                Some(ScopeTag::Own) => BindScope::Own,
                Some(ScopeTag::Outer) => BindScope::Outer,
                Some(ScopeTag::From) => BindScope::From,
                None => {
                    d.ok = false;
                    BindScope::Own
                }
            },
            value: &Ir::Const(Word::NULL),
        });
        let nfrom = self.count();
        // a `From` bind is evaluated in the env of the `from` thunks, which
        // `eval::inherit_env` does not make for an empty `from` list
        if nfrom == 0 && out.iter().any(|b| b.scope == BindScope::From) {
            self.ok = false;
        }
        let perm = Self::perm(out, |b| b.sym, if sorted { nfrom } else { 0 });
        let at = if sorted {
            self.open_frame(extend, n + nfrom, perm.clone())
        } else {
            0
        };
        for bind in out.iter_mut() {
            if !self.ok {
                break;
            }
            bind.value = match bind.scope {
                // `inherit x` reads the scope outside the binds
                BindScope::Outer if sorted => {
                    let f = if extend {
                        self.close_frame(true, at);
                        None
                    } else {
                        self.frames.pop()
                    };
                    let v = self.node();
                    if extend {
                        self.open_frame(true, n + nfrom, perm.clone());
                    }
                    self.frames.extend(f);
                    v
                }
                BindScope::From if !sorted => {
                    self.frames.push(Self::plain(nfrom, false));
                    let v = self.node();
                    self.frames.pop();
                    v
                }
                _ => self.node(),
            };
        }
        Self::reorder(out, perm);
        let from = self.fill(nfrom, |d| d.node());
        (out, from, at)
    }

    fn node(&mut self) -> IrRef {
        // only the node right after the params of a lambda is its body
        let body_of = self.body_of.take();
        if !self.ok || self.nest >= MAX_NEST {
            self.ok &= self.nest < MAX_NEST;
            return &Ir::Const(Word::NULL);
        }
        let Some(tag) = IrTag::from_u8(self.u8()) else {
            self.ok = false;
            return &Ir::Const(Word::NULL);
        };
        self.nest += 1;
        let ir = match tag {
            IrTag::Const => Ir::Const(self.word()),
            IrTag::Local => {
                let depth = self.u32();
                let idx = self.u32();
                // the slot this names is read without a bounds check at
                // evaluation time, so the frame it lands in decides it here
                let slot = match self.frame_of(depth) {
                    Some(f) => match &f.perm {
                        Some(p) => p.get(idx as usize).copied(),
                        None => Some(idx),
                    }
                    .filter(|i| (*i as usize) < f.slots),
                    None => None,
                };
                match slot {
                    Some(idx) => Ir::Local { depth, idx },
                    None => {
                        self.ok = false;
                        Ir::Const(Word::NULL)
                    }
                }
            }
            IrTag::WithVar => {
                let sym = self.sym();
                let n = self.count();
                let withs = self.fill(n, |d| d.u32());
                // each names a `with` env, whose slot 0 the lookup reads.
                // `eval_with_var` walks the list as a rising sequence of
                // depths, so a list that does not rise would walk past the
                // outermost env it checked here.
                if !withs.windows(2).all(|w| w[0] < w[1])
                    || !withs
                        .iter()
                        .all(|w| self.frame_of(*w).is_some_and(|f| f.with))
                {
                    self.ok = false;
                }
                let pos = self.pos();
                Ir::WithVar { sym, withs, pos }
            }
            IrTag::CurPos => Ir::CurPos(self.pos()),
            IrTag::Concat => {
                let force_string = self.u8() != 0;
                let parts = self.nodes();
                let pos = self.pos();
                Ir::Concat {
                    force_string,
                    parts,
                    pos,
                }
            }
            IrTag::SearchPath => {
                let name = self.node();
                let pos = self.pos();
                Ir::SearchPath { name, pos }
            }
            IrTag::Select | IrTag::SelectCount => {
                let subject = self.node();
                let path = self.elems();
                let default = self.opt_node();
                let pos = self.pos();
                let select = self.ev.arena.alloc(SelectIr {
                    subject,
                    path,
                    default,
                    pos,
                });
                if tag == IrTag::Select {
                    Ir::Select(select)
                } else {
                    Ir::SelectCount(select)
                }
            }
            IrTag::Select1 => {
                let subject = self.node();
                let sym = self.sym();
                let default = self.opt_node();
                let pos = self.pos();
                Ir::Select1 {
                    subject,
                    sym,
                    default,
                    pos,
                }
            }
            IrTag::HasAttr => {
                let subject = self.node();
                let path = self.elems();
                Ir::HasAttr { subject, path }
            }
            IrTag::Attrs => {
                let rec = self.u8() != 0;
                let pos = self.pos();
                let (binds, from, _) = self.binds(rec, false);
                let ndyn = self.count();
                let dynamic = self.fill(ndyn, |d| {
                    let name = d.node();
                    let value = d.node();
                    let pos = d.pos();
                    DynBindIr { name, value, pos }
                });
                if rec {
                    self.frames.pop();
                }
                let overrides = if rec {
                    self.rec = true;
                    self.overrides
                        .and_then(|i| binds.iter().position(|b| b.sym == self.syms[i]))
                        .map(|i| i as u32)
                } else {
                    None
                };
                Ir::Attrs(self.ev.arena.alloc(AttrsIr {
                    rec,
                    binds,
                    from,
                    dynamic,
                    pos,
                    overrides,
                }))
            }
            IrTag::List => Ir::List(self.nodes()),
            IrTag::Lambda => {
                let extend = body_of.is_some_and(|n| n > 0);
                let ptag = ParamTag::from_u8(self.u8()).unwrap_or_else(|| {
                    self.ok = false;
                    ParamTag::Ident
                });
                let framed = ptag != ParamTag::IdentNoEnv;
                let mut at = 0;
                let mut end = 0;
                let param = if ptag != ParamTag::Formals {
                    if framed {
                        at = self.open_frame(extend, 1, None);
                        end = at + 1;
                    }
                    ParamIr::Ident
                } else {
                    let has_bind = self.u8() != 0;
                    let ellipsis = self.u8() != 0;
                    let n = self.count();
                    let formals = self.fill(n, |d| FormalIr {
                        sym: d.sym(),
                        pos: d.pos(),
                        default: None,
                    });
                    let fperm = Self::perm(formals, |f| f.sym, 0);
                    let off = u32::from(has_bind);
                    let perm = fperm.as_ref().map(|fp| {
                        let mut perm = Vec::with_capacity(n + off as usize);
                        if has_bind {
                            perm.push(0);
                        }
                        perm.extend(fp.iter().map(|p| p + off));
                        perm
                    });
                    at = self.open_frame(extend, n + off as usize, perm);
                    end = at + n + off as usize;
                    for f in formals.iter_mut() {
                        f.default = self.opt_node();
                    }
                    Self::reorder(formals, fperm);
                    ParamIr::Formals {
                        has_bind,
                        formals,
                        ellipsis,
                    }
                };
                if framed {
                    self.body_of = Some(end);
                }
                let body = self.node();
                if framed {
                    self.close_frame(extend, at);
                }
                let pos = self.pos();
                let name = self.opt_sym();
                let arg = self.opt_sym();
                let closed = self.u8() != 0;
                let frame = match body {
                    Ir::Let(l) if l.base != LetIr::OWN_ENV => {
                        l.base as usize + l.binds.len() + l.from.len()
                    }
                    _ => end,
                };
                Ir::Lambda(self.ev.arena.alloc(LambdaIr {
                    param,
                    body,
                    pos,
                    name,
                    arg,
                    closed,
                    no_env: !framed,
                    base: at as u32,
                    frame: frame as u32,
                }))
            }
            IrTag::Apply => {
                let func = self.node();
                let args = self.nodes();
                let pos = self.pos();
                Ir::apply(func, args, pos)
            }
            IrTag::Let => {
                let extend = body_of.is_some_and(|n| n > 0);
                let (binds, from, at) = self.binds(true, extend);
                let body = self.node();
                self.close_frame(extend, at);
                Ir::Let(self.ev.arena.alloc(LetIr {
                    binds,
                    from,
                    body,
                    base: if extend { at as u32 } else { LetIr::OWN_ENV },
                }))
            }
            IrTag::With => {
                let scope = self.node();
                self.frames.push(Self::plain(1, true));
                let body = self.node();
                self.frames.pop();
                let pos = self.pos();
                Ir::With { scope, body, pos }
            }
            IrTag::If => {
                let cond = self.node();
                let then = self.node();
                let else_ = self.node();
                let pos = self.pos();
                Ir::If {
                    cond,
                    then,
                    else_,
                    pos,
                }
            }
            IrTag::Assert => {
                let cond = self.node();
                let body = self.node();
                let pos = self.pos();
                Ir::Assert { cond, body, pos }
            }
            IrTag::Not => {
                let e = self.node();
                Ir::Not(e, self.pos())
            }
            IrTag::Neg => {
                let e = self.node();
                Ir::Neg(e, self.pos())
            }
            IrTag::Eq
            | IrTag::Ne
            | IrTag::Lt
            | IrTag::Ge
            | IrTag::And
            | IrTag::Or
            | IrTag::Impl
            | IrTag::Update
            | IrTag::ConcatLists
            | IrTag::Sub
            | IrTag::Mul
            | IrTag::Div => {
                let l = self.node();
                let r = self.node();
                let pos = self.pos();
                let op = match tag {
                    IrTag::Eq => Ir::Eq,
                    IrTag::Ne => Ir::Ne,
                    IrTag::Lt => Ir::Lt,
                    IrTag::Ge => Ir::Ge,
                    IrTag::And => Ir::And,
                    IrTag::Or => Ir::Or,
                    IrTag::Impl => Ir::Impl,
                    IrTag::Update => Ir::Update,
                    IrTag::ConcatLists => Ir::ConcatLists,
                    IrTag::Sub => Ir::Sub,
                    IrTag::Mul => Ir::Mul,
                    _ => Ir::Div,
                };
                op(l, r, pos)
            }
        };
        self.nest -= 1;
        self.ev.arena.alloc(ir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    use std::collections::HashSet;
    use std::iter;
    use std::sync::Arc;
    use std::thread::Builder;

    use crate::eval::EvalConfig;
    use crate::parallel::interner::Interner;
    use crate::print;

    const SRC: &str = "let f = a: with { x = a; }; [ x 1 true null \"s\" ./p 2.5 ]; in f 3\n";
    const PATH: &[u8] = b"/t/test.nix";

    /// A valid entry for `SRC`, with the evaluator that made it.
    fn entry() -> (Evaluator, Vec<u8>, u32, u32) {
        let mut ev = Evaluator::new();
        let file = ev.add_file(PATH, SRC.as_bytes());
        let base = ev.files[file.0 as usize].base;
        let ir = ev
            .compile_file(PATH, SRC.as_bytes().to_vec(), b"/t")
            .expect("compile");
        let bytes = serialize(&ev, ir, base, &[], &Allows::default()).expect("entry");
        (ev, bytes, base, SRC.len() as u32)
    }

    /// What `ir` evaluates to, deeply, or the error it gives.
    fn strict_print(ev: &mut Evaluator, ir: IrRef) -> String {
        let root = ev.root_env;
        let r = ev.eval(root, ir).and_then(|w| {
            let w = ev.force_deep(w)?;
            let mut out = Vec::new();
            print::print_ambiguous(ev, w, 1, &mut out, &mut HashSet::default(), 0)?;
            Ok(String::from_utf8_lossy(&out).into_owned())
        });
        match r {
            Ok(s) => s,
            Err(e) => format!("error: {}", e.msg),
        }
    }

    #[test]
    fn last_runs_empty_search_path_and_literal_empty_lists_are_distinct() {
        let dir = tempdir().unwrap();
        let mut cache = IrCache::locate(Some(dir.path().to_str().unwrap()), false).unwrap();
        cache.min_size = 0;
        let cache = Arc::new(cache);
        let src = b"[ (builtins.length __nixPath) (builtins.length builtins.nixPath) (builtins.length []) ]";
        let eval = |search_path| {
            let mut ev = EvalConfig::new()
                .search_path(search_path)
                .ir_cache(Some(cache.clone()))
                .build();
            let ir = ev.compile_file(PATH, src.to_vec(), b"/t").unwrap();
            strict_print(&mut ev, ir)
        };
        assert_eq!(eval(vec![]), "[ 0 0 0 ]");
        assert_eq!(eval(vec![(vec![], b"/a".to_vec())]), "[ 1 1 0 ]");
        assert_eq!(eval(vec![]), "[ 0 0 0 ]");
        assert_eq!(cache.hits(), 2);
    }

    #[test]
    fn compile_file_cache_respects_an_explicit_relative_path_base() {
        let dir = tempdir().unwrap();
        let mut cache = IrCache::locate(Some(dir.path().to_str().unwrap()), false).unwrap();
        cache.min_size = 0;
        cache.stats = false;
        let cache = Arc::new(cache);
        let mut ev = EvalConfig::new().ir_cache(Some(cache.clone())).build();
        let source = b"./payload";
        let read = |ev: &mut Evaluator, base: &[u8]| {
            let ir = ev.compile_file(PATH, source.to_vec(), base).unwrap();
            let value = ev.eval(ev.root_env, ir).unwrap();
            let runtime::Value::Path(path) = value.view() else {
                panic!("path")
            };
            path.path.to_vec()
        };
        assert_eq!(read(&mut ev, b"/other"), b"/other/payload");
        assert_eq!(read(&mut ev, b"/t"), b"/t/payload");
        assert_eq!(read(&mut ev, b"/other"), b"/other/payload");
        assert_eq!(read(&mut ev, b"/t"), b"/t/payload");
        assert_eq!(cache.hits(), 1);
    }

    #[test]
    fn only_a_valid_entry_can_publish_its_names() {
        // The duplicate and the implied __overrides must retain normal file-symbol order.
        let mut bytes = [MAGIC.as_slice(), b"\x04\x05lateZ\x04name\x05lateA\x05lateZ"].concat();
        let head = bytes.len();
        let mut ev = Evaluator::new();
        ev.interner.file_symbols = Some(Box::default());
        let before = ev.interner.len();
        let empty_rec = [IrTag::Attrs as u8, 1, 0, 0, 0, 0, 0];
        for body in [
            &[IrTag::Local as u8, 0, 0, 0, 0][..], // no enclosing frame
            &[empty_rec.as_slice(), &[1, 5, 3, 1]].concat(), // inverted allow line
            &[empty_rec.as_slice(), &[0, 99]].concat(), // trailing bytes
        ] {
            bytes.truncate(head);
            bytes.extend_from_slice(body);
            assert!(deserialize(&mut ev, &bytes, 0, 8, false).is_none());
            assert_eq!(ev.interner.len(), before);
            assert!(ev.interner.get(b"lateZ").is_none());
            assert!(ev.interner.file_symbols.as_ref().unwrap().is_empty());
        }
        bytes.truncate(head);
        bytes.extend_from_slice(&empty_rec);
        bytes.push(0);
        deserialize(&mut ev, &bytes, 0, 8, false).unwrap();
        let names: Vec<_> = ev
            .interner
            .file_symbols
            .as_ref()
            .unwrap()
            .iter()
            .map(|s| ev.interner.name(*s))
            .collect();
        assert_eq!(
            names,
            [b"lateZ".as_slice(), b"name", b"lateA", b"__overrides"]
        );
    }

    #[test]
    fn repeated_new_names_coalesce_in_a_recursive_set() {
        let mut ev = Evaluator::new();
        ev.interner = Interner::new();
        // The binding names the first occurrence of __overrides. Both must
        // resolve to the very same id when the completed set is returned.
        let data = [
            MAGIC.as_slice(),
            b"\x02\x0b__overrides\x0b__overrides",
            &[
                IrTag::Attrs as u8,
                1,
                0,
                1,
                0,
                0,
                ScopeTag::Own as u8,
                0,
                IrTag::Const as u8,
                ConstTag::EmptyAttrs as u8,
                0,
                0,
                0,
            ],
        ]
        .concat();
        let (Ir::Attrs(attrs), _, _) = deserialize(&mut ev, &data, 0, 1, false).unwrap() else {
            panic!("expected a recursive set")
        };
        assert_eq!(attrs.overrides, Some(0));
        assert_eq!(ev.interner.len(), 1);
    }

    #[test]
    fn a_concurrent_intern_assigns_the_final_frame_slots_once() {
        let src =
            b"let stagedA = 41; stagedB = 3; in rec { a = stagedA - stagedB; b = a + stagedB; }";
        let mut compiler = Evaluator::new();
        let f = compiler.add_file(PATH, src);
        let base = compiler.files[f.0 as usize].base;
        let ir = compiler.compile_file(PATH, src.to_vec(), b"/t").unwrap();
        let bytes = serialize(&compiler, ir, base, &[], &Allows::default()).unwrap();

        let mut ev = Evaluator::new();
        let mut normal = Evaluator::new();
        let mut writer = ev.interner.clone();
        let before = ev.arena.bytes_allocated;
        let mut de = De::open(&mut ev, &bytes, 0, src.len() as u32).unwrap();
        assert!(de.pending.len() >= 2);
        // A second handle fills the provisional id range in the opposite order.
        writer.intern(b"foreign-insert");
        writer.intern(b"stagedB");
        writer.intern(b"stagedA");
        let (restored, _, _) = de.finish().unwrap();
        let allocated = ev.arena.bytes_allocated - before;
        for name in [&b"foreign-insert"[..], b"stagedB", b"stagedA"] {
            normal.interner.intern(name);
        }
        let before = normal.arena.bytes_allocated;
        deserialize(&mut normal, &bytes, 0, src.len() as u32, false).unwrap();
        assert_eq!(allocated, normal.arena.bytes_allocated - before);
        assert_eq!(strict_print(&mut ev, restored), "{ a = 38; b = 41; }");
        assert_eq!(strict_print(&mut compiler, ir), "{ a = 38; b = 41; }");
    }

    /// Every case runs against one evaluator: building one and compiling
    /// `SRC` costs far more than a decode.
    #[test]
    fn a_malformed_entry_is_a_miss_and_never_a_crash() {
        let (mut ev, bytes, base, span) = entry();
        let mut loads = |b: &[u8]| deserialize(&mut ev, b, base, span, false).is_some();
        assert!(loads(&bytes), "the entry it made loads");

        // An overlong zero name count is valid. Overflowing the u32 count
        // or continuing an integer past byte ten makes the entry a miss.
        let body = &[0, 0, 1, 0, 0];
        for (count, expected) in [
            (&[0x80, 0][..], true),
            (&[0x80, 0x80, 0x80, 0x80, 0x10][..], false),
            (
                &[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 2][..],
                false,
            ),
            (&[0x80; 10][..], false),
        ] {
            assert_eq!(loads(&[MAGIC.as_slice(), count, body].concat()), expected);
        }

        // The final allow-line count declares one item, but no bytes follow.
        assert!(!loads(&[MAGIC.as_slice(), &[0, 0, 0, 1, 0, 1]].concat()));

        for n in 0..bytes.len() {
            assert!(!loads(&bytes[..n]), "{n} bytes of {} load", bytes.len());
        }

        // a constant word of 8 under tag 0 must not reach the evaluator as
        // a pointer
        assert!(!loads(&[&MAGIC[..], b"\x00\x00\x00\x08\x00\x00"].concat()));
        for w in 0u8..64 {
            // names=0, node tag 0 (a constant), word tag 0, the word, then
            // no warnings and no allow lines
            let b = [&MAGIC[..], &[0, 0, 0, w, 0, 0]].concat();
            let ok = loads(&b);
            let imm = Word::imm_from_bits(u64::from(w)).is_some();
            assert_eq!(ok, imm, "tag 0 word {w}");
        }

        let mut corrupted = 0;
        for i in MAGIC.len()..bytes.len() {
            for b in [0x7f_u8, 0xff] {
                let mut bad = bytes.clone();
                bad[i] = b;
                if bad != bytes && !loads(&bad) {
                    corrupted += 1;
                }
            }
        }
        assert!(corrupted > 0, "a corrupt byte is a miss");

        // a `Local` slot no frame has: the evaluator reads that slot with
        // no bounds check of its own
        let mut local = bytes.clone();
        let at = local
            .windows(3)
            .position(|w| w[0] == 1 && w[1] == 0)
            .expect("a Local node");
        local[at + 2] = 0x7f;
        assert!(!loads(&local), "a slot past the frame misses");

        let mut huge = Vec::from(MAGIC.as_slice());
        huge.push(0); // no names
        huge.push(10); // a list
        huge.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x0f]); // of u32::MAX items
        assert!(!loads(&huge), "a count past the entry misses");
    }

    /// Every changed byte of a real entry, over every source shape the decoder
    /// has an invariant for. What it accepts is evaluated deeply: no entry may
    /// make the evaluator read a slot, a `with` env or an inherit env that is not
    /// there, and those faults are a panic or a SIGSEGV, not a wrong value. A byte
    /// that names another symbol is a well-formed entry for another program, which
    /// the store's integrity check stops
    /// (`a_changed_byte_of_a_stored_entry_is_a_miss`).
    #[test]
    fn a_changed_byte_never_makes_the_evaluator_read_past_its_env() {
        // the `with` depths, an `inherit (e)` frame, nested scopes, formals
        // with defaults, a rec set and constants of every stored kind
        const CASES: &[&str] = &[
            "with { a = 1; }; with { b = 2; }; with { c = 3; }; [ a b c ]\n",
            "let s = { a = 1; b = 2; }; in (let inherit (s) a b; in a + b)\n",
            "let f = { x, y ? x + 1, ... }@all: [ x y all ]; in f { x = 4; z = 9; }\n",
            "rec { a = 1; b = a + 1; c = [ b \"s\" ./p 2.5 true null ]; }\n",
            "let g = a: with { x = a; }; { inherit x; y = builtins.add x 1; }; in g 7\n",
            // frames extended by a body lambda and a body `let`
            "let f = s: { b ? s.a }: c: let inherit (s) a; d = [ a b c ]; inherit c; in d; in [ (f { a = 1; } { } 3) ((f { a = 2; }) { b = 4; } 5) ]\n",
            "let f = { a ? [ ], b ? { } }: [ a b ]; in f { }\n",
        ];
        for (n, src) in CASES.iter().enumerate() {
            let path = format!("/t/fuzz{n}.nix").into_bytes();
            let mut ev = Evaluator::new();
            let file = ev.add_file(&path, src.as_bytes());
            let base = ev.files[file.0 as usize].base;
            let span = src.len() as u32;
            let ir = ev
                .compile_file(&path, src.as_bytes().to_vec(), b"/t")
                .expect("compile");
            let bytes = serialize(&ev, ir, base, &[], &Allows::default()).expect("entry");
            let want = strict_print(&mut ev, ir);
            assert!(!want.is_empty(), "case {n} evaluates");
            let mut loaded = 0;
            for i in MAGIC.len()..bytes.len() {
                for b in [0x00_u8, 0x01, 0x02, 0x7f, 0x80, 0xff] {
                    if bytes[i] == b {
                        continue;
                    }
                    let mut bad = bytes.clone();
                    bad[i] = b;
                    let Some((ir, _, _)) = deserialize(&mut ev, &bad, base, span, false) else {
                        continue;
                    };
                    loaded += 1;
                    // the assertion is that this returns at all
                    let _ = strict_print(&mut ev, ir);
                }
            }
            // the cases are chosen so that some changed bytes still decode
            // (a position, a name-table index); if none did, the fuzz proved
            // nothing about the evaluator
            assert!(loaded > 0, "case {n} accepted no changed byte");
        }
    }

    #[test]
    fn rejecting_ir_preserves_a_siblings_replacement() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_str().expect("utf-8 path");
        let reader = IrCache::locate(Some(root), false).unwrap();
        let writer = IrCache::locate(Some(root), false).unwrap();
        let key = "ab".repeat(32);
        let (mut ev, valid, base, span) = entry();

        writer.write(&key, b"not IR");
        let rejected = reader.read(&key).unwrap();
        writer.write(&key, &valid);
        reader.discard_rejected(&key, Some(&rejected));
        reader.discard_rejected(&key, None);
        let saved = reader.read(&key).expect("preserve the replacement");
        assert!(deserialize(&mut ev, &saved, base, span, false).is_some());

        writer.write(&key, &rejected);
        reader.discard_rejected(&key, Some(&rejected));
        assert!(!reader.entry(&key).exists());
    }

    /// The same flips through the store, where the integrity check makes each
    /// one a miss before anything is decoded, and the entry is poisoned.
    #[test]
    fn a_changed_byte_of_a_stored_entry_is_a_miss() {
        let dir = tempdir().unwrap();
        let cache =
            IrCache::locate(Some(dir.path().to_str().expect("utf-8 path")), false).expect("cache");
        let key = "ab".to_string() + &"c".repeat(60);
        let other = "ab".to_string() + &"d".repeat(60);
        let (_, bytes, _, _) = entry();
        cache.write(&key, &bytes);
        let file = dir.path().join("ir").join("ab").join(&key[2..]);
        let stored = fs::read(&file).expect("stored entry");
        assert_eq!(cache.read(&key).as_deref(), Some(bytes.as_slice()));

        for i in 0..stored.len() {
            for b in [0x00_u8, 0x01, 0xff] {
                if stored[i] == b {
                    continue;
                }
                let mut bad = stored.clone();
                bad[i] = b;
                fs::write(&file, &bad).expect("entry");
                assert!(cache.read(&key).is_none(), "byte {i} set to {b:#04x}");
                assert!(!file.exists(), "and the entry is poisoned");
                fs::write(&file, &stored).expect("entry");
            }
        }

        // the check covers the key, so an entry copied to another name is not
        // an entry there
        cache.write(&other, &stored);
        fs::copy(&file, dir.path().join("ir").join("ab").join(&other[2..])).expect("copy");
        assert!(cache.read(&other).is_none(), "an entry under another key");
    }

    #[test]
    fn key_distinguishes_nul_in_the_path_from_nul_in_the_system() {
        let dir = tempdir().unwrap();
        let cache = IrCache::locate(Some(dir.path().to_str().unwrap()), false).unwrap();
        let key = |path: &[u8], system: &str| {
            cache.key(
                path,
                b"builtins.currentSystem",
                system,
                b"/nix/store",
                "",
                false,
            )
        };
        assert_ne!(
            key(b"/t/f.nix\0left", "right"),
            key(b"/t/f.nix", "left\0right")
        );
    }

    /// The nesting cap is sized for the evaluator's stack, not a test
    /// thread's, so this case gets a stack of its own.
    #[test]
    fn nesting_past_the_cap_misses() {
        let mut deep = Vec::from(MAGIC.as_slice());
        deep.push(0); // no names
        deep.extend(iter::repeat_n(17u8, MAX_NEST as usize + 16)); // Not(Not(…
        let t = Builder::new()
            .stack_size(64 << 20)
            .spawn(move || {
                let (mut ev, _, base, span) = entry();
                deserialize(&mut ev, &deep, base, span, false).is_some()
            })
            .expect("spawn");
        assert!(!t.join().expect("decode"));
    }
}
