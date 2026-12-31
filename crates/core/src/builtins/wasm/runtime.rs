//! Deterministic `nix_eval_v1` WebAssembly runtime backed by Wasmtime.

use std::fmt::Display;
use std::hash::BuildHasher;
use std::io;
use std::mem;
use std::ops::Range;
use std::ptr::NonNull;
use std::str::from_utf8;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use hashbrown::HashTable;
use wasmtime::{
    Cache, CacheConfig, Caller, Config, Engine, EngineWeak, Instance, InstanceAllocationStrategy,
    InstancePre, Linker, Memory, Module, OptLevel, PoolConcurrencyLimitError,
    PoolingAllocationConfig, ResourceLimiter, Store, Trap, TypedFunc, UpdateDeadline, WasmFeatures,
    WasmParams, WasmResults,
};

use super::cbor::{
    self, MAX_CBOR_BYTES, MAX_CBOR_DEPTH, MAX_CBOR_ITEMS, MAX_REL_PATH_BYTES, PathRoots,
};
use super::fifo::FifoCache;
use super::memo::{
    self, DiskOutcome, Flight, LookupHit, LookupOutcome, MAX_MEMO_READ_BYTES, StrictKey, WasmMemo,
};
use crate::builtins::core::say;
use crate::builtins::paths;
use crate::builtins::store_hooks::{self, DiskFile, Follow, ReadInto};
use crate::cachefs;
use crate::eval::{self, Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::events::Group;
use crate::parallel;
use crate::parallel::force::{Latch, LatchGuard};
use crate::runtime::{Value, Word};
use crate::session::Session;
use crate::store::path::split_store_path;
use crate::store::source::{Src, SrcPath};
use crate::syntax::symbol::{FxBuild, FxHashMap};
#[cfg(unix)]
use crate::sys::EntryKind;
use crate::sys::{self, Beneath, ReadBase, RootDir, errno};
use crate::trace::{self, Kind, Obs};

const HOST_MODULE: &str = "nix_eval_v1";

/// Fixed per-call linear memory cap of 512 MiB (8,192 pages), independent of host RAM.
const MAX_WASM_MEMORY_BYTES: usize = 512 * 1024 * 1024;
/// Fixed per-call table element cap across all tables, independent of host RAM.
const MAX_WASM_TABLE_ELEMENTS: usize = 100_000;
const MAX_WASM_MEMORIES: usize = 1;
const MAX_WASM_TABLES: usize = 16;
const POOL_INSTANCES: u32 = 32;
const POOL_TABLES: u32 = 64;
const POOL_MEMORY_KEEP_RESIDENT: usize = 1024 * 1024;
const POOL_TABLE_KEEP_RESIDENT: usize = 16 * 1024;
const MAX_CACHED_MODULES: usize = 256;
/// Epoch tick interval for cancellation and runaway-call interruption.
const EPOCH_TICK: Duration = Duration::from_millis(50);
/// Local per-call wall-clock guard; hitting it traps uncatchably.
const MAX_WASM_TIME: Duration = Duration::from_secs(60);
/// Single `fs_read` byte cap (64 MiB).
const MAX_FS_READ_BYTES: usize = 64 * 1024 * 1024;
/// Per-message cap for `output_throw`, `output_abort`, and `warn` (1 MiB).
const MAX_MSG_BYTES: usize = 1024 * 1024;
const MAX_WARNINGS: usize = 1000;
const MAX_TOTAL_WARN_BYTES: usize = 4 * 1024 * 1024;

/// Effective guest-observable limits hashed into every memo key.
const EFFECTIVE_LIMITS: [u64; 10] = [
    MAX_WASM_MEMORY_BYTES as u64,
    MAX_WASM_TABLE_ELEMENTS as u64,
    MAX_CBOR_BYTES as u64,
    MAX_CBOR_DEPTH as u64,
    MAX_CBOR_ITEMS as u64,
    MAX_FS_READ_BYTES as u64,
    MAX_REL_PATH_BYTES as u64,
    MAX_MSG_BYTES as u64,
    MAX_WARNINGS as u64,
    MAX_TOTAL_WARN_BYTES as u64,
];

// Deterministic signed error codes (`nix_eval_v1.h`). Unexpected host I/O
// errors and OS permission failures trap uncatchably instead of returning a
// code a guest could branch on.
const NIX_OK: i32 = 0;
const NIX_ERR_NOT_FOUND: i32 = -1;
const NIX_ERR_NOT_FILE: i32 = -2;
const NIX_ERR_NOT_DIR: i32 = -3;
const NIX_ERR_ACCESS_DENIED: i32 = -4;
const NIX_ERR_INVALID_PATH: i32 = -5;
const NIX_ERR_INVALID_HANDLE: i32 = -6;
const NIX_ERR_LIMIT_EXCEEDED: i32 = -7;
const NIX_ERR_OUT_OF_RANGE: i32 = -8;

// File-type codes (`nix_eval_v1.h`).
const NIX_FILE_MISSING: i32 = 0;
const NIX_FILE_REGULAR: i32 = 1;
const NIX_FILE_DIRECTORY: i32 = 2;
const NIX_FILE_SYMLINK: i32 = 3;
const NIX_FILE_OTHER: i32 = 4;

#[derive(Clone)]
struct CompiledModule {
    pre: InstancePre<HostState>,
    hash: [u8; 32],
}

struct CachedPathModule {
    name: String,
    obs: Obs,
    compiled: CompiledModule,
}

enum ModuleSource {
    Compiled(CompiledModule),
    Raw {
        hash: [u8; 32],
        bytes: Vec<u8>,
        disk: Option<Box<DiskFile>>,
    },
}

impl ModuleSource {
    fn hash(&self) -> &[u8; 32] {
        match self {
            Self::Compiled(c) => &c.hash,
            Self::Raw { hash, .. } => hash,
        }
    }
}

#[derive(Default)]
struct EngineSet {
    cache: OnceLock<Option<Cache>>,
    pooled: OnceLock<Result<(Engine, Linker<HostState>), String>>,
    on_demand: OnceLock<Result<(Engine, Linker<HostState>), String>>,
}

struct CompileFlight {
    result: OnceLock<Result<CompiledModule, String>>,
    latch: Arc<Latch>,
}

#[must_use]
struct CompileGuard<'a> {
    runtime: &'a WasmRuntime,
    hash: [u8; 32],
    flight: Arc<CompileFlight>,
    /// Dropped after `Drop::drop` removes `hash` from `in_flight`.
    _wake: LatchGuard,
}

enum Compile<'a> {
    Done(CompiledModule),
    Lead(CompileGuard<'a>),
    Wait(Arc<CompileFlight>),
}

impl CompileGuard<'_> {
    fn compile(
        self,
        ev: &Evaluator,
        disk_cache: bool,
        name: &str,
        bytes: &[u8],
        pos: Pos,
    ) -> Result<CompiledModule, String> {
        let res = self
            .runtime
            .compile_uncached(ev.session(), disk_cache, name, self.hash, bytes, pos)
            .map_err(|e| e.msg);
        if let Ok(compiled) = &res {
            (self.runtime.modules.write().unwrap()).insert(self.hash, compiled.clone());
        }
        let _ = self.flight.result.set(res.clone());
        res
    }
}

impl Drop for CompileGuard<'_> {
    fn drop(&mut self) {
        let mut flights = self
            .runtime
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if flights
            .get(&self.hash)
            .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
        {
            flights.remove(&self.hash);
        }
    }
}

struct TickerState {
    engines: Vec<EngineWeak>,
    parked: bool,
}

/// Process-wide epoch ticker that parks with zero wakeups whenever no Wasm
/// call is executing, and sleeps outside its lock so rapid `0 -> 1` transitions
/// never trigger spurious early epoch increments.
struct EpochTicker {
    active: AtomicUsize,
    state: Mutex<TickerState>,
    wake: Condvar,
}

static EPOCH_TICKER: EpochTicker = EpochTicker {
    active: AtomicUsize::new(0),
    state: Mutex::new(TickerState {
        engines: Vec::new(),
        parked: false,
    }),
    wake: Condvar::new(),
};

/// Starts the ticker thread on first use. Only an epoch stops a guest loop
/// that calls no import, so no engine exists without the thread.
fn start_epoch_ticker() -> Result<(), String> {
    static START: OnceLock<Result<(), String>> = OnceLock::new();
    START
        .get_or_init(|| {
            thread::Builder::new()
                .name("iets-wasm-epoch".into())
                .spawn(|| EPOCH_TICKER.run())
                .map(drop)
                .map_err(|e| format!("failed to start the Wasm epoch thread: {e}"))
        })
        .clone()
}

impl EpochTicker {
    fn register(&self, engine: &Engine) {
        let mut s = self.state.lock().unwrap();
        s.engines.retain(|w| w.upgrade().is_some());
        s.engines.push(engine.weak());
    }

    fn enter(&'static self) -> EpochGuard {
        if self.active.fetch_add(1, Ordering::AcqRel) == 0 {
            let parked = self.state.lock().unwrap().parked;
            if parked {
                self.wake.notify_one();
            }
        }
        EpochGuard(self)
    }

    fn run(&self) {
        loop {
            {
                let mut s = self.state.lock().unwrap();
                while self.active.load(Ordering::Acquire) == 0 {
                    s.parked = true;
                    s = self.wake.wait(s).unwrap();
                }
                s.parked = false;
            }
            thread::sleep(EPOCH_TICK);
            if self.active.load(Ordering::Acquire) > 0 {
                let mut s = self.state.lock().unwrap();
                s.engines.retain(|w| match w.upgrade() {
                    Some(engine) => {
                        engine.increment_epoch();
                        true
                    }
                    None => false,
                });
            }
        }
    }
}

#[must_use]
struct EpochGuard(&'static EpochTicker);

impl Drop for EpochGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Release);
    }
}

