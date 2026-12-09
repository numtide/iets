//! Deterministic WebAssembly execution for `builtins.wasm` via Wasmtime.

use std::mem;
use std::ops::Range;
use std::ptr::NonNull;
use std::str::from_utf8;
use std::sync::atomic::Ordering;
use std::sync::{OnceLock, RwLock};
use std::time::Instant;

use smallvec::SmallVec;
use wasmtime::{
    Cache, CacheConfig, Caller, Config, Engine, Instance, InstanceAllocationStrategy, InstancePre,
    Linker, Memory, Module, PoolConcurrencyLimitError, PoolingAllocationConfig, Store, StoreLimits,
    StoreLimitsBuilder, Trap, TypedFunc, WasmParams, WasmResults,
};

use super::cbor;
use super::fifo::FifoCache;
use super::memo::{
    self, AccessStep, Forced, LazyGuard, LazyMemoEntry, MAX_LAZY_GUARD_BYTES, MAX_LAZY_GUARDS,
    MAX_MEMO_READ_BYTES, WasmMemo,
};
use crate::builtins::core::say;
use crate::builtins::paths;
use crate::builtins::store_hooks::DiskFile;
use crate::cachefs;
use crate::compile::canon_path;
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::events::Group;
use crate::parallel;
use crate::print::lexicographic_order;
use crate::runtime::{Attr, AttrsObj, Ctx, Value, ValueType, Word};
use crate::session::Session;
use crate::syntax::symbol::{FxHashMap, FxHashSet};
use crate::sys;
use crate::trace::{self, Obs};

type ValueId = u32;

/// Fixed per-call linear memory cap of 256 MiB, independent of host RAM.
const MAX_WASM_MEMORY_BYTES: usize = 256 * 1024 * 1024;
/// Fixed per-call table element cap, independent of host RAM.
const MAX_WASM_TABLE_ELEMENTS: usize = 100_000;
const MAX_WASM_MEMORIES: usize = 1;
const MAX_WASM_TABLES: usize = 16;
const POOL_INSTANCES: u32 = 32;
const POOL_TABLES: u32 = 64;
const MAX_CACHED_MODULES: usize = 256;
/// Fixed per-call fuel, about one unit per Wasm operator, shared by the start
/// function, `nix_wasm_init_v1`, the entry point and every `nix_wasm_alloc`.
/// Every host counts it the same, so a call runs out at the same point.
const MAX_WASM_FUEL: u64 = 10_000_000_000;
/// Fixed per-call cap on the `ValueId`s a call holds.
const MAX_WASM_VALUES: usize = 1 << 22;
/// Fixed per-call cap on the bytes of Nix values a guest asks the host to
/// build: strings, paths, lists, attrsets and applications.
const MAX_WASM_HOST_BYTES: usize = 256 * 1024 * 1024;
const WORD_BYTES: usize = size_of::<Word>();

/// A compiled, linked module and the blake3 hash of its bytes, which keys
/// the memo. Cloning it shares the compiled code. No copy of its source
/// stays with it: the rare call that finds the pool full reads the source
/// again (`ModuleSource`) and checks it against `hash`.
#[derive(Clone)]
struct CompiledModule {
    pre: InstancePre<HostState>,
    /// blake3 of the module's bytes.
    hash: [u8; 32],
}

/// Where a call's module came from, to read it again for the engine without
/// a pool.
#[derive(Clone, Copy)]
enum ModuleSource {
    /// The file a path value names.
    Path(Word),
    /// The `wat` attribute's string.
    Wat(Word),
}

impl ModuleSource {
    fn bytes(self, ev: &mut Evaluator, pos: Pos) -> EvalResult<Vec<u8>> {
        match self {
            ModuleSource::Path(w) => {
                let (at, shown, _) = paths::realise_file(ev, w, pos)?;
                Ok(paths::read_file_bytes_with_meta(ev, &at, &shown, pos)?.0)
            }
            ModuleSource::Wat(w) => Ok(ev
                .force_string_no_ctx(
                    w,
                    pos,
                    "while evaluating the 'wat' attribute of `builtins.wasm`",
                )?
                .to_vec()),
        }
    }
}

struct CachedPathModule {
    name: String,
    /// The file the module was read from, with a trusted mtime.
    obs: Obs,
    compiled: CompiledModule,
}

/// Shared Wasmtime engine, host linker, and compiled module caches owned by a `Session`.
pub(crate) struct WasmRuntime {
    engine_and_linker: OnceLock<Result<(Engine, Linker<HostState>), String>>,
    modules: RwLock<FifoCache<[u8; 32], CompiledModule>>,
    path_modules: RwLock<FifoCache<Vec<u8>, CachedPathModule>>,
    /// Runs a call when every slot of the pool is taken, as by nested calls
    /// through `call_function`, and a module no slot fits; a call never waits
    /// for a slot.
    on_demand: OnceLock<Result<(Engine, Linker<HostState>), String>>,
    on_demand_modules: RwLock<FifoCache<[u8; 32], InstancePre<HostState>>>,
}

impl Default for WasmRuntime {
    fn default() -> Self {
        Self {
            engine_and_linker: OnceLock::new(),
            modules: RwLock::new(FifoCache::new(MAX_CACHED_MODULES)),
            path_modules: RwLock::new(FifoCache::new(MAX_CACHED_MODULES)),
            on_demand: OnceLock::new(),
            on_demand_modules: RwLock::new(FifoCache::new(MAX_CACHED_MODULES)),
        }
    }
}

impl WasmRuntime {
    fn engine_and_linker(
        &self,
        session: &Session,
        pos: Pos,
    ) -> EvalResult<&(Engine, Linker<HostState>)> {
        self.engine_and_linker
            .get_or_init(|| make_engine_and_linker(session, true))
            .as_ref()
            .map_err(|msg| Error::boxed(ErrorKind::Eval, msg.clone(), pos))
    }

    /// The engine without a pool.
    fn on_demand_engine(
        &self,
        session: &Session,
        pos: Pos,
    ) -> EvalResult<&(Engine, Linker<HostState>)> {
        self.on_demand
            .get_or_init(|| make_engine_and_linker(session, false))
            .as_ref()
            .map_err(|msg| Error::boxed(ErrorKind::Eval, msg.clone(), pos))
    }

    /// `compiled`, compiled again from `source` for the engine without a
    /// pool. A source that changed since the call loaded it is an error: the
    /// call runs the module it loaded or none.
    fn on_demand_module(
        &self,
        ev: &mut Evaluator,
        compiled: &CompiledModule,
        source: ModuleSource,
        name: &str,
        pos: Pos,
    ) -> EvalResult<InstancePre<HostState>> {
        let found = self
            .on_demand_modules
            .read()
            .unwrap()
            .get(&compiled.hash)
            .cloned();
        if let Some(found) = found {
            return Ok(found);
        }
        let bytes = source.bytes(ev, pos)?;
        if *blake3::hash(&bytes).as_bytes() != compiled.hash {
            bail!(
                ErrorKind::Eval,
                pos,
                "Wasm module '{name}' changed while its call waited for an instance"
            );
        }
        let (engine, linker) = self.on_demand_engine(ev.session(), pos)?;
        let pre = compile_module(engine, linker, name, &bytes, pos)?;
        self.on_demand_modules
            .write()
            .unwrap()
            .insert(compiled.hash, pre.clone());
        Ok(pre)
    }

    fn compile_bytes(
        &self,
        session: &Session,
        name: &str,
        bytes: &[u8],
        pos: Pos,
    ) -> EvalResult<CompiledModule> {
        let hash = *blake3::hash(bytes).as_bytes();
        if let Some(found) = self.modules.read().unwrap().get(&hash).cloned() {
            return Ok(found);
        }

        let (engine, linker) = self.engine_and_linker(session, pos)?;
        // a module the pool has no slot for, such as one with a large
        // instance, runs without the pool, as on a host that cannot reserve
        // one; anything else fails there the same way
        let pre = match compile_module(engine, linker, name, bytes, pos) {
            Ok(pre) => pre,
            Err(_) => {
                let (engine, linker) = self.on_demand_engine(session, pos)?;
                compile_module(engine, linker, name, bytes, pos)?
            }
        };
        let compiled = CompiledModule { pre, hash };

        let mut cache = self.modules.write().unwrap();
        if let Some(existing) = cache.get(&hash).cloned() {
            return Ok(existing);
        }
        cache.insert(hash, compiled.clone());
        Ok(compiled)
    }

    /// Compiles the module file `path_word` names. A file on disk whose
    /// size, times and inode match the last compile reuses it without a read.
    fn load_path_module(
        &self,
        ev: &mut Evaluator,
        path_word: Word,
        pos: Pos,
    ) -> EvalResult<(CompiledModule, String)> {
        let (at, shown, _) = paths::realise_file(ev, path_word, pos)?;
        let disk = at.disk_file_meta();
        if let Some(d) = &disk
            && let Some(c) = self.path_modules.read().unwrap().get(&d.path)
            && let Obs::File { hash, .. } = c.obs
            && trace::opened_file_obs(&sys::from_native(&d.path), &d.meta, hash, d.stamp) == c.obs
        {
            // as this run's trace would have recorded the read
            ev.trace().file_hashed(&d.path, &d.meta, hash, d.stamp);
            return Ok((c.compiled.clone(), c.name.clone()));
        }

        let (bytes, read) = paths::read_file_bytes_with_meta(ev, &at, &shown, pos)?;
        let name = module_display_name(&shown);
        let compiled = self.compile_bytes(ev.session(), &name, &bytes, pos)?;
        // The observation comes from the file the bytes were read from, not
        // from the stat above: a link swapped in between cannot pair one
        // file's metadata with another's bytes. A stream such as procfs, or a
        // file still being written, is not cached.
        if let Some(DiskFile {
            path: disk_path,
            meta,
            stamp,
        }) = read
            && meta.is_file()
            && bytes.len() as u64 == meta.len()
        {
            let hash = trace::sha256(&bytes);
            let obs = trace::opened_file_obs(&sys::from_native(&disk_path), &meta, hash, stamp);
            if !matches!(
                obs,
                Obs::File {
                    mtime_ns: trace::UNTRUSTED_MTIME,
                    ..
                }
            ) {
                self.path_modules.write().unwrap().insert(
                    disk_path,
                    CachedPathModule {
                        name: name.clone(),
                        obs,
                        compiled: compiled.clone(),
                    },
                );
            }
        }
        Ok((compiled, name))
    }
}

fn compile_module(
    engine: &Engine,
    linker: &Linker<HostState>,
    name: &str,
    bytes: &[u8],
    pos: Pos,
) -> EvalResult<InstancePre<HostState>> {
    let module = Module::new(engine, bytes).map_err(|e| {
        Error::boxed(
            ErrorKind::Eval,
            format!("failed to compile Wasm module '{name}': {e}"),
            pos,
        )
    })?;

    for imp in module.imports() {
        if imp.module() == "wasi_snapshot_preview1" || imp.module().starts_with("wasi:") {
            bail!(
                ErrorKind::Eval,
                pos,
                "Wasm module '{}' imports '{}::{}', but WASI is disabled for deterministic evaluation",
                name,
                imp.module(),
                imp.name()
            );
        }
    }

    linker.instantiate_pre(&module).map_err(|e| {
        Error::boxed(
            ErrorKind::Eval,
            format!("linking Wasm module '{name}': {e}"),
            pos,
        )
    })
}

fn configure_base_engine(session: &Session) -> Config {
    let mut config = Config::new();
    // WebAssembly threads stay compiled out because Wasmtime's `threads` feature is off.
    config.cranelift_nan_canonicalization(true);
    config.wasm_relaxed_simd(false);
    config.memory_init_cow(true);
    config.consume_fuel(true);

    // Wasmtime's disk cache writes whenever it reads, so a read-only run
    // keeps compiled code in memory only: by the flag or by the setting
    let read_only = session.cache_read_only() || session.settings().cache_read_only;
    if session.settings().cache && !read_only {
        let cache_root = session
            .cache_dir()
            .cloned()
            .or_else(|| session.settings().cache_dir.clone())
            .or_else(|| cachefs::root(None));
        if let Some(dir) = cache_root.map(|root| root.join("wasmtime"))
            && cachefs::create_dir(&dir).is_ok()
        {
            let mut cache_cfg = CacheConfig::new();
            cache_cfg.with_directory(dir);
            if let Ok(cache) = Cache::new(cache_cfg) {
                config.cache(Some(cache));
            }
        }
    }
    config
}

/// Configures Wasmtime for deterministic execution across CPU architectures,
/// with the pooling allocator when `pooled` and the host can reserve it.
fn make_engine_and_linker(
    session: &Session,
    pooled: bool,
) -> Result<(Engine, Linker<HostState>), String> {
    let base = configure_base_engine(session);
    let pooled_engine = pooled.then(|| {
        let mut pooled_config = base.clone();
        let mut pool = PoolingAllocationConfig::new();
        pool.total_core_instances(POOL_INSTANCES);
        pool.total_memories(POOL_INSTANCES);
        pool.total_tables(POOL_TABLES);
        pool.max_memory_size(MAX_WASM_MEMORY_BYTES);
        pool.table_elements(MAX_WASM_TABLE_ELEMENTS);
        pool.max_memories_per_module(MAX_WASM_MEMORIES as u32);
        pool.max_tables_per_module(MAX_WASM_TABLES as u32);
        pooled_config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
        Engine::new(&pooled_config)
    });

    // without the pooling allocator's virtual memory reservation, on demand
    let engine = match pooled_engine {
        Some(Ok(engine)) => engine,
        _ => Engine::new(&base).map_err(|e| format!("failed to initialize Wasm engine: {e}"))?,
    };

    let mut linker = Linker::new(&engine);
    register_host_functions(&mut linker)
        .map_err(|e| format!("registering Wasm host functions: {e}"))?;
    Ok((engine, linker))
}

struct LoadedCall {
    compiled: CompiledModule,
    source: ModuleSource,
    name: String,
    function: String,
    strict: bool,
}

fn load_call_spec(ev: &mut Evaluator, cfg: Word, pos: Pos) -> EvalResult<LoadedCall> {
    let cfg = ev.force(cfg).map_err(|mut e| {
        e.add_trace(
            pos,
            "while evaluating the first argument to `builtins.wasm`",
        );
        e
    })?;

    match cfg.view() {
        Value::Path(_) => {
            let session = ev.session().clone();
            let (compiled, name) = session.wasm.load_path_module(ev, cfg, pos)?;
            Ok(LoadedCall {
                compiled,
                source: ModuleSource::Path(cfg),
                name,
                function: "main".to_string(),
                strict: false,
            })
        }
        Value::Attrs(attrs) => {
            let s_path = ev.s.path;
            let s_wat = ev.sym(b"wat");
            let s_function = ev.sym(b"function");
            let s_strict = ev.sym(b"strict");
            for attr in attrs.iter() {
                if attr.sym != s_path
                    && attr.sym != s_wat
                    && attr.sym != s_function
                    && attr.sym != s_strict
                {
                    bail!(
                        ErrorKind::Eval,
                        pos,
                        "unknown attribute '{}' in first argument to `builtins.wasm`",
                        ev.interner.name_str(attr.sym)
                    );
                }
            }

            let source = match (attrs.get(s_path), attrs.get(s_wat)) {
                (Some(path), None) => Ok(path),
                (None, Some(wat)) => Err(wat),
                (Some(_), Some(_)) => bail!(
                    ErrorKind::Eval,
                    pos,
                    "attributes 'path' and 'wat' in `builtins.wasm` are mutually exclusive"
                ),
                (None, None) => bail!(
                    ErrorKind::Eval,
                    pos,
                    "first argument to `builtins.wasm` is missing required 'path' or 'wat' attribute"
                ),
            };

            let Some(fn_attr) = attrs.get(s_function) else {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "first argument to `builtins.wasm` is missing required 'function' attribute"
                );
            };
            let fn_bytes = ev.force_string_no_ctx(
                fn_attr.cell.get(),
                pos,
                "while evaluating the 'function' attribute of `builtins.wasm`",
            )?;
            let function = String::from_utf8(fn_bytes.to_vec()).map_err(|_| {
                Error::boxed(
                    ErrorKind::Eval,
                    "attribute 'function' of `builtins.wasm` is not valid UTF-8",
                    pos,
                )
            })?;

            let strict = match attrs.get(s_strict) {
                Some(strict_attr) => {
                    let w = ev.force(strict_attr.cell.get()).map_err(|mut e| {
                        e.add_trace(
                            pos,
                            "while evaluating the 'strict' attribute of `builtins.wasm`",
                        );
                        e
                    })?;
                    match w.view() {
                        Value::Bool(b) => b,
                        _ => bail!(
                            ErrorKind::Type,
                            pos,
                            "attribute 'strict' of `builtins.wasm` must be a Boolean, got {}",
                            w.value_type().name()
                        ),
                    }
                }
                None => false,
            };

            let session = ev.session().clone();
            let (compiled, name, source) = match source {
                Ok(path) => {
                    let path = path.cell.get();
                    let (compiled, name) = session.wasm.load_path_module(ev, path, pos)?;
                    (compiled, name, ModuleSource::Path(path))
                }
                Err(wat) => {
                    let wat_bytes = ev.force_string_no_ctx(
                        wat.cell.get(),
                        pos,
                        "while evaluating the 'wat' attribute of `builtins.wasm`",
                    )?;
                    let name = "<inline wat>";
                    let compiled = session.wasm.compile_bytes(&session, name, wat_bytes, pos)?;
                    (
                        compiled,
                        name.to_string(),
                        ModuleSource::Wat(wat.cell.get()),
                    )
                }
            };

            Ok(LoadedCall {
                compiled,
                source,
                name,
                function,
                strict,
            })
        }
        _ => bail!(
            ErrorKind::Type,
            pos,
            "first argument to `builtins.wasm` must be a path or an attribute set, got {}",
            cfg.value_type().name()
        ),
    }
}

fn module_display_name(path: &[u8]) -> String {
    String::from_utf8_lossy(paths::base_name(path)).into_owned()
}

fn emit_wasm_event(
    ev: &Evaluator,
    module: &str,
    function: &str,
    hit: &str,
    elapsed_ns: u64,
    pos: Pos,
) {
    if let Some(mut rec) = ev.session().events.rec(Group::Wasm, "wasm-call") {
        let at = ev.describe_pos(pos);
        rec.set("module", module)
            .set("function", function)
            .set("hit", hit)
            .set("duration_us", elapsed_ns / 1000)
            .set("at", at.as_str());
    }
}

pub fn wasm_builtin(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let want_time = ev.session().settings().stats >= 1 || ev.session().events.on(Group::Wasm);
    let t0 = want_time.then(Instant::now);
    let call = load_call_spec(ev, args[0], pos)?;
    let memo = ev.wasm_memo.clone();
    memo.calls.fetch_add(1, Ordering::Relaxed);
    let result = call_memoized(ev, &memo, &call, args[1], pos);
    if let Some(start) = t0 {
        let ns = start.elapsed().as_nanos() as u64;
        memo.exec_ns.fetch_add(ns, Ordering::Relaxed);
        // a helper told to stop did not fail: it has no call to account for
        let hit = match &result {
            Ok((_, hit)) => Some(*hit),
            Err(e) if e.kind == ErrorKind::Cancelled => None,
            Err(_) => Some("error"),
        };
        if let Some(hit) = hit {
            emit_wasm_event(ev, &call.name, &call.function, hit, ns, pos);
        }
    }
    result.map(|(word, _)| word)
}