/// Shared Wasmtime engines, host linkers, and compiled module caches owned by a `Session`.
pub(crate) struct WasmRuntime {
    /// Indexed by `usize::from(use_disk_cache)` so `--no-cache` evaluators
    /// never open or write `<cache_root>/wasmtime`.
    engines: [EngineSet; 2],
    modules: RwLock<FifoCache<[u8; 32], CompiledModule>>,
    /// Single-flights concurrent cold compiles of the same module digest.
    in_flight: Mutex<FxHashMap<[u8; 32], Arc<CompileFlight>>>,
    path_modules: RwLock<FifoCache<Vec<u8>, CachedPathModule>>,
    on_demand_modules: RwLock<FifoCache<[u8; 32], InstancePre<HostState>>>,
}

impl Default for WasmRuntime {
    fn default() -> Self {
        Self {
            engines: [EngineSet::default(), EngineSet::default()],
            modules: RwLock::new(FifoCache::new(MAX_CACHED_MODULES)),
            in_flight: Mutex::new(FxHashMap::default()),
            path_modules: RwLock::new(FifoCache::new(MAX_CACHED_MODULES)),
            on_demand_modules: RwLock::new(FifoCache::new(MAX_CACHED_MODULES)),
        }
    }
}

impl WasmRuntime {
    fn engine(
        &self,
        session: &Session,
        disk_cache: bool,
        pooled: bool,
        pos: Pos,
    ) -> EvalResult<&(Engine, Linker<HostState>)> {
        let use_disk = disk_cache && session.settings().cache;
        let set = &self.engines[usize::from(use_disk)];
        let slot = if pooled { &set.pooled } else { &set.on_demand };
        slot.get_or_init(|| {
            let cache = if use_disk {
                set.cache
                    .get_or_init(|| open_wasmtime_cache(session))
                    .clone()
            } else {
                None
            };
            make_engine_and_linker(cache, pooled)
        })
        .as_ref()
        .map_err(|msg| Error::boxed(ErrorKind::Eval, msg.clone(), pos))
    }

    fn on_demand_module(
        &self,
        ev: &mut Evaluator,
        compiled: &CompiledModule,
        call: &CallSpec,
        disk_cache: bool,
        pos: Pos,
    ) -> EvalResult<InstancePre<HostState>> {
        if let Some(found) = self
            .on_demand_modules
            .read()
            .unwrap()
            .get(&compiled.hash)
            .cloned()
        {
            return Ok(found);
        }
        let name = call.name.as_str();
        let bytes = paths::read_file_bytes_with_meta(ev, &call.at, &call.shown, pos)?.0;
        if *blake3::hash(&bytes).as_bytes() != compiled.hash {
            bail!(
                ErrorKind::Eval,
                pos,
                "Wasm module '{name}' changed while its call waited for an instance"
            );
        }
        let (engine, linker) = self.engine(ev.session(), disk_cache, false, pos)?;
        let pre =
            compile_module(engine, linker, name, &bytes, pos).map_err(CompileErr::into_err)?;
        self.on_demand_modules
            .write()
            .unwrap()
            .insert(compiled.hash, pre.clone());
        Ok(pre)
    }

    /// The compiled module, or leadership for compiling it, or the active
    /// flight to wait on when another worker is already compiling it.
    fn begin_compile(&self, ev: &Evaluator, hash: [u8; 32]) -> Compile<'_> {
        let compiled = || self.modules.read().unwrap().get(&hash).cloned();
        if let Some(found) = compiled() {
            return Compile::Done(found);
        }
        let mut flights = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = compiled() {
            return Compile::Done(found);
        }
        if let Some(existing) = flights.get(&hash) {
            return Compile::Wait(Arc::clone(existing));
        }
        let (latch, wake) = Latch::new(ev);
        let flight = Arc::new(CompileFlight {
            result: OnceLock::new(),
            latch,
        });
        flights.insert(hash, Arc::clone(&flight));
        Compile::Lead(CompileGuard {
            runtime: self,
            hash,
            flight,
            _wake: wake,
        })
    }

    fn compile_uncached(
        &self,
        session: &Session,
        disk_cache: bool,
        name: &str,
        hash: [u8; 32],
        bytes: &[u8],
        pos: Pos,
    ) -> EvalResult<CompiledModule> {
        let (engine, linker) = self.engine(session, disk_cache, true, pos)?;
        let pre = match compile_module(engine, linker, name, bytes, pos) {
            Ok(pre) => pre,
            Err(CompileErr::Reject(e)) => return Err(e),
            Err(CompileErr::Engine(e)) => {
                // Retry on-demand only when the module itself is valid Wasm
                // (so only a pooling-allocator slot-shape rejection falls back).
                if Module::validate(engine, bytes).is_ok()
                    && let Ok((od_engine, od_linker)) = self.engine(session, disk_cache, false, pos)
                    && let Ok(pre) = compile_module(od_engine, od_linker, name, bytes, pos)
                {
                    pre
                } else {
                    return Err(e);
                }
            }
        };
        Ok(CompiledModule { pre, hash })
    }

    /// Opens, checks, and (on miss) reads and hashes the module in a single
    /// open without initializing Wasmtime, so a warm disk-memo hit skips
    /// engine startup and compilation entirely.
    fn load_path_module(
        &self,
        ev: &Evaluator,
        at: &SrcPath,
        shown: &[u8],
        pos: Pos,
    ) -> EvalResult<(ModuleSource, String)> {
        let (bytes, read) = if let Some((file, d)) = at.open_disk_file() {
            let hit = self
                .path_modules
                .read()
                .unwrap()
                .get(&d.path)
                .and_then(|c| match c.obs {
                    Obs::File { hash, .. } if d.obs(hash) == c.obs => {
                        Some((c.compiled.clone(), c.name.clone(), hash))
                    }
                    _ => None,
                });
            if let Some((compiled, name, hash)) = hit {
                ev.trace().file_hashed(&d.path, &d.meta, hash, d.stamp);
                return Ok((ModuleSource::Compiled(compiled), name));
            }
            let (bytes, d) = paths::read_opened_file_bytes(ev, &file, d, shown, pos)?;
            (bytes, Some(d))
        } else {
            paths::read_file_bytes_with_meta(ev, at, shown, pos)?
        };
        let name = module_display_name(shown);
        let hash = *blake3::hash(&bytes).as_bytes();
        if let Some(found) = self.modules.read().unwrap().get(&hash).cloned() {
            self.remember_path(read, &bytes, &name, &found);
            return Ok((ModuleSource::Compiled(found), name));
        }
        Ok((
            ModuleSource::Raw {
                hash,
                bytes,
                disk: read.map(Box::new),
            },
            name,
        ))
    }

    fn remember_path(
        &self,
        disk: Option<DiskFile>,
        bytes: &[u8],
        name: &str,
        compiled: &CompiledModule,
    ) {
        if let Some(d) = disk
            && let Some(obs) = d.file_obs(bytes)
            && obs.has_trusted_mtime()
        {
            self.path_modules.write().unwrap().insert(
                d.path,
                CachedPathModule {
                    name: name.to_string(),
                    obs,
                    compiled: compiled.clone(),
                },
            );
        }
    }
}

/// Takes the session's [`WasmRuntime`] from `ev` on each step: teardown frees a
/// parked fiber's stack without dropping what is on it, so a fiber that waits
/// here must not own a session handle.
fn ensure_compiled(
    ev: &mut Evaluator,
    disk_cache: bool,
    name: &str,
    source: ModuleSource,
    pos: Pos,
) -> EvalResult<CompiledModule> {
    let (hash, bytes, disk) = match source {
        ModuleSource::Compiled(c) => return Ok(c),
        ModuleSource::Raw { hash, bytes, disk } => (hash, bytes, disk),
    };
    let compiled = loop {
        let flight = match ev.session().wasm.begin_compile(ev, hash) {
            Compile::Done(compiled) => break Ok(compiled),
            Compile::Lead(guard) => break guard.compile(ev, disk_cache, name, &bytes, pos),
            Compile::Wait(flight) => flight,
        };
        flight.latch.wait(ev)?;
        if let Some(res) = flight.result.get() {
            break res.clone();
        }
    }
    .map_err(|msg| Error::boxed(ErrorKind::Eval, msg, pos))?;
    (ev.session().wasm).remember_path(disk.map(|d| *d), &bytes, name, &compiled);
    Ok(compiled)
}

enum CompileErr {
    Engine(Box<Error>),
    Reject(Box<Error>),
}

impl CompileErr {
    fn into_err(self) -> Box<Error> {
        match self {
            Self::Engine(e) | Self::Reject(e) => e,
        }
    }
}

fn compile_module(
    engine: &Engine,
    linker: &Linker<HostState>,
    name: &str,
    bytes: &[u8],
    pos: Pos,
) -> Result<InstancePre<HostState>, CompileErr> {
    let reject = |msg: String| CompileErr::Reject(Error::boxed(ErrorKind::Eval, msg, pos));
    let module = Module::from_binary(engine, bytes).map_err(|e| {
        CompileErr::Engine(Error::boxed(
            ErrorKind::Eval,
            format!("failed to compile Wasm module '{name}': {e}"),
            pos,
        ))
    })?;

    for imp in module.imports() {
        let m = imp.module();
        if m == "wasi_snapshot_preview1" || m.starts_with("wasi:") {
            return Err(reject(format!(
                "Wasm module '{name}' imports '{m}::{}', but WASI is disabled for deterministic evaluation",
                imp.name()
            )));
        }
        if m != HOST_MODULE {
            return Err(reject(format!(
                "Wasm module '{name}' imports '{m}::{}'; only '{HOST_MODULE}' imports are allowed",
                imp.name()
            )));
        }
    }

    let mut has_memory = false;
    for exp in module.exports() {
        if let Some(mem_ty) = exp.ty().memory() {
            if mem_ty.is_shared() {
                return Err(reject(format!(
                    "Wasm module '{name}' exports shared memory, which is disabled for deterministic evaluation"
                )));
            }
            if exp.name() == "memory" {
                has_memory = true;
            }
        }
    }
    if !has_memory {
        return Err(reject(format!(
            "Wasm module '{name}' does not export linear memory 'memory'"
        )));
    }

    linker
        .instantiate_pre(&module)
        .map_err(|e| reject(format!("linking Wasm module '{name}': {e}")))
}