/// The result of `call` on `arg`, from the memo when an entry still holds,
/// and how it was found: `"memory"`, `"disk"` or `"miss"`.
fn call_memoized(
    ev: &mut Evaluator,
    memo: &WasmMemo,
    call: &LoadedCall,
    arg: Word,
    pos: Pos,
) -> EvalResult<(Word, &'static str)> {
    // Unless `strict = true` is set, do not force lazy thunks to build a
    // strict memo key: already-forced arguments use strict lookup, and lazy
    // arguments fall back to observed-path lookup.
    let arg_cbor = if call.strict {
        // all of it, even past a part with no CBOR form such as a function
        let arg = ev.force_deep(arg)?;
        cbor::try_encode_strict(ev, arg)?
    } else {
        cbor::try_encode_forced(ev, arg)
    };
    let hash = call.compiled.hash;
    let strict_key = arg_cbor.map(|c| memo::strict_key(&hash, &call.function, &c));
    let hit = match &strict_key {
        Some(key) => memo.lookup_strict(ev, key, pos)?,
        None => memo.lookup_lazy(ev, hash, &call.function, arg, pos)?,
    };
    if let Some(hit) = hit {
        return Ok((hit.word, if hit.from_disk { "disk" } else { "memory" }));
    }

    memo.cache_misses.fetch_add(1, Ordering::Relaxed);
    let track_lazy = strict_key.is_none();
    // forced outside `run_pinned`, so evaluating the result can park and fan out
    let (val, mut meta) = execute(ev, call, arg, track_lazy, pos)
        .and_then(|(w, meta)| Ok((ev.force(w)?, meta)))
        .map_err(|mut e| {
            if e.kind != ErrorKind::Cancelled {
                e.add_trace(pos, "while executing a Wasm module");
            }
            e
        })?;
    if meta.impure {
        return Ok((val, "miss"));
    }
    // what the argument handed the guest, as given and as forced since
    let passed: FxHashSet<Word> = (meta.passed.iter())
        .flat_map(|w| [*w].into_iter().chain(w.peek_forced()))
        .collect();
    let Some(result_cbor) = cbor::try_encode_result(ev, val, &passed) else {
        return Ok((val, "miss"));
    };
    if let Some(key) = strict_key {
        memo.store_strict(ev, key, meta.reads, val, &result_cbor);
    } else if meta.record_lazy {
        if let Some(path) = meta.return_origin.take() {
            // the call forced its result only to the outermost constructor
            let guard = LazyGuard::Leaf {
                path,
                cbor: result_cbor.clone(),
                forced: Forced::Top,
            };
            meta.guard_bytes += guard.held_bytes();
            meta.guards.push(guard);
        }
        let guards = memo::drop_covered_presence(meta.guards);
        // the caps hold for the row as stored, its return guard too: past
        // them it would not decode, and would take its bucket with it
        if guards.len() > MAX_LAZY_GUARDS || meta.guard_bytes > MAX_LAZY_GUARD_BYTES {
            return Ok((val, "miss"));
        }
        memo.store_lazy(
            ev,
            hash,
            &call.function,
            LazyMemoEntry::new(guards, meta.reads, val, result_cbor),
        );
    }
    Ok((val, "miss"))
}

/// What a call did that decides whether and how its result is memoized.
#[derive(Default)]
struct CallMeta {
    reads: Vec<Obs>,
    guards: Vec<LazyGuard>,
    /// What `guards` hold, which `MAX_LAZY_GUARD_BYTES` caps.
    guard_bytes: usize,
    /// The call applied a function, warned, or read what no observation
    /// vouches for: its result is not memoized.
    impure: bool,
    record_lazy: bool,
    return_origin: Option<Vec<AccessStep>>,
    /// Every value the guest was handed from the argument.
    passed: Vec<Word>,
}

/// How a value was reached from the root argument, for lazy guards.
enum Origin {
    Root,
    /// The parent value and the step taken from it.
    Child(ValueId, AccessStep),
}

struct HostState {
    // Valid for the synchronous lifetime of `execute`. The owning `Store` drops
    // before `parallel::run_pinned` releases `ev`.
    ev: NonNull<Evaluator>,
    pos: Pos,
    module_name: String,
    function_name: Option<String>,
    /// Index 0 holds `Word::EMPTY` so `ValueId` 0 marks an absent value.
    values: Vec<Word>,
    /// Where each value came from, while lazy guards are recorded.
    origins: Vec<Option<Origin>>,
    /// A strict memo key covers the argument, so only reads guard the result.
    strict: bool,
    memory: Option<Memory>,
    alloc_fn: Option<TypedFunc<(i32, i32), i32>>,
    host_error: Option<Box<Error>>,
    /// The entries of the last attrset `copy_attrset` or `copy_attrname`
    /// indexed, in bytewise name order.
    attr_order: Option<(ValueId, Vec<&'static Attr>)>,
    meta: CallMeta,
    /// Where each subject of `meta.reads` is, to find repeats.
    read_index: FxHashMap<(u8, Vec<u8>, u8), usize>,
    /// What `meta.reads` and `read_index` hold, which `MAX_MEMO_READ_BYTES`
    /// caps.
    read_bytes: usize,
    /// Bytes charged against `MAX_WASM_HOST_BYTES`.
    host_bytes: usize,
    limits: StoreLimits,
}

impl HostState {
    fn new(ev: NonNull<Evaluator>, pos: Pos, module_name: String, record_lazy: bool) -> Self {
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_WASM_MEMORY_BYTES)
            .table_elements(MAX_WASM_TABLE_ELEMENTS)
            .memories(MAX_WASM_MEMORIES)
            .tables(MAX_WASM_TABLES)
            .trap_on_grow_failure(true)
            .build();
        let mut values = Vec::with_capacity(64);
        values.push(Word::EMPTY);
        Self {
            ev,
            pos,
            module_name,
            function_name: None,
            values,
            origins: if record_lazy { vec![None] } else { Vec::new() },
            strict: !record_lazy,
            memory: None,
            alloc_fn: None,
            host_error: None,
            attr_order: None,
            meta: CallMeta {
                record_lazy,
                ..CallMeta::default()
            },
            read_index: FxHashMap::default(),
            read_bytes: 0,
            host_bytes: 0,
            limits,
        }
    }

    /// Borrows the active evaluator during a synchronous host call.
    fn ev_mut(&mut self) -> &mut Evaluator {
        // SAFETY: `execute` owns `&mut Evaluator` through `parallel::run_pinned`
        // for the lifetime of `Store`. Host callbacks run sequentially on one
        // thread with exclusive access to `HostState`.
        unsafe { self.ev.as_mut() }
    }

    fn ev(&self) -> &Evaluator {
        // SAFETY: as for `ev_mut`.
        unsafe { self.ev.as_ref() }
    }

    /// Whether a file, directory or stat observation can still guard a
    /// memo entry.
    fn want_read_obs(&self) -> bool {
        !self.meta.impure && (self.strict || self.meta.record_lazy)
    }

    /// The result depends on more than the argument and the reads.
    fn mark_impure(&mut self) {
        self.meta.impure = true;
        self.meta.reads = Vec::new();
        self.meta.passed = Vec::new();
        self.read_index = FxHashMap::default();
        self.disable_lazy();
    }

    /// Adds `obs` to the reads that guard the result, once. A second
    /// observation of its subject that disagrees, as of a file that changed
    /// between two reads, leaves the call unmemoized, as reads past
    /// `MAX_MEMO_READ_BYTES` do: no state of the files holds both, and a
    /// guest probing without end holds nothing for it.
    fn push_read(&mut self, obs: Obs) {
        if !self.want_read_obs() {
            return;
        }
        let (kind, subject, flag) = obs.dedupe_key();
        let key = (kind, subject.into_owned(), flag);
        match self.read_index.get(&key) {
            Some(&i) if self.meta.reads[i] == obs => return,
            Some(_) => return self.mark_impure(),
            None => {}
        }
        let target = match &obs {
            Obs::Canon { target, .. } | Obs::ReadLink { target, .. } => {
                target.as_ref().map_or(0, Vec::len)
            }
            _ => 0,
        };
        self.read_bytes += size_of::<Obs>() + 2 * key.1.len() + target;
        if self.read_bytes > MAX_MEMO_READ_BYTES {
            return self.mark_impure();
        }
        self.read_index.insert(key, self.meta.reads.len());
        self.meta.reads.push(obs);
    }

    fn disable_lazy(&mut self) {
        self.meta.record_lazy = false;
        self.meta.guards.clear();
        self.meta.guard_bytes = 0;
        self.origins.clear();
    }

    fn push_guard(&mut self, guard: LazyGuard) {
        if !self.meta.record_lazy {
            return;
        }
        let bytes = guard.held_bytes();
        if self.meta.guards.len() >= MAX_LAZY_GUARDS
            || self.meta.guard_bytes + bytes > MAX_LAZY_GUARD_BYTES
        {
            self.disable_lazy();
            return;
        }
        self.meta.guard_bytes += bytes;
        self.meta.guards.push(guard);
    }

    fn has_origin(&self, id: ValueId) -> bool {
        self.origins.get(id as usize).is_some_and(Option::is_some)
    }

    /// The path from the root argument to `id`, if it was reached from it.
    fn origin_path(&self, id: ValueId) -> Option<Vec<AccessStep>> {
        let mut steps = Vec::new();
        let mut cur = id;
        loop {
            match self.origins.get(cur as usize)?.as_ref()? {
                Origin::Root => break,
                Origin::Child(parent, step) => {
                    steps.push(step.clone());
                    cur = *parent;
                }
            }
        }
        steps.reverse();
        Some(steps)
    }

    /// Guards the call on `w`, the value of `id`, if it came from the root
    /// argument, which the call forced as far as `forced` says. A value with
    /// no canonical CBOR, such as an unforced thunk, ends lazy tracking.
    fn record_leaf_guard(&mut self, id: ValueId, w: Word, forced: Forced) {
        if !self.has_origin(id) {
            return;
        }
        let encoded = cbor::try_encode_forced(self.ev(), w);
        match (encoded, self.origin_path(id)) {
            (Some(cbor), Some(path)) => self.push_guard(LazyGuard::Leaf { path, cbor, forced }),
            _ => self.disable_lazy(),
        }
    }

    /// Hands the guest `w`, which it reached in the argument, from `origin`
    /// when lazy guards are recorded.
    fn add_value_with_origin(&mut self, w: Word, origin: Option<Origin>) -> EvalResult<ValueId> {
        if !self.meta.impure {
            self.meta.passed.push(w);
        }
        self.push_value(w, origin)
    }

    fn push_value(&mut self, w: Word, origin: Option<Origin>) -> EvalResult<ValueId> {
        if self.values.len() >= MAX_WASM_VALUES {
            bail!(
                ErrorKind::Eval,
                self.pos,
                "Wasm module '{}' holds more than {MAX_WASM_VALUES} values in one call",
                self.module_name
            );
        }
        let id = self.values.len() as ValueId;
        self.values.push(w);
        if self.meta.record_lazy {
            self.origins.push(origin);
        }
        Ok(id)
    }

    /// Hands the guest `w`, which the host built for it.
    fn add_value(&mut self, w: Word) -> EvalResult<ValueId> {
        self.push_value(w, None)
    }

    /// Counts `bytes` of Nix values about to be built for the guest.
    fn charge(&mut self, bytes: usize) -> EvalResult<()> {
        self.host_bytes = self.host_bytes.saturating_add(bytes);
        if self.host_bytes > MAX_WASM_HOST_BYTES {
            bail!(
                ErrorKind::Eval,
                self.pos,
                "Wasm module '{}' asked the host for more than {} MiB of values in one call",
                self.module_name,
                MAX_WASM_HOST_BYTES >> 20
            );
        }
        Ok(())
    }

    fn get_value(&self, id: ValueId) -> EvalResult<Word> {
        if id == 0 {
            bail!(ErrorKind::Eval, self.pos, "invalid ValueId 0 from Wasm");
        }
        self.values.get(id as usize).copied().ok_or_else(|| {
            Error::boxed(
                ErrorKind::Eval,
                format!("invalid ValueId {id} from Wasm"),
                self.pos,
            )
        })
    }

    fn memory(&self) -> EvalResult<Memory> {
        self.memory.ok_or_else(|| self.no_memory())
    }

    fn no_memory(&self) -> Box<Error> {
        Error::boxed(
            ErrorKind::Eval,
            format!(
                "Wasm module '{}' does not export linear memory 'memory'",
                self.module_name
            ),
            self.pos,
        )
    }
}

/// The calling instance's `memory`. A start function runs inside
/// `instantiate`, before `execute` stores the export, so look it up here.
fn guest_memory(caller: &mut Caller<'_, HostState>) -> EvalResult<Memory> {
    if let Some(mem) = caller.data().memory {
        return Ok(mem);
    }
    let mem = caller
        .get_export("memory")
        .and_then(|e| e.into_memory())
        .ok_or_else(|| caller.data().no_memory())?;
    caller.data_mut().memory = Some(mem);
    Ok(mem)
}

fn take_host_or_trap(state: &mut HostState, err: wasmtime::Error, fallback: String) -> Box<Error> {
    if let Some(host_err) = state.host_error.take() {
        return host_err;
    }
    if err.downcast_ref::<Trap>() == Some(&Trap::OutOfFuel) {
        return Error::boxed(
            ErrorKind::Eval,
            format!("{fallback}: out of fuel (the budget of one call is {MAX_WASM_FUEL})"),
            state.pos,
        );
    }
    Error::boxed(ErrorKind::Eval, format!("{fallback}: {err}"), state.pos)
}

fn new_store(
    engine: &Engine,
    ev: NonNull<Evaluator>,
    pos: Pos,
    module_name: &str,
    record_lazy: bool,
) -> EvalResult<Store<HostState>> {
    let mut store = Store::new(
        engine,
        HostState::new(ev, pos, module_name.to_string(), record_lazy),
    );
    store.limiter(|state| &mut state.limits);
    store
        .set_fuel(MAX_WASM_FUEL)
        .map_err(|e| Error::boxed(ErrorKind::Eval, format!("setting Wasm fuel: {e}"), pos))?;
    Ok(store)
}

fn typed_export<P: WasmParams, R: WasmResults>(
    instance: &Instance,
    store: &mut Store<HostState>,
    module_name: &str,
    export_name: &str,
    sig_desc: &str,
    pos: Pos,
) -> EvalResult<Option<TypedFunc<P, R>>> {
    let Some(ext) = instance.get_export(&mut *store, export_name) else {
        return Ok(None);
    };
    let Some(func) = ext.into_func() else {
        bail!(
            ErrorKind::Eval,
            pos,
            "export '{}' of Wasm module '{}' is not a function",
            export_name,
            module_name
        );
    };
    func.typed(&*store)
        .map(Some)
        .map_err(|e| {
            Error::boxed(
                ErrorKind::Eval,
                format!(
                    "Wasm function '{export_name}' of module '{module_name}' must have signature {sig_desc}: {e}"
                ),
                pos,
            )
        })
}

/// Runs `call` on `arg` and returns its result unforced. The `Store`, and
/// with it every pointer to `ev`, is gone when this returns.
fn execute(
    ev: &mut Evaluator,
    call: &LoadedCall,
    arg: Word,
    record_lazy: bool,
    pos: Pos,
) -> EvalResult<(Word, CallMeta)> {
    let module_name = call.name.as_str();
    let function_name = call.function.as_str();
    let pre = &call.compiled.pre;
    parallel::run_pinned(ev, |ev| {
        let session = ev.session().clone();
        let ev_ptr = NonNull::from(&mut *ev);
        let mut store = new_store(pre.module().engine(), ev_ptr, pos, module_name, record_lazy)?;
        let mut instantiated = pre.instantiate(&mut store);
        // allocation fails before any guest code runs, so this is a clean retry
        if matches!(&instantiated, Err(e) if e.is::<PoolConcurrencyLimitError>()) {
            // the store's pointer to `ev` goes before the source is read again,
            // and the new store takes one made after that use of `ev`
            drop(store);
            let pre =
                session
                    .wasm
                    .on_demand_module(ev, &call.compiled, call.source, module_name, pos)?;
            let ev_ptr = NonNull::from(&mut *ev);
            store = new_store(pre.module().engine(), ev_ptr, pos, module_name, record_lazy)?;
            instantiated = pre.instantiate(&mut store);
        }
        let instance = instantiated.map_err(|e| {
            take_host_or_trap(
                store.data_mut(),
                e,
                format!("instantiating Wasm module '{module_name}' failed"),
            )
        })?;

        store.data_mut().memory = instance.get_memory(&mut store, "memory");
        store.data().memory()?;

        store.data_mut().alloc_fn = typed_export::<(i32, i32), i32>(
            &instance,
            &mut store,
            module_name,
            "nix_wasm_alloc",
            "(i32, i32) -> i32",
            pos,
        )?;

        if let Some(init) = typed_export::<(), ()>(
            &instance,
            &mut store,
            module_name,
            "nix_wasm_init_v1",
            "() -> ()",
            pos,
        )? {
            init.call(&mut store, ()).map_err(|e| {
                take_host_or_trap(
                    store.data_mut(),
                    e,
                    format!("Wasm trap in 'nix_wasm_init_v1' of module '{module_name}'"),
                )
            })?;
        }

        let Some(entry) = typed_export::<i32, i32>(
            &instance,
            &mut store,
            module_name,
            function_name,
            "(i32) -> i32",
            pos,
        )?
        else {
            bail!(
                ErrorKind::Eval,
                pos,
                "Wasm module '{}' does not export function '{}'",
                module_name,
                function_name
            );
        };

        let arg_id = store
            .data_mut()
            .add_value_with_origin(arg, Some(Origin::Root))?;
        store.data_mut().function_name = Some(function_name.to_string());

        let ret_raw = entry.call(&mut store, arg_id.cast_signed()).map_err(|e| {
            take_host_or_trap(
                store.data_mut(),
                e,
                format!("Wasm trap in function '{function_name}' of module '{module_name}'"),
            )
        })?;

        let ret_id = ret_raw.cast_unsigned();
        let ret = store.data().get_value(ret_id)?;
        let state = store.data_mut();
        let return_origin = state.origin_path(ret_id);
        let mut meta = mem::take(&mut state.meta);
        meta.return_origin = return_origin;
        Ok((ret, meta))
    })
}

fn run_host<T>(
    caller: &mut Caller<'_, HostState>,
    f: impl FnOnce(&mut Caller<'_, HostState>) -> EvalResult<T>,
) -> wasmtime::Result<T> {
    if parallel::force::bail_requested(caller.data_mut().ev_mut()) {
        caller.data_mut().host_error = Some(Error::boxed(
            ErrorKind::Cancelled,
            "cancelled",
            caller.data().pos,
        ));
        return Err(wasmtime::Error::msg("cancelled"));
    }
    match f(caller) {
        Ok(v) => Ok(v),
        Err(err) => {
            let msg = err.msg.clone();
            caller.data_mut().host_error = Some(err);
            Err(wasmtime::Error::msg(msg))
        }
    }
}

fn guest_range(data_len: usize, ptr: u32, len: usize, pos: Pos) -> EvalResult<Range<usize>> {
    let start = ptr as usize;
    match start.checked_add(len) {
        Some(end) if end <= data_len => Ok(start..end),
        _ => bail!(
            ErrorKind::Eval,
            pos,
            "Wasm memory access out of bounds (offset {ptr}, length {len}, memory size {data_len})"
        ),
    }
}

/// The bytes of `count` guest records of `size` bytes each at `ptr`.
fn guest_array(
    data_len: usize,
    ptr: u32,
    count: u32,
    size: usize,
    pos: Pos,
) -> EvalResult<Range<usize>> {
    match (count as usize).checked_mul(size) {
        Some(len) => guest_range(data_len, ptr, len, pos),
        None => bail!(
            ErrorKind::Eval,
            pos,
            "Wasm memory access out of bounds (offset {ptr}, count {count})"
        ),
    }
}

fn guest_slice<'a>(
    caller: &'a mut Caller<'_, HostState>,
    ptr: u32,
    len: usize,
) -> EvalResult<&'a [u8]> {
    let pos = caller.data().pos;
    let mem = guest_memory(caller)?;
    let data = mem.data(caller);
    let range = guest_range(data.len(), ptr, len, pos)?;
    Ok(&data[range])
}