fn open_wasmtime_cache(session: &Session) -> Option<Cache> {
    let dir = cachefs::session_root(session)?.join("wasmtime");
    // Wasmtime loads native code from here.
    if !cachefs::private_dir(&dir) {
        return None;
    }
    let mut cache_cfg = CacheConfig::new();
    cache_cfg.with_directory(dir);
    Cache::new(cache_cfg).ok()
}

fn configure_base_engine(cache: Option<Cache>) -> Config {
    let mut config = Config::new();
    // Threads, GC types, and exceptions stay compiled out; keep the Wasm 2.0
    // deterministic baseline (Wasm 1.0 + sign-ext, non-trapping float-to-int,
    // multi-value, bulk-memory, reference-types, simd128) and disable the
    // remaining Wasmtime defaults outside `nix_eval_v1`.
    config.cranelift_opt_level(OptLevel::Speed);
    config.cranelift_nan_canonicalization(true);
    config.wasm_relaxed_simd(false);
    config.wasm_memory64(false);
    config.wasm_multi_memory(false);
    config.wasm_tail_call(false);
    config.wasm_extended_const(false);
    config.wasm_wide_arithmetic(false);
    config.wasm_features(WasmFeatures::FUNCTION_REFERENCES | WasmFeatures::GC, false);
    config.memory_init_cow(true);
    config.epoch_interruption(true);
    // `output_ok`/`output_throw`/`output_abort` exit via a host error and trap
    // errors format only `Display`, so skip capturing Wasm backtraces on exit.
    config.wasm_backtrace_max_frames(None);
    config.cache(cache);
    config
}

fn make_engine_and_linker(
    cache: Option<Cache>,
    pooled: bool,
) -> Result<(Engine, Linker<HostState>), String> {
    // Install iets's fault handler first so Wasmtime wraps and chains to it
    // instead of a later session drop or scheduler start replacing Wasmtime's.
    parallel::fiber::install_fault_handler();
    let base = configure_base_engine(cache);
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
        pool.linear_memory_keep_resident(POOL_MEMORY_KEEP_RESIDENT);
        pool.table_keep_resident(POOL_TABLE_KEEP_RESIDENT);
        pooled_config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
        Engine::new(&pooled_config)
    });

    let engine = match pooled_engine {
        Some(Ok(engine)) => engine,
        _ => Engine::new(&base).map_err(|e| format!("failed to initialize Wasm engine: {e}"))?,
    };
    start_epoch_ticker()?;
    EPOCH_TICKER.register(&engine);

    let mut linker = Linker::new(&engine);
    register_host_functions(&mut linker)
        .map_err(|e| format!("registering Wasm host functions: {e}"))?;
    Ok((engine, linker))
}

struct CallSpec {
    /// The module file. A call in flight reads it through these, as coercing
    /// the `path` value again could run Nix code that waits on that call.
    at: SrcPath,
    shown: Vec<u8>,
    name: String,
    function: String,
}

fn load_call_spec(ev: &mut Evaluator, cfg: Word, pos: Pos) -> EvalResult<(CallSpec, ModuleSource)> {
    let cfg = ev.force(cfg).map_err(|mut e| {
        e.add_trace(
            pos,
            "while evaluating the first argument to `builtins.wasm`",
        );
        e
    })?;

    let Value::Attrs(attrs) = cfg.view() else {
        bail!(
            ErrorKind::Type,
            pos,
            "first argument to `builtins.wasm` must be an attribute set, got {}",
            cfg.value_type().name()
        );
    };

    let s_path = ev.s.path;
    let s_function = ev.sym(b"function");
    for attr in attrs.iter() {
        if attr.sym != s_path && attr.sym != s_function {
            bail!(
                ErrorKind::Eval,
                pos,
                "unknown attribute '{}' in first argument to `builtins.wasm`",
                ev.interner.name_str(attr.sym)
            );
        }
    }

    let Some(path_attr) = attrs.get(s_path) else {
        bail!(
            ErrorKind::Eval,
            pos,
            "first argument to `builtins.wasm` is missing required 'path' attribute"
        );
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
    if function.is_empty() {
        bail!(
            ErrorKind::Eval,
            pos,
            "attribute 'function' of `builtins.wasm` must not be empty"
        );
    }

    let (at, shown, _) = paths::realise_file(ev, path_attr.cell.get(), pos)?;
    let (source, name) = ev.session().wasm.load_path_module(ev, &at, &shown, pos)?;
    Ok((
        CallSpec {
            at,
            shown,
            name,
            function,
        },
        source,
    ))
}

fn module_display_name(path: &[u8]) -> String {
    String::from_utf8_lossy(paths::base_name(path)).into_owned()
}

fn emit_warnings(ev: &mut Evaluator, module: &str, function: &str, warnings: &[String]) {
    for w in warnings {
        say(
            ev,
            format!("evaluation warning: '{module}' function '{function}': {w}"),
        );
    }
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
    let (call, source) = load_call_spec(ev, args[0], pos)?;
    let memo = ev.wasm_memo.clone();
    memo.calls.fetch_add(1, Ordering::Relaxed);
    let result = call_memoized(ev, &memo, &call, source, args[1], pos);
    if let Some(start) = t0 {
        let ns = start.elapsed().as_nanos() as u64;
        memo.exec_ns.fetch_add(ns, Ordering::Relaxed);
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

fn finish_hit(
    ev: &mut Evaluator,
    call: &CallSpec,
    hit: LookupHit,
    pos: Pos,
) -> EvalResult<(Word, &'static str)> {
    emit_warnings(ev, &call.name, &call.function, &hit.warnings);
    let kind = if hit.from_disk { "disk" } else { "memory" };
    match hit.outcome {
        LookupOutcome::Ok(word) => Ok((word, kind)),
        LookupOutcome::Throw(msg) => Err(Error::boxed(ErrorKind::Throw, msg, pos)),
    }
}

fn call_memoized(
    ev: &mut Evaluator,
    memo: &WasmMemo,
    call: &CallSpec,
    source: ModuleSource,
    arg: Word,
    pos: Pos,
) -> EvalResult<(Word, &'static str)> {
    let (arg_cbor, roots) = cbor::encode_arg(ev, arg, pos)?;
    let key = memo::strict_key(
        source.hash(),
        &call.function,
        &arg_cbor,
        &roots,
        &EFFECTIVE_LIMITS,
    );

    if let Some(hit) = memo.lookup(ev, &key, &roots, pos) {
        return finish_hit(ev, call, hit, pos);
    }

    // Compile before claiming `FlightGuard` so a fiber never parks while
    // holding a guard in the session-wide `WasmMemo::in_flight` map, where
    // `Runtime::teardown` could otherwise abandon it without running `Drop`.
    let compiled = ensure_compiled(ev, memo.disk_enabled(), &call.name, source, pos)?;

    // Deduplicate concurrent identical calls on a cold miss. `arg` is already
    // forced and `nix_eval_v1` has no Nix callbacks, so waiting cannot deadlock.
    let _flight = match memo.begin_flight(ev, key) {
        Flight::Lead(guard) => Some(guard),
        Flight::Wait(flight) => {
            flight.wait(ev)?;
            None
        }
    };
    if let Some(hit) = memo.lookup_mem(ev, &key) {
        return finish_hit(ev, call, hit, pos);
    }

    memo.cache_misses.fetch_add(1, Ordering::Relaxed);
    let word = execute_and_store(ev, memo, key, call, &compiled, (arg_cbor, roots), pos)?;
    Ok((word, "miss"))
}

/// Deterministic per-call limiter: growth past a declared maximum and
/// `memory.grow` past 512 MiB return `-1`, while host OOM below the cap and
/// table growth past 100,000 total elements trap uncatchably so low-RAM hosts
/// cannot take a different branch.
#[derive(Default)]
struct WasmLimiter {
    table_elements: usize,
}

impl ResourceLimiter for WasmLimiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= MAX_WASM_MEMORY_BYTES && maximum.is_none_or(|max| desired <= max))
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        Err(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        // The pooling engine reports the cap itself as a maximum.
        if maximum.is_some_and(|max| max < MAX_WASM_TABLE_ELEMENTS && desired > max) {
            return Ok(false);
        }
        let delta = desired.saturating_sub(current);
        let Some(total) = self.table_elements.checked_add(delta) else {
            return Err(wasmtime::Error::msg(format!(
                "Wasm table elements exceed maximum of {MAX_WASM_TABLE_ELEMENTS}"
            )));
        };
        if total > MAX_WASM_TABLE_ELEMENTS {
            return Err(wasmtime::Error::msg(format!(
                "Wasm table elements ({total}) exceed maximum of {MAX_WASM_TABLE_ELEMENTS}"
            )));
        }
        self.table_elements = total;
        Ok(true)
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        Err(error)
    }

    fn instances(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        MAX_WASM_TABLES
    }

    fn memories(&self) -> usize {
        MAX_WASM_MEMORIES
    }
}

enum Terminal {
    None,
    /// Validated byte range inside guest `memory`; `output_ok` diverges so the
    /// guest cannot mutate it before the host decodes and stores it.
    Ok(Range<usize>),
    Throw(String),
    Abort(String),
}

struct ResolvedRoot {
    path: Vec<u8>,
    /// True when `path` equals the unresolved root path (no symlink in root).
    #[cfg(unix)]
    unchanged: bool,
    /// Native canonical path of `path` when verified by `canon_obs`.
    #[cfg(unix)]
    canon_native: Option<Vec<u8>>,
    /// Pinned directory descriptor when `path` is a plain directory on disk.
    dir: Option<Arc<RootDir>>,
}

struct HostState {
    /// Read-only handle to the active evaluator for the synchronous duration
    /// of `execute`. `nix_eval_v1` never invokes Nix callbacks or mutates the arena.
    ev: NonNull<Evaluator>,
    pos: Pos,
    module_name: String,
    input_cbor: Vec<u8>,
    roots: PathRoots,
    /// Cached `Follow::Full` resolution and pinned directory per `root_handle`.
    resolved_roots: FxHashMap<u32, Arc<ResolvedRoot>>,
    transfer_buf: Vec<u8>,
    memory: Option<Memory>,
    terminal: Terminal,
    host_error: Option<Box<Error>>,
    warnings: Vec<String>,
    warn_bytes: usize,
    reads: Vec<Obs>,
    /// Indices into `reads` hashed by `Obs::dedupe_key` without cloning paths.
    read_index: HashTable<usize>,
    read_bytes: usize,
    impure: bool,
    started: Instant,
    limits: WasmLimiter,
}

fn hash_dedupe_key(key: (u8, &[u8], u8)) -> u64 {
    FxBuild::default().hash_one(key)
}

impl HostState {
    fn new(
        ev: NonNull<Evaluator>,
        pos: Pos,
        module_name: String,
        input_cbor: Vec<u8>,
        roots: PathRoots,
    ) -> Self {
        Self {
            ev,
            pos,
            module_name,
            input_cbor,
            roots,
            resolved_roots: FxHashMap::default(),
            transfer_buf: Vec::new(),
            memory: None,
            terminal: Terminal::None,
            host_error: None,
            warnings: Vec::new(),
            warn_bytes: 0,
            reads: Vec::new(),
            read_index: HashTable::new(),
            read_bytes: 0,
            impure: false,
            started: Instant::now(),
            limits: WasmLimiter::default(),
        }
    }

    fn ev(&self) -> &Evaluator {
        // SAFETY: `execute` holds `&mut Evaluator` exclusively while `Store` lives,
        // and host callbacks run sequentially on one thread without re-entering eval.
        unsafe { self.ev.as_ref() }
    }

    /// Keeps this call out of the memo. The run's trace still holds what
    /// the call read, so a run that made it stays cacheable.
    fn mark_impure(&mut self) {
        self.impure = true;
        self.reads = Vec::new();
        self.read_index = HashTable::new();
    }

    /// The call depended on something no observation holds, such as an I/O
    /// error or a file over the read cap: neither the memo nor the run's
    /// trace cache may keep a result that came from it.
    fn mark_untraced(&mut self) {
        self.ev().trace().mark_uncacheable();
        self.mark_impure();
    }

    fn record_opt(&mut self, obs: Option<Obs>) {
        match obs {
            Some(obs) => self.push_read(obs),
            None => self.mark_impure(),
        }
    }

    /// Records what [`canon_obs`] gave.
    fn record_canon(&mut self, canon: Option<(Obs, Option<Obs>)>) {
        let Some((canon, missing)) = canon else {
            return self.mark_impure();
        };
        self.push_read(canon);
        if let Some(missing) = missing {
            self.push_read(missing);
        }
    }

    fn push_read(&mut self, obs: Obs) {
        if self.impure {
            return;
        }
        let key = obs.dedupe_key();
        let hash = hash_dedupe_key(key);
        if let Some(&i) = self
            .read_index
            .find(hash, |&i| self.reads[i].dedupe_key() == key)
        {
            if self.reads[i] != obs {
                self.mark_impure();
            }
            return;
        }
        let target = match &obs {
            Obs::Canon { target, .. } | Obs::ReadLink { target, .. } => {
                target.as_ref().map_or(0, Vec::len)
            }
            _ => 0,
        };
        self.read_bytes = self
            .read_bytes
            .saturating_add(size_of::<Obs>() + key.1.len() + target);
        if self.read_bytes > MAX_MEMO_READ_BYTES {
            return self.mark_impure();
        }
        let idx = self.reads.len();
        self.reads.push(obs);
        self.read_index
            .insert_unique(hash, idx, |&i| hash_dedupe_key(self.reads[i].dedupe_key()));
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

fn write_guest_bytes(caller: &mut Caller<'_, HostState>, ptr: u32, bytes: &[u8]) -> EvalResult<()> {
    let mem = guest_memory(caller)?;
    let pos = caller.data().pos;
    let data = mem.data_mut(caller);
    let range = guest_range(data.len(), ptr, bytes.len(), pos)?;
    data[range].copy_from_slice(bytes);
    Ok(())
}

/// `bytes` with invalid UTF-8 replaced by `U+FFFD`, cut to at most `max_bytes`
/// on a code-point boundary.
fn truncate_utf8_lossy(bytes: &[u8], max_bytes: usize) -> String {
    // A replacement is never shorter than what it replaces, and three more
    // bytes complete a code point that starts before the limit.
    let head = &bytes[..bytes.len().min(max_bytes + 3)];
    let mut out = String::from_utf8_lossy(head).into_owned();
    out.truncate(out.floor_char_boundary(max_bytes));
    out
}

fn read_guest_message(
    caller: &mut Caller<'_, HostState>,
    ptr: u32,
    len: u32,
) -> EvalResult<String> {
    let mem = guest_memory(caller)?;
    let pos = caller.data().pos;
    let data = mem.data(&*caller);
    let range = guest_range(data.len(), ptr, len as usize, pos)?;
    Ok(truncate_utf8_lossy(&data[range], MAX_MSG_BYTES))
}

fn new_store(
    engine: &Engine,
    ev: NonNull<Evaluator>,
    pos: Pos,
    module_name: &str,
    input_cbor: Vec<u8>,
    roots: PathRoots,
) -> Store<HostState> {
    let mut store = Store::new(
        engine,
        HostState::new(ev, pos, module_name.to_string(), input_cbor, roots),
    );
    store.limiter(|state| &mut state.limits);
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|mut ctx| {
        let state = ctx.data_mut();
        if parallel::force::bail_requested(state.ev()) {
            state.host_error = Some(Error::boxed(ErrorKind::Cancelled, "cancelled", state.pos));
            return Ok(UpdateDeadline::Interrupt);
        }
        if state.started.elapsed() >= MAX_WASM_TIME {
            return Ok(UpdateDeadline::Interrupt);
        }
        Ok(UpdateDeadline::Continue(1))
    });
    store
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
            "export '{export_name}' of Wasm module '{module_name}' is not a function"
        );
    };
    func.typed(&*store).map(Some).map_err(|e| {
        Error::boxed(
            ErrorKind::Eval,
            format!(
                "Wasm function '{export_name}' of module '{module_name}' must have signature {sig_desc}: {e}"
            ),
            pos,
        )
    })
}

fn take_host_or_trap(state: &mut HostState, err: wasmtime::Error, fallback: String) -> Box<Error> {
    if let Some(host_err) = state.host_error.take() {
        return host_err;
    }
    if err.downcast_ref::<Trap>() == Some(&Trap::Interrupt) {
        let secs = MAX_WASM_TIME.as_secs();
        return Error::boxed(
            ErrorKind::Eval,
            format!("{fallback}: execution exceeded the {secs}s per-call time limit"),
            state.pos,
        );
    }
    Error::boxed(ErrorKind::Eval, format!("{fallback}: {err}"), state.pos)
}

/// A guest that stopped: its memory, and the trap with the function it was in.
type Stopped<'a> = (Memory, Option<(wasmtime::Error, &'a str)>);

struct RunResult<'a> {
    store: Store<HostState>,
    /// An error when the module did not start. Its start function or
    /// `nix_init` may have run, so `store` can hold warnings then too.
    stopped: EvalResult<Stopped<'a>>,
}

fn execute_and_store(
    ev: &mut Evaluator,
    memo: &WasmMemo,
    key: StrictKey,
    call: &CallSpec,
    compiled: &CompiledModule,
    (input_cbor, roots): (Vec<u8>, PathRoots),
    pos: Pos,
) -> EvalResult<Word> {
    let add_trace = |mut e: Box<Error>| {
        if e.kind != ErrorKind::Cancelled && e.kind != ErrorKind::Throw {
            e.add_trace(pos, "while executing a Wasm module");
        }
        e
    };
    let mut run = run_instance(
        ev,
        call,
        compiled,
        memo.disk_enabled(),
        input_cbor,
        roots,
        pos,
    )
    .map_err(add_trace)?;

    // Guest execution has stopped; release scratch buffers/fds and decode
    // `output_ok` CBOR directly from guest linear memory without copying it.
    let (terminal, warnings, reads, roots, impure) = {
        let state = run.store.data_mut();
        state.input_cbor = Vec::new();
        state.transfer_buf = Vec::new();
        state.resolved_roots.clear();
        state.read_index = HashTable::new();
        (
            mem::replace(&mut state.terminal, Terminal::None),
            mem::take(&mut state.warnings),
            mem::take(&mut state.reads),
            mem::take(&mut state.roots),
            state.impure,
        )
    };
    emit_warnings(ev, &call.name, &call.function, &warnings);
    let (memory, trap) = run.stopped.map_err(add_trace)?;
    match (terminal, trap) {
        (Terminal::Ok(range), _) => {
            let output_cbor = &memory.data(&run.store)[range];
            let word = cbor::decode_output(ev, output_cbor, &roots, pos)?;
            if !impure {
                memo.store(
                    ev,
                    key,
                    reads,
                    warnings,
                    DiskOutcome::Ok(output_cbor),
                    LookupOutcome::Ok(word),
                );
            }
            Ok(word)
        }
        (Terminal::Throw(msg), _) => {
            drop(run.store);
            if !impure {
                memo.store(
                    ev,
                    key,
                    reads,
                    warnings,
                    DiskOutcome::Throw(&msg),
                    LookupOutcome::Throw(msg.clone()),
                );
            }
            Err(Error::boxed(ErrorKind::Throw, msg, pos))
        }
        (Terminal::Abort(msg), _) => Err(add_trace(Error::boxed(ErrorKind::Abort, msg, pos))),
        (Terminal::None, None) => Err(add_trace(Error::boxed(
            ErrorKind::Eval,
            format!(
                "Wasm function '{}' of module '{}' returned without calling output_ok, output_throw, or output_abort",
                call.function, call.name
            ),
            pos,
        ))),
        (Terminal::None, Some((err, fn_label))) => Err(add_trace(take_host_or_trap(
            run.store.data_mut(),
            err,
            format!(
                "Wasm trap in function '{fn_label}' of module '{}'",
                call.name
            ),
        ))),
    }
}