fn guest_slice_mut<'a>(
    caller: &'a mut Caller<'_, HostState>,
    ptr: u32,
    len: usize,
) -> EvalResult<&'a mut [u8]> {
    let pos = caller.data().pos;
    let mem = guest_memory(caller)?;
    let data = mem.data_mut(caller);
    let range = guest_range(data.len(), ptr, len, pos)?;
    Ok(&mut data[range])
}

fn with_guest_bytes_and_state<R>(
    caller: &mut Caller<'_, HostState>,
    ptr: u32,
    len: usize,
    f: impl FnOnce(&[u8], &mut HostState) -> EvalResult<R>,
) -> EvalResult<R> {
    let pos = caller.data().pos;
    let mem = guest_memory(caller)?;
    let (data, state) = mem.data_and_store_mut(&mut *caller);
    let range = guest_range(data.len(), ptr, len, pos)?;
    f(&data[range], state)
}

/// The values of the `count` `ValueId`s at `ptr`, each guarded as a leaf.
fn read_value_ids(
    caller: &mut Caller<'_, HostState>,
    ptr: u32,
    count: u32,
) -> EvalResult<SmallVec<[Word; 16]>> {
    caller
        .data_mut()
        .charge((count as usize).saturating_mul(WORD_BYTES))?;
    let mem = guest_memory(caller)?;
    let (data, state) = mem.data_and_store_mut(&mut *caller);
    let range = guest_array(data.len(), ptr, count, 4, state.pos)?;
    data[range]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| {
            let id = u32::from_le_bytes(*chunk);
            let w = state.get_value(id)?;
            // passed on unread, into a list or a call
            state.record_leaf_guard(id, w, Forced::Not);
            Ok(w)
        })
        .collect()
}

fn alloc_in_guest(caller: &mut Caller<'_, HostState>, size: u32, align: u32) -> EvalResult<u32> {
    let pos = caller.data().pos;
    if align == 0 || !align.is_power_of_two() {
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid guest allocation alignment {align}"
        );
    }
    let Some(alloc_fn) = caller.data().alloc_fn.clone() else {
        bail!(
            ErrorKind::Eval,
            pos,
            "Wasm module '{}' does not export 'nix_wasm_alloc'",
            caller.data().module_name
        );
    };
    let raw = alloc_fn
        .call(&mut *caller, (size.cast_signed(), align.cast_signed()))
        .map_err(|e| {
            take_host_or_trap(caller.data_mut(), e, "'nix_wasm_alloc' trapped".to_string())
        })?;
    let ptr = raw.cast_unsigned();
    if !ptr.is_multiple_of(align) {
        bail!(
            ErrorKind::Eval,
            pos,
            "'nix_wasm_alloc' of Wasm module '{}' returned a misaligned pointer {ptr}",
            caller.data().module_name
        );
    }
    Ok(ptr)
}

/// The length of `bytes` as the guest sees it.
fn guest_len(bytes: &[u8], what: &str, pos: Pos) -> EvalResult<u32> {
    u32::try_from(bytes.len()).map_err(|_| {
        Error::boxed(
            ErrorKind::Eval,
            format!(
                "{what} is too large to process in Wasm (size: {})",
                bytes.len()
            ),
            pos,
        )
    })
}

fn copy_into_guest(
    caller: &mut Caller<'_, HostState>,
    bytes: &[u8],
    ptr: u32,
    max_len: u32,
    what: &str,
) -> EvalResult<u32> {
    let total = guest_len(bytes, what, caller.data().pos)?;
    if total <= max_len {
        let dst = guest_slice_mut(caller, ptr, bytes.len())?;
        dst.copy_from_slice(bytes);
    }
    Ok(total)
}

/// Copies `bytes` into a new guest allocation; the packed pointer and length.
fn alloc_copy_into_guest(
    caller: &mut Caller<'_, HostState>,
    bytes: &[u8],
    what: &str,
) -> EvalResult<i64> {
    let total = guest_len(bytes, what, caller.data().pos)?;
    let ptr = alloc_in_guest(caller, total, 1)?;
    guest_slice_mut(caller, ptr, bytes.len())?.copy_from_slice(bytes);
    Ok(pack_ptr_len(ptr, total))
}

/// Copies `bytes` into the guest buffer at `ptr` when it holds them, else
/// into a new allocation; the packed pointer and length.
fn write_or_alloc_guest(
    caller: &mut Caller<'_, HostState>,
    bytes: &[u8],
    ptr: u32,
    len: u32,
    what: &str,
) -> EvalResult<i64> {
    let total = copy_into_guest(caller, bytes, ptr, len, what)?;
    if total <= len {
        Ok(pack_ptr_len(ptr, total))
    } else {
        alloc_copy_into_guest(caller, bytes, what)
    }
}

fn pack_ptr_len(ptr: u32, len: u32) -> i64 {
    ((u64::from(len) << 32) | u64::from(ptr)).cast_signed()
}

macro_rules! bind_host {
    ($linker:expr, $( $name:literal => $func:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty ),* $(,)?) => {
        $(
            $linker.func_wrap(
                "env",
                $name,
                |mut caller: Caller<'_, HostState>, $($arg : $ty),*| -> wasmtime::Result<$ret> {
                    run_host(&mut caller, |c| $func(c, $($arg),*))
                },
            )?;
        )*
    };
}

fn register_host_functions(linker: &mut Linker<HostState>) -> wasmtime::Result<()> {
    bind_host!(linker,
        "panic" => host_panic(ptr: u32, len: u32) -> (),
        "warn" => host_warn(ptr: u32, len: u32) -> (),
        "get_type" => host_get_type(id: u32) -> u32,
        "make_int" => host_make_int(n: i64) -> u32,
        "get_int" => host_get_int(id: u32) -> i64,
        "make_float" => host_make_float(x: f64) -> u32,
        "get_float" => host_get_float(id: u32) -> f64,
        "make_string" => host_make_string(ptr: u32, len: u32) -> u32,
        "copy_string" => host_copy_string(id: u32, ptr: u32, max_len: u32) -> u32,
        "make_path" => host_make_path(base_id: u32, ptr: u32, len: u32) -> u32,
        "copy_path" => host_copy_path(id: u32, ptr: u32, max_len: u32) -> u32,
        "make_bool" => host_make_bool(b: i32) -> u32,
        "get_bool" => host_get_bool(id: u32) -> i32,
        "make_null" => host_make_null() -> u32,
        "make_list" => host_make_list(ptr: u32, len: u32) -> u32,
        "copy_list" => host_copy_list(id: u32, ptr: u32, max_len: u32) -> u32,
        "make_attrset" => host_make_attrset(ptr: u32, len: u32) -> u32,
        "copy_attrset" => host_copy_attrset(id: u32, ptr: u32, max_len: u32) -> u32,
        "copy_attrname" => host_copy_attrname(id: u32, idx: u32, ptr: u32, len: u32) -> (),
        "get_attrset" => host_get_attrset(id: u32, ptr: u32, len: u32) -> i64,
        "get_attr" => host_get_attr(id: u32, ptr: u32, len: u32) -> u32,
        "call_function" => host_call_function(fun_id: u32, ptr: u32, len: u32) -> u32,
        "make_app" => host_make_app(fun_id: u32, ptr: u32, len: u32) -> u32,
        "read_file" => host_read_file(path_id: u32, ptr: u32, len: u32) -> u32,
        "read_file_v2" => host_read_file_v2(path_id: u32) -> i64,
        "read_dir" => host_read_dir(path_id: u32) -> u32,
        "path_exists" => host_path_exists(path_id: u32) -> i32,
        "from_cbor" => host_from_cbor(ptr: u32, len: u32) -> u32,
        "to_cbor" => host_to_cbor(id: u32, ptr: u32, len: u32) -> i64,
    );
    Ok(())
}

fn host_panic(caller: &mut Caller<'_, HostState>, ptr: u32, len: u32) -> EvalResult<()> {
    let msg = String::from_utf8_lossy(guest_slice(caller, ptr, len as usize)?).into_owned();
    bail!(ErrorKind::Eval, caller.data().pos, "Wasm panic: {msg}")
}

fn host_warn(caller: &mut Caller<'_, HostState>, ptr: u32, len: u32) -> EvalResult<()> {
    let pos = caller.data().pos;
    if parallel::journal(caller.data_mut().ev_mut()) {
        bail!(ErrorKind::Cancelled, pos, "cancelled");
    }
    caller.data_mut().mark_impure();
    let msg = String::from_utf8_lossy(guest_slice(caller, ptr, len as usize)?).into_owned();
    let line = match &caller.data().function_name {
        Some(f) => format!(
            "evaluation warning: '{}' function '{}': {}",
            caller.data().module_name,
            f,
            msg
        ),
        None => format!(
            "evaluation warning: '{}': {}",
            caller.data().module_name,
            msg
        ),
    };
    say(caller.data_mut().ev_mut(), line);
    Ok(())
}

fn host_get_type(caller: &mut Caller<'_, HostState>, id: ValueId) -> EvalResult<u32> {
    let w = caller.data().get_value(id)?;
    let forced = caller.data_mut().ev_mut().force(w)?;
    let ty = forced.value_type();
    match ty {
        ValueType::Attrs | ValueType::List | ValueType::Function => {
            // a type alone does not guard a container's contents
            if caller.data().has_origin(id) {
                caller.data_mut().disable_lazy();
            }
        }
        _ => caller.data_mut().record_leaf_guard(id, forced, Forced::Top),
    }
    Ok(match ty {
        ValueType::Int => 1,
        ValueType::Float => 2,
        ValueType::Bool => 3,
        ValueType::String => 4,
        ValueType::Path => 5,
        ValueType::Null => 6,
        ValueType::Attrs => 7,
        ValueType::List => 8,
        ValueType::Function => 9,
    })
}

fn host_make_int(caller: &mut Caller<'_, HostState>, n: i64) -> EvalResult<ValueId> {
    let w = caller.data_mut().ev_mut().mk_int(n);
    caller.data_mut().add_value(w)
}

fn host_get_int(caller: &mut Caller<'_, HostState>, id: ValueId) -> EvalResult<i64> {
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let ev = caller.data_mut().ev_mut();
    let forced = ev.force(w)?;
    let n = ev.force_int(forced, pos, "while evaluating a value from Wasm")?;
    caller.data_mut().record_leaf_guard(id, forced, Forced::Top);
    Ok(n)
}

fn host_make_float(caller: &mut Caller<'_, HostState>, x: f64) -> EvalResult<ValueId> {
    let x = if x.is_nan() { f64::NAN } else { x };
    let w = caller.data_mut().ev_mut().mk_float(x);
    caller.data_mut().add_value(w)
}

fn host_get_float(caller: &mut Caller<'_, HostState>, id: ValueId) -> EvalResult<f64> {
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let ev = caller.data_mut().ev_mut();
    let forced = ev.force(w)?;
    let x = ev.force_float(forced, pos, "while evaluating a value from Wasm")?;
    caller.data_mut().record_leaf_guard(id, forced, Forced::Top);
    Ok(if x.is_nan() { f64::NAN } else { x })
}

fn host_make_string(caller: &mut Caller<'_, HostState>, ptr: u32, len: u32) -> EvalResult<ValueId> {
    caller.data_mut().charge(len as usize)?;
    with_guest_bytes_and_state(caller, ptr, len as usize, |bytes, state| {
        if bytes.contains(&0) {
            bail!(
                ErrorKind::Eval,
                state.pos,
                "make_string: Nix string cannot contain a NUL byte"
            );
        }
        let w = state.ev_mut().mk_string(bytes);
        state.add_value(w)
    })
}

fn host_copy_string(
    caller: &mut Caller<'_, HostState>,
    id: ValueId,
    ptr: u32,
    max_len: u32,
) -> EvalResult<u32> {
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let ev = caller.data_mut().ev_mut();
    let forced = ev.force(w)?;
    let s = ev.force_string(forced, pos, "while evaluating a value from Wasm")?;
    caller.data_mut().record_leaf_guard(id, forced, Forced::Top);
    copy_into_guest(caller, s.bytes, ptr, max_len, "string")
}

fn host_make_path(
    caller: &mut Caller<'_, HostState>,
    base_id: ValueId,
    ptr: u32,
    len: u32,
) -> EvalResult<ValueId> {
    let base_w = caller.data().get_value(base_id)?;
    let pos = caller.data().pos;
    let forced = caller.data_mut().ev_mut().force(base_w)?;
    let Value::Path(base) = forced.view() else {
        bail!(ErrorKind::Type, pos, "make_path expects a path value");
    };
    caller
        .data_mut()
        .record_leaf_guard(base_id, forced, Forced::Top);
    let base_bytes = base.path;
    caller
        .data_mut()
        .charge(base_bytes.len() + 1 + len as usize)?;
    with_guest_bytes_and_state(caller, ptr, len as usize, |rel, state| {
        if rel.contains(&0) {
            bail!(
                ErrorKind::Eval,
                pos,
                "make_path: Nix path cannot contain a NUL byte"
            );
        }
        let joined = if rel.starts_with(b"/") {
            canon_path(rel)
        } else {
            let mut buf = Vec::with_capacity(base_bytes.len() + 1 + rel.len());
            buf.extend_from_slice(base_bytes);
            buf.push(b'/');
            buf.extend_from_slice(rel);
            canon_path(&buf)
        };
        let w = state.ev_mut().arena.mk_path(&joined);
        state.add_value(w)
    })
}

fn host_copy_path(
    caller: &mut Caller<'_, HostState>,
    id: ValueId,
    ptr: u32,
    max_len: u32,
) -> EvalResult<u32> {
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let forced = caller.data_mut().ev_mut().force(w)?;
    let Value::Path(p) = forced.view() else {
        bail!(ErrorKind::Type, pos, "copy_path expects a path value");
    };
    caller.data_mut().record_leaf_guard(id, forced, Forced::Top);
    copy_into_guest(caller, p.path, ptr, max_len, "path")
}

fn host_make_bool(caller: &mut Caller<'_, HostState>, b: i32) -> EvalResult<ValueId> {
    caller.data_mut().add_value(Word::from_bool(b != 0))
}

fn host_get_bool(caller: &mut Caller<'_, HostState>, id: ValueId) -> EvalResult<i32> {
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let ev = caller.data_mut().ev_mut();
    let forced = ev.force(w)?;
    let b = ev.force_bool(forced, pos, "while evaluating a value from Wasm")?;
    caller.data_mut().record_leaf_guard(id, forced, Forced::Top);
    Ok(i32::from(b))
}

fn host_make_null(caller: &mut Caller<'_, HostState>) -> EvalResult<ValueId> {
    caller.data_mut().add_value(Word::NULL)
}

fn host_make_list(caller: &mut Caller<'_, HostState>, ptr: u32, len: u32) -> EvalResult<ValueId> {
    let items = read_value_ids(caller, ptr, len)?;
    let w = caller.data_mut().ev_mut().mk_list(&items);
    caller.data_mut().add_value(w)
}

fn host_copy_list(
    caller: &mut Caller<'_, HostState>,
    id: ValueId,
    ptr: u32,
    max_len: u32,
) -> EvalResult<u32> {
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let list = caller
        .data_mut()
        .ev_mut()
        .force_list(w, pos, "while getting a list from Wasm")?;
    let count = list.len;
    if let Some(path) = caller.data().origin_path(id) {
        caller
            .data_mut()
            .push_guard(LazyGuard::ListLen { path, len: count });
    }
    if count <= max_len {
        let mem = guest_memory(caller)?;
        let (data, state) = mem.data_and_store_mut(&mut *caller);
        let range = guest_array(data.len(), ptr, count, 4, pos)?;
        let dst = &mut data[range];
        let tracked = state.has_origin(id);
        for (i, (slot, cell)) in dst
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(list.cells())
            .enumerate()
        {
            let origin = tracked.then_some(Origin::Child(id, AccessStep::Index(i as u32)));
            let val_id = state.add_value_with_origin(cell.get(), origin)?;
            *slot = val_id.to_le_bytes();
        }
    }
    Ok(count)
}

fn host_make_attrset(
    caller: &mut Caller<'_, HostState>,
    ptr: u32,
    len: u32,
) -> EvalResult<ValueId> {
    let pos = caller.data().pos;
    caller
        .data_mut()
        .charge((len as usize).saturating_mul(size_of::<Attr>()))?;
    let mem = guest_memory(caller)?;
    let (data, state) = mem.data_and_store_mut(&mut *caller);
    let rec_range = guest_array(data.len(), ptr, len, 12, pos)?;
    let mut entries = Vec::with_capacity(len as usize);
    for chunk in data[rec_range].as_chunks::<12>().0 {
        let name_ptr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let name_len = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        let val_id = u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
        let name_range = guest_range(data.len(), name_ptr, name_len as usize, pos)?;
        let name = &data[name_range];
        if name.contains(&0) {
            bail!(
                ErrorKind::Eval,
                pos,
                "make_attrset: attribute name cannot contain a NUL byte"
            );
        }
        let val = state.get_value(val_id)?;
        state.charge(name.len())?;
        // passed on unread, into the new attrset
        state.record_leaf_guard(val_id, val, Forced::Not);
        let sym = state.ev_mut().sym(name);
        entries.push((sym, Pos::NONE, val));
    }
    let w = state.ev_mut().mk_attrs(&mut entries, pos)?;
    state.add_value(w)
}

/// The entries of `attrs` in bytewise name order, as `get_attrset` gives
/// them, for `copy_attrset` and the `copy_attrname` calls that follow it.
fn attrs_in_order<'s>(
    state: &'s mut HostState,
    id: ValueId,
    attrs: &'static AttrsObj,
) -> &'s [&'static Attr] {
    if state.attr_order.as_ref().is_none_or(|(of, _)| *of != id) {
        let order = lexicographic_order(state.ev_mut(), attrs).collect();
        state.attr_order = Some((id, order));
    }
    state.attr_order.as_ref().map_or(&[], |(_, order)| order)
}

fn host_copy_attrset(
    caller: &mut Caller<'_, HostState>,
    id: ValueId,
    ptr: u32,
    max_len: u32,
) -> EvalResult<u32> {
    caller.data_mut().disable_lazy();
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let attrs =
        caller
            .data_mut()
            .ev_mut()
            .force_attrs(w, pos, "while copying an attrset into Wasm")?;
    let count = u32::try_from(attrs.len()).map_err(|_| {
        Error::boxed(
            ErrorKind::Eval,
            "attrset is too large to process in Wasm",
            pos,
        )
    })?;
    if count <= max_len {
        let mem = guest_memory(caller)?;
        let (data, state) = mem.data_and_store_mut(&mut *caller);
        let range = guest_array(data.len(), ptr, count, 8, pos)?;
        let dst = &mut data[range];
        let order = attrs_in_order(state, id, attrs).to_vec();
        for (slot, attr) in dst.as_chunks_mut::<8>().0.iter_mut().zip(order) {
            let name_len =
                u32::try_from(state.ev_mut().interner.name(attr.sym).len()).map_err(|_| {
                    Error::boxed(
                        ErrorKind::Eval,
                        "attribute name is too large to process in Wasm",
                        pos,
                    )
                })?;
            let val_id = state.add_value_with_origin(attr.cell.get(), None)?;
            slot[0..4].copy_from_slice(&val_id.to_le_bytes());
            slot[4..8].copy_from_slice(&name_len.to_le_bytes());
        }
    }
    Ok(count)
}