fn run_instance<'a>(
    ev: &mut Evaluator,
    call: &'a CallSpec,
    compiled: &CompiledModule,
    disk_cache: bool,
    input_cbor: Vec<u8>,
    roots: PathRoots,
    pos: Pos,
) -> EvalResult<RunResult<'a>> {
    let module_name = call.name.as_str();
    let arg_len = u32::try_from(input_cbor.len()).map_err(|_| {
        Error::boxed(
            ErrorKind::Eval,
            "CBOR input exceeds 32-bit guest address space",
            pos,
        )
    })?;

    let _epoch = EPOCH_TICKER.enter();
    let session = ev.session().clone();
    let pre = &compiled.pre;
    let ev_ptr = NonNull::from(&mut *ev);
    let mut store = new_store(
        pre.module().engine(),
        ev_ptr,
        pos,
        module_name,
        input_cbor,
        roots,
    );
    let mut instantiated = pre.instantiate(&mut store);
    if matches!(&instantiated, Err(e) if e.is::<PoolConcurrencyLimitError>()) {
        let input_cbor = mem::take(&mut store.data_mut().input_cbor);
        let roots = mem::take(&mut store.data_mut().roots);
        drop(store);
        let pre = session
            .wasm
            .on_demand_module(ev, compiled, call, disk_cache, pos)?;
        let ev_ptr = NonNull::from(&mut *ev);
        store = new_store(
            pre.module().engine(),
            ev_ptr,
            pos,
            module_name,
            input_cbor,
            roots,
        );
        instantiated = pre.instantiate(&mut store);
    }
    let stopped = call_export(&mut store, instantiated, call, arg_len, pos);
    Ok(RunResult { store, stopped })
}

fn call_export<'a>(
    store: &mut Store<HostState>,
    instantiated: wasmtime::Result<Instance>,
    call: &'a CallSpec,
    arg_len: u32,
    pos: Pos,
) -> EvalResult<Stopped<'a>> {
    let module_name = call.name.as_str();
    let function_name = call.function.as_str();
    let instance = match instantiated {
        Ok(instance) => instance,
        Err(e) => {
            let state = store.data_mut();
            // The module's start function can end the call, as `nix_init` can.
            if let Some(memory) = state.memory
                && !matches!(state.terminal, Terminal::None)
            {
                return Ok((memory, None));
            }
            return Err(take_host_or_trap(
                state,
                e,
                format!("instantiating Wasm module '{module_name}' failed"),
            ));
        }
    };

    let Some(memory) = instance.get_memory(&mut *store, "memory") else {
        return Err(store.data().no_memory());
    };
    store.data_mut().memory = Some(memory);

    if let Some(init) =
        typed_export::<(), ()>(&instance, store, module_name, "nix_init", "() -> ()", pos)?
        && let Err(e) = init.call(&mut *store, ())
    {
        return Ok((memory, Some((e, "nix_init"))));
    }

    let Some(entry) = typed_export::<i32, ()>(
        &instance,
        store,
        module_name,
        function_name,
        "(i32) -> ()",
        pos,
    )?
    else {
        bail!(
            ErrorKind::Eval,
            pos,
            "Wasm module '{module_name}' does not export function '{function_name}'"
        );
    };

    let trap = entry
        .call(store, arg_len.cast_signed())
        .err()
        .map(|e| (e, function_name));
    Ok((memory, trap))
}

fn run_host<T>(
    caller: &mut Caller<'_, HostState>,
    f: impl FnOnce(&mut Caller<'_, HostState>) -> EvalResult<T>,
) -> wasmtime::Result<T> {
    if parallel::force::bail_requested(caller.data().ev()) {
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

fn register_host_functions(linker: &mut Linker<HostState>) -> wasmtime::Result<()> {
    linker.func_wrap(
        HOST_MODULE,
        "input_read",
        |mut c: Caller<'_, HostState>,
         dst_ptr: u32,
         offset: u32,
         len: u32|
         -> wasmtime::Result<i32> {
            run_host(&mut c, |c| {
                copy_host_buf_to_guest(c, |s| &s.input_cbor, dst_ptr, offset, len)
            })
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "transfer_take",
        |mut c: Caller<'_, HostState>,
         dst_ptr: u32,
         offset: u32,
         len: u32|
         -> wasmtime::Result<i32> {
            run_host(&mut c, |c| {
                copy_host_buf_to_guest(c, |s| &s.transfer_buf, dst_ptr, offset, len)
            })
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "output_ok",
        |mut c: Caller<'_, HostState>, ptr: u32, len: u32| -> wasmtime::Result<()> {
            host_output_ok(&mut c, ptr, len)
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "output_throw",
        |mut c: Caller<'_, HostState>, ptr: u32, len: u32| -> wasmtime::Result<()> {
            host_output_terminal(
                &mut c,
                ptr,
                len,
                Terminal::Throw,
                "nix_eval_v1::output_throw",
            )
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "output_abort",
        |mut c: Caller<'_, HostState>, ptr: u32, len: u32| -> wasmtime::Result<()> {
            host_output_terminal(
                &mut c,
                ptr,
                len,
                Terminal::Abort,
                "nix_eval_v1::output_abort",
            )
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "warn",
        |mut c: Caller<'_, HostState>, ptr: u32, len: u32| -> wasmtime::Result<()> {
            run_host(&mut c, |c| host_warn(c, ptr, len))
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "fs_stat",
        |mut c: Caller<'_, HostState>,
         root: u32,
         path_ptr: u32,
         path_len: u32|
         -> wasmtime::Result<i32> {
            run_host(&mut c, |c| host_fs_stat(c, root, path_ptr, path_len))
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "fs_read",
        |mut c: Caller<'_, HostState>,
         root: u32,
         path_ptr: u32,
         path_len: u32,
         buf_ptr: u32,
         buf_len: u32|
         -> wasmtime::Result<i64> {
            run_host(&mut c, |c| {
                host_fs_read(c, root, path_ptr, path_len, buf_ptr, buf_len)
            })
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "fs_read_dir",
        |mut c: Caller<'_, HostState>,
         root: u32,
         path_ptr: u32,
         path_len: u32,
         buf_ptr: u32,
         buf_len: u32|
         -> wasmtime::Result<i64> {
            run_host(&mut c, |c| {
                host_fs_read_dir(c, root, path_ptr, path_len, buf_ptr, buf_len)
            })
        },
    )?;
    Ok(())
}

fn copy_host_buf_to_guest(
    caller: &mut Caller<'_, HostState>,
    select: impl FnOnce(&HostState) -> &[u8],
    dst_ptr: u32,
    offset: u32,
    len: u32,
) -> EvalResult<i32> {
    let mem = guest_memory(caller)?;
    let (data, state) = mem.data_and_store_mut(&mut *caller);
    // Bounds-check the guest destination before returning `ERR_OUT_OF_RANGE`.
    let range = guest_range(data.len(), dst_ptr, len as usize, state.pos)?;
    let src = select(state);
    let start = offset as usize;
    let Some(end) = start.checked_add(len as usize) else {
        return Ok(NIX_ERR_OUT_OF_RANGE);
    };
    if end > src.len() {
        return Ok(NIX_ERR_OUT_OF_RANGE);
    }
    data[range].copy_from_slice(&src[start..end]);
    Ok(NIX_OK)
}

fn deliver_transfer(
    caller: &mut Caller<'_, HostState>,
    bytes: Vec<u8>,
    buf_ptr: u32,
    buf_len: u32,
) -> EvalResult<i64> {
    let Ok(n) = u32::try_from(bytes.len()) else {
        return Ok(i64::from(NIX_ERR_LIMIT_EXCEEDED));
    };
    if n <= buf_len {
        write_guest_bytes(caller, buf_ptr, &bytes)?;
    } else {
        caller.data_mut().transfer_buf = bytes;
    }
    Ok(i64::from(n))
}

fn host_output_ok(caller: &mut Caller<'_, HostState>, ptr: u32, len: u32) -> wasmtime::Result<()> {
    let range = run_host(caller, |c| {
        let mem = guest_memory(c)?;
        let pos = c.data().pos;
        let range = guest_range(mem.data_size(&*c), ptr, len as usize, pos)?;
        if range.len() > MAX_CBOR_BYTES {
            bail!(
                ErrorKind::Eval,
                pos,
                "Wasm output exceeds maximum size of {MAX_CBOR_BYTES} bytes"
            );
        }
        Ok(range)
    })?;
    caller.data_mut().terminal = Terminal::Ok(range);
    Err(wasmtime::Error::msg("nix_eval_v1::output_ok"))
}

fn host_output_terminal(
    caller: &mut Caller<'_, HostState>,
    ptr: u32,
    len: u32,
    mk: fn(String) -> Terminal,
    trap_label: &'static str,
) -> wasmtime::Result<()> {
    let msg = run_host(caller, |c| read_guest_message(c, ptr, len))?;
    caller.data_mut().terminal = mk(msg);
    Err(wasmtime::Error::msg(trap_label))
}

fn host_warn(caller: &mut Caller<'_, HostState>, ptr: u32, len: u32) -> EvalResult<()> {
    let msg = read_guest_message(caller, ptr, len)?;
    let state = caller.data_mut();
    if state.warnings.len() >= MAX_WARNINGS
        || state.warn_bytes.saturating_add(msg.len()) > MAX_TOTAL_WARN_BYTES
    {
        bail!(
            ErrorKind::Eval,
            state.pos,
            "Wasm module '{}' exceeded warning limit",
            state.module_name
        );
    }
    state.warn_bytes += msg.len();
    state.warnings.push(msg);
    Ok(())
}

/// What a filesystem import reads: the source, its path once located, and
/// for a source on disk, the directory the read stays below.
struct FsTarget {
    src: SrcPath,
    loc_path: Vec<u8>,
    beneath: Option<Beneath>,
}

fn fs_io_trap(caller: &mut Caller<'_, HostState>, verb: &str, err: impl Display) -> Box<Error> {
    let state = caller.data_mut();
    state.mark_untraced();
    Error::boxed(
        ErrorKind::Eval,
        format!(
            "host file system error while {verb} in Wasm module '{}': {err}",
            state.module_name
        ),
        state.pos,
    )
}

/// Resolves and caches `root_handle` (`Follow::Full`) along with a pinned
/// directory descriptor when it names a plain directory on disk.
fn cached_root(
    caller: &mut Caller<'_, HostState>,
    root_handle: u32,
    pos: Pos,
) -> EvalResult<Arc<ResolvedRoot>> {
    if let Some(cached) = caller.data().resolved_roots.get(&root_handle) {
        return Ok(Arc::clone(cached));
    }
    let root_path = caller
        .data()
        .roots
        .get(root_handle)
        .expect("checked root handle")
        .to_vec();
    let ev = caller.data().ev();
    let path = store_hooks::resolve_links(ev, &root_path, Follow::Full, pos)
        .map_err(|e| fs_io_trap(caller, "resolving root path", e.msg))?;
    #[cfg(unix)]
    let unchanged = path == root_path;
    // the check compares with where the root leads, so a memo hit holds
    // only while it leads there still
    #[cfg(unix)]
    let mut canon_native = None;
    if !caller.data().impure {
        let canon = canon_obs(root_path, &path);
        #[cfg(unix)]
        if let Some((
            Obs::Canon {
                target: Some(t), ..
            },
            None,
        )) = &canon
        {
            canon_native = Some(t.clone());
        }
        caller.data_mut().record_canon(canon);
    }
    let ev = caller.data().ev();
    let dir = if split_store_path(&path).is_none() || store_hooks::locate(ev, &path).is_none() {
        read_base(ev, &path, &path)
            .and_then(|(base, at)| RootDir::open(&base, below(&path, at)).ok())
            .map(Arc::new)
    } else {
        None
    };
    let entry = Arc::new(ResolvedRoot {
        path,
        #[cfg(unix)]
        unchanged,
        #[cfg(unix)]
        canon_native,
        dir,
    });
    caller
        .data_mut()
        .resolved_roots
        .insert(root_handle, Arc::clone(&entry));
    Ok(entry)
}

struct ParsedPath {
    joined: Vec<u8>,
    /// Byte length of the validated UTF-8 relative suffix at the end of `joined`.
    rel_len: usize,
    pos: Pos,
}

impl ParsedPath {
    #[cfg(unix)]
    fn rel(&self) -> &str {
        // `parse_fs_path` validated `rel` as UTF-8 and appended it verbatim.
        from_utf8(&self.joined[self.joined.len() - self.rel_len..]).expect("validated UTF-8 rel")
    }
}

fn parse_fs_path(
    caller: &mut Caller<'_, HostState>,
    root_handle: u32,
    path_ptr: u32,
    path_len: u32,
) -> EvalResult<Result<ParsedPath, i32>> {
    let mem = guest_memory(caller)?;
    let (data, state) = mem.data_and_store_mut(&mut *caller);
    let range = guest_range(data.len(), path_ptr, path_len as usize, state.pos)?;
    if range.len() > MAX_REL_PATH_BYTES {
        return Ok(Err(NIX_ERR_LIMIT_EXCEEDED));
    }
    let Ok(rel) = from_utf8(&data[range]) else {
        return Ok(Err(NIX_ERR_INVALID_PATH));
    };
    if cbor::validate_rel_path(rel).is_err() {
        return Ok(Err(NIX_ERR_INVALID_PATH));
    }
    let Some(root_path) = state.roots.get(root_handle) else {
        return Ok(Err(NIX_ERR_INVALID_HANDLE));
    };
    Ok(Ok(ParsedPath {
        joined: cbor::join_root(root_path, rel),
        rel_len: rel.len(),
        pos: state.pos,
    }))
}

/// Optimistic Unix fast path for a non-empty relative path under a pinned
/// plain-disk root: skips per-component `resolve_links` and `canonicalize`,
/// relying on `Beneath`'s no-symlink walk. Callers fall back to
/// [`resolve_fs_target_slow`] on symlinks (`ELOOP`) or semantic errors.
#[cfg(unix)]
struct FastTarget {
    src: SrcPath,
    loc_path: Vec<u8>,
    beneath: Beneath,
    root: Arc<ResolvedRoot>,
}

#[cfg(unix)]
impl FastTarget {
    /// Builds the `Obs::Canon` proven by a successful no-symlink walk, avoiding
    /// allocation when the fast path falls back or the call is already impure.
    fn canon(&self, parsed: &ParsedPath, mode: Follow) -> Option<Obs> {
        let base = self.root.canon_native.as_deref()?;
        let rel = parsed.rel();
        Some(if mode == Follow::Ancestors {
            let parent_rel = rel.rsplit_once('/').map_or("", |(p, _)| p);
            Obs::Canon {
                path: eval::dir_of(&parsed.joined).to_vec(),
                target: Some(cbor::join_root(base, parent_rel)),
            }
        } else {
            Obs::Canon {
                path: parsed.joined.clone(),
                target: Some(cbor::join_root(base, rel)),
            }
        })
    }

    /// Records the `Obs::ReadLink { target: None }` entries that
    /// `resolve_links` would have recorded for `rel`, without extra syscalls,
    /// after `Beneath` proved those components are not symlinks.
    fn record_trace_links(&self, ev: &Evaluator, parsed: &ParsedPath, mode: Follow) {
        if !ev.trace().is_on() {
            return;
        }
        let rel = parsed.rel();
        let checked = match mode {
            Follow::Full => rel,
            Follow::Ancestors => rel.rsplit_once('/').map_or("", |(p, _)| p),
        };
        if checked.is_empty() {
            return;
        }
        let mut prefix = Vec::with_capacity(self.root.path.len() + 1 + checked.len());
        prefix.extend_from_slice(&self.root.path);
        for seg in checked.split('/') {
            if !prefix.ends_with(b"/") {
                prefix.push(b'/');
            }
            prefix.extend_from_slice(seg.as_bytes());
            if store_hooks::allowed(ev, &prefix) {
                ev.trace().record(Obs::ReadLink {
                    path: prefix.clone(),
                    target: None,
                });
            }
        }
    }
}

#[cfg(unix)]
fn try_fast_target(
    caller: &mut Caller<'_, HostState>,
    root_handle: u32,
    parsed: &ParsedPath,
) -> EvalResult<Option<FastTarget>> {
    if parsed.rel_len == 0 {
        return Ok(None);
    }
    let ev = caller.data().ev();
    if store_hooks::locate(ev, &parsed.joined).is_some()
        || !store_hooks::allowed(ev, &parsed.joined)
    {
        return Ok(None);
    }
    let root = cached_root(caller, root_handle, parsed.pos)?;
    let Some(dir) = root.dir.as_ref().map(Arc::clone) else {
        return Ok(None);
    };
    let ev = caller.data().ev();
    // Under pure/restricted eval, `resolve_links` skips components that are not
    // allowed, so require `root` itself to be allowed before trusting `root.dir`.
    if ev.confined() && !store_hooks::allowed(ev, &root.path) {
        return Ok(None);
    }
    if !caller.data().impure && root.canon_native.is_none() {
        return Ok(None);
    }
    let rel = parsed.rel();
    let loc_path = if !root.unchanged {
        let candidate = cbor::join_root(&root.path, rel);
        if store_hooks::locate(ev, &candidate).is_some() || !store_hooks::allowed(ev, &candidate) {
            return Ok(None);
        }
        if ev.confined() {
            candidate
        } else {
            parsed.joined.clone()
        }
    } else {
        parsed.joined.clone()
    };
    Ok(Some(FastTarget {
        src: store_hooks::fs_path(&loc_path),
        loc_path,
        beneath: Beneath::from_root(dir, rel.as_bytes().to_vec()),
        root,
    }))
}

#[cfg(unix)]
fn is_fast_fallback_err(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::IsADirectory
    ) || errno::is_not_directory(e)
        || errno::is_loop(e)
}

/// Resolves `(root, parsed)` inside `root`'s bound source tree, checking
/// symlink containment and pure/restricted evaluation.
fn resolve_fs_target_slow(
    caller: &mut Caller<'_, HostState>,
    root_handle: u32,
    parsed: ParsedPath,
    mode: Follow,
) -> EvalResult<Result<FsTarget, i32>> {
    let ParsedPath {
        joined,
        rel_len,
        pos,
    } = parsed;
    let rel_empty = rel_len == 0;
    let (resolved_root, pinned_root, resolved_target) = if rel_empty && mode == Follow::Ancestors {
        let ev = caller.data().ev();
        let r = store_hooks::resolve_links(ev, &joined, Follow::Ancestors, pos)
            .map_err(|e| fs_io_trap(caller, "resolving path", e.msg))?;
        (r.clone(), None, r)
    } else {
        let rr = cached_root(caller, root_handle, pos)?;
        let resolved_target = if rel_empty {
            rr.path.clone()
        } else {
            let ev = caller.data().ev();
            store_hooks::resolve_links(ev, &joined, mode, pos)
                .map_err(|e| fs_io_trap(caller, "resolving path", e.msg))?
        };
        (rr.path.clone(), rr.dir.clone(), resolved_target)
    };

    let record_target_canon =
        |caller: &mut Caller<'_, HostState>, joined: Vec<u8>, resolved: &[u8]| {
            if caller.data().impure {
                return;
            }
            // `fs_stat` (`Follow::Ancestors`) does not follow a final symlink, so
            // record only its parent directory to avoid tracking the link target.
            let canon = if mode == Follow::Ancestors {
                canon_obs(eval::dir_of(&joined).to_vec(), eval::dir_of(resolved))
            } else {
                canon_obs(joined, resolved)
            };
            caller.data_mut().record_canon(canon);
        };

    if !eval::under(&resolved_target, &resolved_root) {
        record_target_canon(caller, joined, &resolved_target);
        return Ok(Err(NIX_ERR_ACCESS_DENIED));
    }

    let ev = caller.data().ev();
    let (loc_path, at) = store_hooks::locate_resolved(ev, &joined, &resolved_target);
    match store_hooks::admits(ev, at.as_ref(), &loc_path, mode, pos) {
        Ok(true) => {}
        // as for `pathExists`, the run's trace holds what decided this
        Ok(false) => {
            caller.data_mut().mark_impure();
            return Ok(Err(NIX_ERR_ACCESS_DENIED));
        }
        Err(e) => return Err(fs_io_trap(caller, "checking path access", e.msg)),
    }

    let in_tree = at.is_some();
    let src = at.unwrap_or_else(|| store_hooks::fs_path(&loc_path));
    let Ok(beneath) = beneath(
        ev,
        &src,
        in_tree,
        &loc_path,
        &resolved_root,
        pinned_root,
        &resolved_target,
    ) else {
        return Err(fs_io_trap(
            caller,
            "confining path",
            "path changed while resolving symlinks",
        ));
    };
    if !rel_empty || mode == Follow::Ancestors {
        record_target_canon(caller, joined, &resolved_target);
    }
    Ok(Ok(FsTarget {
        src,
        loc_path,
        beneath,
    }))
}

/// Where a read of `path` below `root`, neither in a source tree, starts: at
/// what grants a confined evaluation the read, else at the root. `None` when
/// the allow list does not hold `path`.
fn read_base<'a>(ev: &Evaluator, root: &'a [u8], path: &'a [u8]) -> Option<(ReadBase, &'a [u8])> {
    let at = if ev.confined() {
        store_hooks::grant(ev, path)?
    } else {
        root
    };
    Some((ReadBase::Checked(sys::path_from_internal(at)), at))
}

/// Where a read of `src` on disk stays: below the root's directory, along
/// the path the check resolved to `target`. `None` for a source no file
/// system holds. `Err` when the source no longer lines up with the path the
/// check resolved.
fn beneath(
    ev: &Evaluator,
    src: &SrcPath,
    in_tree: bool,
    loc_path: &[u8],
    root: &[u8],
    pinned_root: Option<Arc<RootDir>>,
    target: &[u8],
) -> Result<Option<Beneath>, ()> {
    let Src::Fs { root: disk, .. } = &src.src else {
        return Ok(None);
    };
    let (base, at) = if in_tree {
        // a tree on disk: its path is the source's less the part in the tree
        let tree = match src.rel.is_empty() {
            true => Some(loc_path),
            false => (loc_path.strip_suffix(src.rel.as_slice())).and_then(|t| t.strip_suffix(b"/")),
        };
        let tree = tree.filter(|_| loc_path == target).ok_or(())?;
        (ReadBase::Tree(disk.clone()), tree)
    } else if let Some(dir) = pinned_root {
        let rel = below(target, root).to_vec();
        return Ok(Some(Beneath::from_root(dir, rel)));
    } else {
        read_base(ev, root, target).ok_or(())?
    };
    // a root above the base holds all of it
    let root = if eval::under(root, at) { root } else { at };
    Ok(Some(Beneath::new(
        base,
        below(root, at),
        below(target, root),
    )))
}

/// `path` from `base`, which holds it.
fn below<'a>(path: &'a [u8], base: &[u8]) -> &'a [u8] {
    let rest = &path[base.len().min(path.len())..];
    rest.strip_prefix(b"/").unwrap_or(rest)
}

/// The `Obs::Canon` of `joined`, when the kernel resolves it where the walk
/// that gave `resolved` did. `None` when a link moved in between: the target
/// recorded would not be the one the call went on to use. A missing `joined`
/// is held by two observations, see [`missing_obs`].
fn canon_obs(joined: Vec<u8>, resolved: &[u8]) -> Option<(Obs, Option<Obs>)> {
    let Some(target) = trace::canon_target(&joined) else {
        return missing_obs(joined, resolved);
    };
    let agrees = if resolved == joined.as_slice() {
        leads_to_itself(&joined, &target)
    } else {
        trace::canon_target(resolved).as_ref() == Some(&target)
    };
    agrees.then_some((
        Obs::Canon {
            path: joined,
            target: Some(target),
        },
        None,
    ))
}

/// [`canon_obs`] of a path that leads nowhere: where its deepest directory is,
/// and that the next name is not in it. That the path leads nowhere is not
/// enough, as it stays true when a directory above becomes a link out of the
/// root. `None` when the walk followed a link to a missing target, as one
/// missing target cannot be told from another.
fn missing_obs(joined: Vec<u8>, resolved: &[u8]) -> Option<(Obs, Option<Obs>)> {
    if resolved != joined.as_slice() {
        return None;
    }
    // no link replaces a part of a store path, which may be only in memory
    if split_store_path(&joined).is_some() {
        let canon = Obs::Canon {
            path: joined,
            target: None,
        };
        return Some((canon, None));
    }
    let mut next = joined.as_slice();
    let (dir, target) = loop {
        let dir = eval::dir_of(next);
        if dir.len() >= next.len() {
            return None;
        }
        if let Some(target) = trace::canon_target(dir) {
            break (dir, target);
        }
        next = dir;
    };
    let entry = trace::stat_metadata(&sys::native_path(next), false);
    let missing = matches!(Kind::observed(&entry), Ok(Kind::Missing));
    (missing && leads_to_itself(dir, &target)).then(|| {
        (
            Obs::Canon {
                path: dir.to_vec(),
                target: Some(target),
            },
            Some(Obs::Stat {
                path: next.to_vec(),
                follow: false,
                kind: Kind::Missing,
            }),
        )
    })
}

/// Whether the kernel's `target` of `path` is `path`, for a walk that met no
/// link. Windows spells a canonical path in another form.
fn leads_to_itself(path: &[u8], target: &[u8]) -> bool {
    cfg!(not(unix)) || sys::from_native(target).as_ref() == path
}

fn kind_to_file_type(kind: Kind) -> i32 {
    match kind {
        Kind::Missing => NIX_FILE_MISSING,
        Kind::Regular => NIX_FILE_REGULAR,
        Kind::Directory => NIX_FILE_DIRECTORY,
        Kind::Symlink => NIX_FILE_SYMLINK,
        Kind::Other => NIX_FILE_OTHER,
    }
}

/// Maps a semantic file-open error to its deterministic `nix_eval_v1` code;
/// returns `None` for unexpected host I/O or OS permission errors (which trap).
fn map_file_io_err(e: &io::Error) -> Option<i32> {
    match e.kind() {
        io::ErrorKind::NotFound => Some(NIX_ERR_NOT_FOUND),
        io::ErrorKind::IsADirectory => Some(NIX_ERR_NOT_FILE),
        _ if errno::is_not_directory(e) => Some(NIX_ERR_NOT_FOUND),
        _ => None,
    }
}

/// Maps a semantic directory-open error to its deterministic `nix_eval_v1`
/// code; returns `None` for unexpected host I/O or OS permission errors.
fn map_dir_io_err(e: &io::Error) -> Option<i32> {
    match e.kind() {
        io::ErrorKind::NotFound => Some(NIX_ERR_NOT_FOUND),
        _ if errno::is_not_directory(e) => Some(NIX_ERR_NOT_DIR),
        _ => None,
    }
}

/// Records what a failed `fs_read` or `fs_read_dir` of `src` depended on,
/// in the memo and in the run's trace, returning the final error code (for
/// `fs_read_dir`, `ENOTDIR` from a non-directory ancestor becomes
/// `ERR_NOT_FOUND` once the follow-up stat sees `Missing`). A stat that
/// disagrees with `code` marks the call untraced.
fn record_failure(
    caller: &mut Caller<'_, HostState>,
    target: &FsTarget,
    mut code: i32,
    wanted: Kind,
) -> i32 {
    let want_obs = !caller.data().impure;
    let beneath = target.beneath.as_ref();
    let (kind, obs) = (target.src).stat_with_obs(caller.data().ev(), true, want_obs, beneath);
    let now = Kind::observed_kind(kind.as_ref().copied()).ok();
    if code == NIX_ERR_NOT_DIR && now == Some(Kind::Missing) {
        code = NIX_ERR_NOT_FOUND;
    }
    let agrees = |k: Kind| match code {
        NIX_ERR_NOT_FOUND => k == Kind::Missing,
        _ => k != Kind::Missing && k != wanted,
    };
    let state = caller.data_mut();
    if !now.is_some_and(agrees) {
        state.mark_untraced();
        return code;
    }
    let obs = obs.filter(|_| {
        code != NIX_ERR_NOT_FOUND || memo::missing_path_memoizable(state.ev(), &target.loc_path)
    });
    state.record_opt(obs);
    code
}

fn host_fs_stat(
    caller: &mut Caller<'_, HostState>,
    root: u32,
    path_ptr: u32,
    path_len: u32,
) -> EvalResult<i32> {
    let parsed = match parse_fs_path(caller, root, path_ptr, path_len)? {
        Ok(parsed) => parsed,
        Err(code) => return Ok(code),
    };
    #[cfg(unix)]
    if let Some(fast) = try_fast_target(caller, root, &parsed)? {
        // Call `Beneath::stat` directly so a fallback `ELOOP` never touches
        // `ev.trace().record_kind` (which would mark the run uncacheable).
        match fast.beneath.stat(false) {
            Ok(entry) => {
                let kind = match entry {
                    EntryKind::Regular => Kind::Regular,
                    EntryKind::Directory => Kind::Directory,
                    EntryKind::Symlink => Kind::Symlink,
                    EntryKind::Other => Kind::Other,
                };
                let ev = caller.data().ev();
                fast.record_trace_links(ev, &parsed, Follow::Ancestors);
                ev.trace().stat(&fast.loc_path, false, kind);
                let state = caller.data_mut();
                if !state.impure {
                    if let Some(c) = fast.canon(&parsed, Follow::Ancestors) {
                        state.push_read(c);
                    }
                    state.push_read(Obs::Stat {
                        path: sys::from_native(&fast.loc_path).into_owned(),
                        follow: false,
                        kind,
                    });
                }
                return Ok(kind_to_file_type(kind));
            }
            Err(e) if !is_fast_fallback_err(&e) => {
                return Err(fs_io_trap(caller, "getting file status", e));
            }
            Err(_) => {}
        }
    }
    let target = match resolve_fs_target_slow(caller, root, parsed, Follow::Ancestors)? {
        Ok(target) => target,
        Err(code) => return Ok(code),
    };
    let want_obs = !caller.data().impure;
    let beneath = target.beneath.as_ref();
    let (res, obs) = (target.src).stat_with_obs(caller.data().ev(), false, want_obs, beneath);
    match Kind::observed_kind(res.as_ref().copied()) {
        Ok(kind) => {
            let obs = obs.filter(|_| {
                kind != Kind::Missing
                    || memo::missing_path_memoizable(caller.data().ev(), &target.loc_path)
            });
            caller.data_mut().record_opt(obs);
            Ok(kind_to_file_type(kind))
        }
        Err(e) => Err(fs_io_trap(caller, "getting file status", e)),
    }
}

/// Runs a `Follow::Full` `fs_read` or `fs_read_dir` operation through the
/// optimistic Unix fast path when eligible, falling back to full symlink
/// resolution only on symlinks or semantic errors.
fn run_fs_full<T>(
    caller: &mut Caller<'_, HostState>,
    root: u32,
    parsed: ParsedPath,
    wanted: Kind,
    map_err: fn(&io::Error) -> Option<i32>,
    mut op: impl FnMut(
        &mut Caller<'_, HostState>,
        &SrcPath,
        Option<&Beneath>,
    ) -> Result<Option<T>, store_hooks::Failed>,
) -> EvalResult<Result<(T, Option<Obs>), i32>> {
    #[cfg(unix)]
    if let Some(fast) = try_fast_target(caller, root, &parsed)? {
        match op(caller, &fast.src, Some(&fast.beneath)) {
            Ok(Some(val)) => {
                fast.record_trace_links(caller.data().ev(), &parsed, Follow::Full);
                let canon = (!caller.data().impure)
                    .then(|| fast.canon(&parsed, Follow::Full))
                    .flatten();
                return Ok(Ok((val, canon)));
            }
            Ok(None) => {
                caller.data_mut().mark_untraced();
                return Ok(Err(NIX_ERR_LIMIT_EXCEEDED));
            }
            Err((verb, e)) if !is_fast_fallback_err(&e) => {
                return Err(fs_io_trap(caller, verb, e));
            }
            Err(_) => {}
        }
    }
    let target = match resolve_fs_target_slow(caller, root, parsed, Follow::Full)? {
        Ok(target) => target,
        Err(code) => return Ok(Err(code)),
    };
    match op(caller, &target.src, target.beneath.as_ref()) {
        Ok(Some(val)) => Ok(Ok((val, None))),
        // no observation holds a size or truncated listing
        Ok(None) => {
            caller.data_mut().mark_untraced();
            Ok(Err(NIX_ERR_LIMIT_EXCEEDED))
        }
        Err((verb, e)) => match map_err(&e) {
            Some(code) => Ok(Err(record_failure(caller, &target, code, wanted))),
            None => Err(fs_io_trap(caller, verb, e)),
        },
    }
}

/// Clears any staged overflow buffer and bounds-checks `(buf_ptr, buf_len)`
/// upfront, including on error and overflow paths.
fn begin_fs_transfer(
    caller: &mut Caller<'_, HostState>,
    buf_ptr: u32,
    buf_len: u32,
) -> EvalResult<(Memory, Range<usize>)> {
    caller.data_mut().transfer_buf = Vec::new();
    let mem = guest_memory(caller)?;
    let pos = caller.data().pos;
    let range = guest_range(mem.data_size(&*caller), buf_ptr, buf_len as usize, pos)?;
    Ok((mem, range))
}

fn host_fs_read(
    caller: &mut Caller<'_, HostState>,
    root: u32,
    path_ptr: u32,
    path_len: u32,
    buf_ptr: u32,
    buf_len: u32,
) -> EvalResult<i64> {
    let (mem, buf_range) = begin_fs_transfer(caller, buf_ptr, buf_len)?;
    let parsed = match parse_fs_path(caller, root, path_ptr, path_len)? {
        Ok(parsed) => parsed,
        Err(code) => return Ok(i64::from(code)),
    };
    let (read, canon) = match run_fs_full(
        caller,
        root,
        parsed,
        Kind::Regular,
        map_file_io_err,
        |c, src, beneath| {
            let (data, state) = mem.data_and_store_mut(c);
            src.read_file_into_capped(
                state.ev(),
                &mut data[buf_range.clone()],
                MAX_FS_READ_BYTES,
                !state.impure,
                beneath,
            )
        },
    )? {
        Ok(ok) => ok,
        Err(code) => return Ok(i64::from(code)),
    };
    let (data, state) = mem.data_and_store_mut(caller);
    if let Some(c) = canon {
        state.push_read(c);
    }
    let (slice, disk) = match &read {
        ReadInto::Inline(len, disk) => (&data[buf_range.start..buf_range.start + len], disk),
        ReadInto::Staged(bytes, disk) => (bytes.as_slice(), disk),
    };
    let len = slice.len() as i64;
    let obs = (!state.impure)
        .then(|| disk.as_ref().and_then(|d| d.file_obs(slice)))
        .flatten();
    state.record_opt(obs);
    if let ReadInto::Staged(bytes, _) = read {
        state.transfer_buf = bytes;
    }
    Ok(len)
}

fn host_fs_read_dir(
    caller: &mut Caller<'_, HostState>,
    root: u32,
    path_ptr: u32,
    path_len: u32,
    buf_ptr: u32,
    buf_len: u32,
) -> EvalResult<i64> {
    begin_fs_transfer(caller, buf_ptr, buf_len)?;
    let parsed = match parse_fs_path(caller, root, path_ptr, path_len)? {
        Ok(parsed) => parsed,
        Err(code) => return Ok(i64::from(code)),
    };
    let ((entries, obs), canon) = match run_fs_full(
        caller,
        root,
        parsed,
        Kind::Directory,
        map_dir_io_err,
        |c, src, beneath| {
            let want_obs = !c.data().impure;
            // Each CBOR map entry takes at least its name plus 2 framing bytes.
            src.read_dir_with_obs(c.data().ev(), want_obs, Some((MAX_CBOR_BYTES, 2)), beneath)
        },
    )? {
        Ok(ok) => ok,
        Err(code) => return Ok(i64::from(code)),
    };
    let state = caller.data_mut();
    if let Some(c) = canon {
        state.push_read(c);
    }
    state.record_opt(obs);
    match cbor::encode_dir_listing(&entries, |ft| kind_to_file_type(trace::nar_kind(ft)) as u8) {
        Ok(bytes) => deliver_transfer(caller, bytes, buf_ptr, buf_len),
        Err(()) => {
            caller.data_mut().mark_impure();
            Ok(i64::from(NIX_ERR_LIMIT_EXCEEDED))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::eval::EvalConfig;
    use crate::parallel::force;
    use crate::parallel::sched::Task;
    use crate::sys::path_to_internal;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// Teardown frees a parked fiber's stack without dropping what is on it.
    #[test]
    fn a_call_parked_at_teardown_does_not_keep_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let module = b"\0asm\x01\0\0\0";
        fs::write(dir.path().join("m.wasm"), module).unwrap();
        let base = path_to_internal(dir.path());
        let ev = EvalConfig::new().session(Session::new()).build();
        let session = Arc::downgrade(ev.session());
        parallel::try_run(2, ev, move |ev| {
            // a compile that never ends, so nothing wakes the calls below
            let hash = *blake3::hash(module).as_bytes();
            mem::forget(ev.session().wasm.begin_compile(ev, hash));
            let calls = ev
                .eval_string(
                    r#"let
                      call = path: builtins.wasm { inherit path; function = "f"; } null;
                      compiling = call ./m.wasm;
                    in [ compiling (call (builtins.seq compiling ./m.wasm)) ]"#,
                    &base,
                )
                .unwrap();
            for start in 0..2 {
                let task = Task {
                    kind: force::T_LIST_WHNF,
                    obj: calls,
                    start,
                    len: 1,
                };
                force::resubmit(ev, task);
            }
            // SAFETY: the main fiber's slot outlives this closure.
            let rt = unsafe { &*ev.par.slot }.runtime();
            let t0 = Instant::now();
            while rt.stat_fiber_parks.load(Ordering::Relaxed) < 2 {
                assert!(t0.elapsed() < Duration::from_secs(10), "no call parked");
                thread::yield_now();
            }
        })
        .unwrap();
        assert!(session.upgrade().is_none());
    }

    #[test]
    fn a_canon_observation_needs_the_walk_and_the_kernel_to_agree() {
        let dir = tempfile::tempdir().unwrap();
        let base = path_to_internal(&fs::canonicalize(dir.path()).unwrap());
        let at = |rel: &str| [base.as_slice(), b"/", rel.as_bytes()].concat();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::create_dir(dir.path().join("b")).unwrap();
        symlink("a", dir.path().join("link")).unwrap();

        let canon = Obs::Canon {
            path: at("link"),
            target: Some(at("a")),
        };
        assert_eq!(canon_obs(at("link"), &at("a")), Some((canon, None)));
        // the walk followed the link to `b` before it moved to `a`
        assert_eq!(canon_obs(at("link"), &at("b")), None);
        assert!(canon_obs(at("a"), &at("a")).is_some());

        // a link to nothing keeps no target, so it cannot be held to one
        symlink("gone", dir.path().join("dangling")).unwrap();
        assert_eq!(canon_obs(at("dangling"), &at("gone")), None);
        let canon = Obs::Canon {
            path: base.clone(),
            target: Some(base.clone()),
        };
        let missing = Obs::Stat {
            path: at("gone"),
            follow: false,
            kind: Kind::Missing,
        };
        // the walk saw no link at `link`, then it was swapped for a link to `a`
        assert_eq!(canon_obs(at("link"), &at("link")), None);
        assert_eq!(
            canon_obs(at("gone/x"), &at("gone/x")),
            Some((canon, Some(missing)))
        );
    }

    #[test]
    fn truncate_utf8_lossy_respects_code_point_boundaries() {
        let s = "ab\u{1f600}cd".as_bytes(); // 2 + 4 + 2 = 8 bytes
        assert_eq!(truncate_utf8_lossy(s, 8), "ab\u{1f600}cd");
        assert_eq!(truncate_utf8_lossy(s, 6), "ab\u{1f600}");
        assert_eq!(truncate_utf8_lossy(s, 5), "ab");
        assert_eq!(truncate_utf8_lossy(s, 3), "ab");
        assert_eq!(truncate_utf8_lossy(b"a\xffb", 5), "a\u{fffd}b");
        assert_eq!(truncate_utf8_lossy(b"a\xff\xc3\xa9", 4), "a\u{fffd}");
        assert_eq!(truncate_utf8_lossy(b"a\xffb", 3), "a");
    }
}