fn host_copy_attrname(
    caller: &mut Caller<'_, HostState>,
    id: ValueId,
    attr_idx: u32,
    ptr: u32,
    len: u32,
) -> EvalResult<()> {
    caller.data_mut().disable_lazy();
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let attrs =
        caller
            .data_mut()
            .ev_mut()
            .force_attrs(w, pos, "while copying an attr name into Wasm")?;
    // a guest that copies every name asks for each index in turn: sort the
    // entries once instead of for each index
    let state = caller.data_mut();
    let attr = attrs_in_order(state, id, attrs)
        .get(attr_idx as usize)
        .copied();
    let Some(attr) = attr else {
        bail!(
            ErrorKind::Eval,
            pos,
            "copy_attrname: attribute index out of bounds"
        );
    };
    let name: &'static [u8] = state.ev_mut().interner.name(attr.sym);
    if len as usize != name.len() {
        bail!(
            ErrorKind::Eval,
            pos,
            "copy_attrname: buffer length does not match attribute name length"
        );
    }
    let dst = guest_slice_mut(caller, ptr, name.len())?;
    dst.copy_from_slice(name);
    Ok(())
}

fn host_get_attrset(
    caller: &mut Caller<'_, HostState>,
    id: ValueId,
    ptr: u32,
    len: u32,
) -> EvalResult<i64> {
    caller.data_mut().disable_lazy();
    let pos = caller.data().pos;
    if !ptr.is_multiple_of(4) {
        bail!(
            ErrorKind::Eval,
            pos,
            "get_attrset: buffer is not aligned to 4 bytes"
        );
    }
    let w = caller.data().get_value(id)?;
    let attrs =
        caller
            .data_mut()
            .ev_mut()
            .force_attrs(w, pos, "while copying an attrset into Wasm")?;

    let ev = caller.data_mut().ev_mut();
    let sorted: Vec<_> = lexicographic_order(ev, attrs).collect();
    let too_large = || {
        Error::boxed(
            ErrorKind::Eval,
            "attrset is too large to process in Wasm",
            pos,
        )
    };
    let header_bytes = (sorted.len() + 1).checked_mul(4).ok_or_else(too_large)?;
    let total_size = sorted
        .iter()
        .try_fold(header_bytes, |n, attr| {
            n.checked_add(ev.interner.name(attr.sym).len())?
                .checked_add(1)
        })
        .ok_or_else(too_large)?;
    let total_u32 = u32::try_from(total_size).map_err(|_| {
        Error::boxed(
            ErrorKind::Eval,
            format!("attrset is too large to process in Wasm (size: {total_size})"),
            pos,
        )
    })?;
    // the header alone is longer than `count`, so it fits too
    let count = sorted.len() as u32;

    let buf_ptr = if total_u32 <= len {
        ptr
    } else {
        alloc_in_guest(caller, total_u32, 4)?
    };

    let mem = guest_memory(caller)?;
    let (data, state) = mem.data_and_store_mut(&mut *caller);
    let range = guest_range(data.len(), buf_ptr, total_size, pos)?;
    let dst = &mut data[range];
    dst[0..4].copy_from_slice(&count.to_le_bytes());
    let mut cursor = header_bytes;
    for (i, attr) in sorted.into_iter().enumerate() {
        let val_id = state.add_value_with_origin(attr.cell.get(), None)?;
        let off = (i + 1) * 4;
        dst[off..off + 4].copy_from_slice(&val_id.to_le_bytes());
        let name: &'static [u8] = state.ev_mut().interner.name(attr.sym);
        dst[cursor..cursor + name.len()].copy_from_slice(name);
        cursor += name.len();
        dst[cursor] = 0;
        cursor += 1;
    }

    Ok(pack_ptr_len(buf_ptr, total_u32))
}

fn host_get_attr(
    caller: &mut Caller<'_, HostState>,
    id: ValueId,
    ptr: u32,
    len: u32,
) -> EvalResult<ValueId> {
    let pos = caller.data().pos;
    let w = caller.data().get_value(id)?;
    let attrs =
        caller
            .data_mut()
            .ev_mut()
            .force_attrs(w, pos, "while getting an attribute from Wasm")?;
    with_guest_bytes_and_state(caller, ptr, len as usize, |name, state| {
        let found = state
            .ev_mut()
            .interner
            .get_cached(name)
            .and_then(|sym| attrs.get(sym));
        // a step from a tracked value names the attribute, which must be UTF-8
        let step = match state.has_origin(id).then(|| from_utf8(name)) {
            Some(Ok(s)) => Some(s.to_string()),
            Some(Err(_)) => {
                state.disable_lazy();
                None
            }
            None => None,
        };
        match found {
            Some(attr) => {
                // the guest may test the result for 0 without reading it; the
                // guard goes in access order, ahead of what it led the guest to
                if let Some(name) = &step
                    && let Some(path) = state.origin_path(id)
                {
                    state.push_guard(LazyGuard::AttrPresent {
                        path,
                        name: name.clone(),
                    });
                }
                let origin = step.map(|s| Origin::Child(id, AccessStep::Attr(s)));
                state.add_value_with_origin(attr.cell.get(), origin)
            }
            None => {
                if let Some(name) = step
                    && let Some(path) = state.origin_path(id)
                {
                    state.push_guard(LazyGuard::AttrAbsent { path, name });
                }
                Ok(0)
            }
        }
    })
}

fn host_call_function(
    caller: &mut Caller<'_, HostState>,
    fun_id: ValueId,
    ptr: u32,
    len: u32,
) -> EvalResult<ValueId> {
    caller.data_mut().mark_impure();
    let pos = caller.data().pos;
    let fun_w = caller.data().get_value(fun_id)?;
    let args = read_value_ids(caller, ptr, len)?;
    let ev = caller.data_mut().ev_mut();
    let fun = ev.force_function(fun_w, pos, "while calling a function from Wasm")?;
    let res = ev.apply(fun, &args, pos)?;
    caller.data_mut().add_value(res)
}

fn host_make_app(
    caller: &mut Caller<'_, HostState>,
    fun_id: ValueId,
    ptr: u32,
    len: u32,
) -> EvalResult<ValueId> {
    caller.data_mut().mark_impure();
    if len == 0 {
        return Ok(fun_id);
    }
    let fun = caller.data().get_value(fun_id)?;
    // each argument becomes an application thunk of a few words
    caller
        .data_mut()
        .charge((len as usize).saturating_mul(3 * WORD_BYTES))?;
    let args = read_value_ids(caller, ptr, len)?;
    let state = caller.data_mut();
    let app = args
        .into_iter()
        .fold(fun, |cur, arg| state.ev_mut().arena.mk_thunk_app(cur, arg));
    state.add_value(app)
}

/// The forced path argument `path_id`, guarded as a leaf, and whether its
/// observations can still guard a memo entry. The read goes where the
/// path's links lead, so the entry is also guarded on how the path, as Nix
/// names it before any link is followed, resolves now: a link that moves is
/// a miss even when its old target did not change. A path and a string name
/// it alike (`paths::coerce_to_path`); anything else that coerces to a path
/// is not memoized.
fn force_tracked_path(
    caller: &mut Caller<'_, HostState>,
    path_id: ValueId,
) -> EvalResult<(Word, bool)> {
    let path_w = caller.data().get_value(path_id)?;
    let forced = caller.data_mut().ev_mut().force(path_w)?;
    let state = caller.data_mut();
    state.record_leaf_guard(path_id, forced, Forced::Top);
    let want_obs = state.want_read_obs();
    if want_obs {
        let named = match forced.view() {
            Value::Path(p) => Some(p.path.to_vec()),
            Value::String(s) if s.bytes.first() == Some(&b'/') => Some(canon_path(s.bytes)),
            _ => None,
        };
        match named {
            Some(path) => state.push_read(Obs::Canon {
                target: trace::canon_target(&path),
                path,
            }),
            None => state.mark_impure(),
        }
        // a live call realises the string's context first, and fails unless
        // each store path in it is on disk or one this evaluation made: the
        // entry is guarded on that too, but not on an output being built
        if let Value::String(s) = forced.view() {
            for c in s.ctx {
                match c {
                    Ctx::Opaque(p) | Ctx::DrvDeep(p) => state.push_read(Obs::Canon {
                        target: trace::canon_target(p),
                        path: p.to_vec(),
                    }),
                    Ctx::Built { .. } => state.mark_impure(),
                    Ctx::Impure(_) => {}
                }
            }
        }
    }
    Ok((forced, state.want_read_obs()))
}

/// The bytes of the file `path_id` names, read like `builtins.readFile`,
/// and its observations for the memo.
fn read_guest_file(caller: &mut Caller<'_, HostState>, path_id: ValueId) -> EvalResult<Vec<u8>> {
    let pos = caller.data().pos;
    let (path_w, want_obs) = force_tracked_path(caller, path_id)?;
    let ev = caller.data_mut().ev_mut();
    let (at, shown, _) = paths::realise_file(ev, path_w, pos)?;
    // the observation describes the file the bytes came from: one open
    let (bytes, read) = paths::read_file_bytes_with_meta(ev, &at, &shown, pos)?;
    if want_obs {
        let state = caller.data_mut();
        match read {
            Some(DiskFile { path, meta, stamp }) if bytes.len() as u64 == meta.len() => {
                let hash = trace::sha256(&bytes);
                let obs = trace::opened_file_obs(&sys::from_native(&path), &meta, hash, stamp);
                state.push_read(obs);
            }
            // a stream such as procfs, or bytes no file on disk holds (a
            // tree member, `builtins.toFile` text): no observation another
            // evaluation can check vouches for them
            _ => state.mark_impure(),
        }
    }
    Ok(bytes)
}

fn host_read_file(
    caller: &mut Caller<'_, HostState>,
    path_id: ValueId,
    ptr: u32,
    len: u32,
) -> EvalResult<u32> {
    let bytes = read_guest_file(caller, path_id)?;
    copy_into_guest(caller, &bytes, ptr, len, "file")
}

fn host_read_file_v2(caller: &mut Caller<'_, HostState>, path_id: ValueId) -> EvalResult<i64> {
    let bytes = read_guest_file(caller, path_id)?;
    alloc_copy_into_guest(caller, &bytes, "file")
}

fn host_read_dir(caller: &mut Caller<'_, HostState>, path_id: ValueId) -> EvalResult<ValueId> {
    let pos = caller.data().pos;
    let (path_w, want_obs) = force_tracked_path(caller, path_id)?;
    let (listing, obs) =
        paths::read_dir_listing(caller.data_mut().ev_mut(), path_w, want_obs, pos)?;
    let state = caller.data_mut();
    let names: usize = listing.iter().map(|(name, _)| name.len()).sum();
    state.charge(
        listing
            .len()
            .saturating_mul(size_of::<Attr>())
            .saturating_add(names),
    )?;
    match obs {
        Some(obs) => state.push_read(obs),
        // a listing a spooled tree or the evaluator's own store gave
        None if want_obs => state.mark_impure(),
        None => {}
    }
    let attrs = paths::dir_attrs(state.ev_mut(), listing, pos)?;
    state.add_value(attrs)
}

fn host_path_exists(caller: &mut Caller<'_, HostState>, path_id: ValueId) -> EvalResult<i32> {
    let pos = caller.data().pos;
    let (path_w, want_obs) = force_tracked_path(caller, path_id)?;
    let found = paths::path_exists_with_obs(caller.data_mut().ev_mut(), path_w, want_obs, pos)?;
    let state = caller.data_mut();
    let exists = match found {
        Some((exists, obs)) => {
            match obs {
                Some(obs) => state.push_read(obs),
                // an answer a virtual or spooled source gave, or a store
                // path's absence: nothing another evaluation can check
                None if want_obs => state.mark_impure(),
                None => {}
            }
            exists
        }
        // pure evaluation denied the path: no observation stands for that
        None => {
            state.mark_impure();
            false
        }
    };
    Ok(i32::from(exists))
}

fn host_from_cbor(caller: &mut Caller<'_, HostState>, ptr: u32, len: u32) -> EvalResult<ValueId> {
    with_guest_bytes_and_state(caller, ptr, len as usize, |bytes, state| {
        let pos = state.pos;
        let room = MAX_WASM_HOST_BYTES.saturating_sub(state.host_bytes);
        let (decoded, built) = cbor::decode_word_within(state.ev_mut(), bytes, room, pos);
        // past `room`, the call's own error rather than the decoder's
        state.charge(built)?;
        state.add_value(decoded?)
    })
}

fn host_to_cbor(
    caller: &mut Caller<'_, HostState>,
    id: ValueId,
    ptr: u32,
    len: u32,
) -> EvalResult<i64> {
    let pos = caller.data().pos;
    let w = caller.data().get_value(id)?;
    let encoded = cbor::encode_word(caller.data_mut().ev_mut(), w, pos)?;
    if let Some(path) = caller.data().origin_path(id) {
        caller.data_mut().push_guard(LazyGuard::Leaf {
            path,
            cbor: encoded.clone(),
            forced: Forced::Deep,
        });
    }
    write_or_alloc_guest(caller, &encoded, ptr, len, "CBOR payload")
}

#[cfg(test)]
mod tests {
    use crate::env::Env;
    use crate::eval::{EvalConfig, Evaluator};
    use crate::runtime::{Value, Word};
    use crate::session::Session;

    /// An evaluator on a session of its own whose caches live in `dir`, with
    /// the settings of an isolated environment: no test writes the user's
    /// `~/.cache/iets` or follows the process's `IETS_CACHE`.
    fn private_ev(dir: &tempfile::TempDir) -> Evaluator {
        let session = Session::with_env(Env::isolated());
        // the settings read the environment of the session entered then
        let entered = session.enter();
        let _ = session.settings();
        drop(entered);
        session.set_cache_dir(dir.path().to_str().unwrap());
        EvalConfig::new().session(session).build()
    }

    fn attr(ev: &mut Evaluator, set: Word, name: &[u8]) -> Word {
        let set = ev.force(set).expect("force");
        let Value::Attrs(a) = set.view() else {
            panic!("not an attrset");
        };
        let sym = ev.sym(name);
        a.get(sym).expect("attribute").cell.get()
    }

    /// Each `to_cbor` of a tracked value keeps its own copy as a guard: a
    /// call whose copies pass `MAX_LAZY_GUARD_BYTES` is not memoized lazily,
    /// and still gets its CBOR.
    #[test]
    fn guards_past_their_byte_budget_turn_lazy_memoization_off() {
        let wat = r#"(module
  (import "env" "get_attr" (func $get (param i32 i32 i32) (result i32)))
  (import "env" "to_cbor" (func $cbor (param i32 i32 i32) (result i64)))
  (import "env" "make_int" (func $mk (param i64) (result i32)))
  (memory (export "memory") 32)
  (data (i32.const 0) "big")
  (func $encode (param $a i32) (param $n i32) (result i32)
    (local $v i32) (local $i i32)
    (local.set $v (call $get (local.get $a) (i32.const 0) (i32.const 3)))
    (block $done (loop $again
      (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
      (drop (call $cbor (local.get $v) (i32.const 64) (i32.const 2000000)))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br $again)))
    (call $mk (i64.const 1)))
  (func (export "few") (param $a i32) (result i32) (call $encode (local.get $a) (i32.const 1)))
  (func (export "many") (param $a i32) (result i32) (call $encode (local.get $a) (i32.const 30))))"#;
        let wat = serde_json::to_string(wat).unwrap();
        let expr = format!(
            r#"let
              big = builtins.concatStringsSep "" (builtins.genList (_: "0123456789abcdef") 40000);
              few = builtins.wasm {{ wat = {wat}; function = "few"; }};
              many = builtins.wasm {{ wat = {wat}; function = "many"; }};
              arg = {{ inherit big; z = throw "z"; }};
            in few arg + few arg + many arg + many arg"#
        );
        let cache = tempfile::tempdir().unwrap();
        let mut ev = private_ev(&cache);
        let w = ev.eval_string(&expr, b"/").expect("eval");
        let w = ev.force(w).expect("force");
        assert!(matches!(w.view(), Value::Int(4)));
        let stats = ev.wasm_stats();
        assert_eq!((stats.cache_hits, stats.cache_misses), (1, 3));
    }

    /// A value the guest only passes on is not forced to check an entry,
    /// since a fresh call would leave it alone.
    #[test]
    fn a_passed_value_is_not_forced_to_check_an_entry() {
        let wat = r#"(module
  (import "env" "get_attr" (func $get (param i32 i32 i32) (result i32)))
  (import "env" "copy_list" (func $copy (param i32 i32 i32) (result i32)))
  (import "env" "make_list" (func $list (param i32 i32) (result i32)))
  (import "env" "make_int" (func $mk (param i64) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "xs")
  (func (export "f") (param $a i32) (result i32)
    (drop (call $copy (call $get (local.get $a) (i32.const 0) (i32.const 2))
      (i32.const 16) (i32.const 4)))
    (drop (call $list (i32.const 16) (i32.const 1)))
    (call $mk (i64.const 1))))"#;
        let expr = format!(
            r#"let
              f = builtins.wasm {{ wat = {}; function = "f"; }};
              mk = n: {{ xs = [ (builtins.trace "unused" n) ]; z = throw "z"; }};
              arg = mk 7;
            in {{ r1 = f {{ xs = [ 7 ]; z = throw "z"; }}; r2 = f arg; inherit arg; }}"#,
            serde_json::to_string(wat).unwrap()
        );
        let cache = tempfile::tempdir().unwrap();
        let mut ev = private_ev(&cache);
        let top = ev.eval_string(&expr, b"/").expect("eval");
        for r in [&b"r1"[..], b"r2"] {
            let w = attr(&mut ev, top, r);
            let w = ev.force(w).expect("call");
            assert!(matches!(w.view(), Value::Int(1)));
        }
        let arg = attr(&mut ev, top, b"arg");
        let xs = attr(&mut ev, arg, b"xs");
        let xs = ev.force(xs).expect("force");
        let Value::List(list) = xs.view() else {
            panic!("not a list");
        };
        assert!(list.cells()[0].get().peek_forced().is_none());
    }

    /// A guest that reads `x` only when `flag` is present depends on the
    /// presence first: an argument without `flag` misses without forcing
    /// its `x`, which a fresh call leaves alone.
    #[test]
    fn presence_is_checked_before_what_it_guards() {
        let wat = r#"(module
  (import "env" "get_attr" (func $get (param i32 i32 i32) (result i32)))
  (import "env" "get_int" (func $int (param i32) (result i64)))
  (import "env" "make_int" (func $mk (param i64) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "flagx")
  (func (export "f") (param $a i32) (result i32)
    (if (result i32) (call $get (local.get $a) (i32.const 0) (i32.const 4))
      (then (call $mk (call $int (call $get (local.get $a) (i32.const 4) (i32.const 1)))))
      (else (call $mk (i64.const 0))))))"#;
        let expr = format!(
            r#"let
              f = builtins.wasm {{ wat = {}; function = "f"; }};
              arg = {{ x = builtins.trace "unused" 5; z = throw "z"; }};
            in {{ r1 = f {{ flag = 1; x = 5; z = throw "z"; }}; r2 = f arg; inherit arg; }}"#,
            serde_json::to_string(wat).unwrap()
        );
        let cache = tempfile::tempdir().unwrap();
        let mut ev = private_ev(&cache);
        let top = ev.eval_string(&expr, b"/").expect("eval");
        for (r, want) in [(&b"r1"[..], 5), (b"r2", 0)] {
            let w = attr(&mut ev, top, r);
            let w = ev.force(w).expect("call");
            assert!(matches!(w.view(), Value::Int(n) if n == want));
        }
        let arg = attr(&mut ev, top, b"arg");
        let arg = ev.force(arg).expect("force");
        let Value::Attrs(a) = arg.view() else {
            panic!("not an attrset");
        };
        let sym = ev.sym(b"x");
        let x = a.get(sym).expect("x").cell.get();
        assert!(x.peek_forced().is_none());
    }
}
