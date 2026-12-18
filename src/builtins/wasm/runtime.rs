//! Deterministic `nix_eval_v1` WebAssembly runtime backed by Wasmtime.

use std::ffi::OsStr;
use std::io;
use std::mem;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::str::from_utf8;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::Instant;

use wasmtime::{
    Cache, CacheConfig, Caller, Config, Engine, Instance, InstanceAllocationStrategy, InstancePre,
    Linker, Memory, Module, PoolConcurrencyLimitError, PoolingAllocationConfig, Store, StoreLimits,
    StoreLimitsBuilder, Trap, TypedFunc, WasmParams, WasmResults,
};

use super::cbor::{self, MAX_CBOR_BYTES, PathRoots};
use super::fifo::FifoCache;
use super::memo::{self, LookupOutcome, MAX_MEMO_READ_BYTES, MemoOutcome, WasmMemo};
use crate::builtins::beneath::Beneath;
use crate::builtins::core::say;
use crate::builtins::paths;
use crate::builtins::store_hooks::{self, Follow};
use crate::cachefs;
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::events::Group;
use crate::parallel;
use crate::runtime::{Value, Word};
use crate::session::Session;
use crate::store::nar::FileType;
use crate::store::path::split_store_path;
use crate::store::source::{Src, SrcPath};
use crate::syntax::symbol::FxHashMap;
use crate::sys::{self, OsStrExt, errno};
use crate::trace::{self, Kind, Obs};

const HOST_MODULE: &str = "nix_eval_v1";

/// Fixed per-call linear memory cap of 256 MiB (4096 pages), independent of host RAM.
const MAX_WASM_MEMORY_BYTES: usize = 256 * 1024 * 1024;
/// Fixed per-call table element cap, independent of host RAM.
const MAX_WASM_TABLE_ELEMENTS: usize = 100_000;
const MAX_WASM_MEMORIES: usize = 1;
const MAX_WASM_TABLES: usize = 16;
const POOL_INSTANCES: u32 = 32;
const POOL_TABLES: u32 = 64;
const MAX_CACHED_MODULES: usize = 256;
/// Local execution fuel guard; exhaustion traps uncatchably.
const MAX_WASM_FUEL: u64 = 10_000_000_000;
/// Single `fs_read` byte cap (64 MiB).
const MAX_FS_READ_BYTES: usize = 64 * 1024 * 1024;
/// A filesystem import's path at most: resolving one costs time in its length.
const MAX_FS_PATH_BYTES: usize = 4096;
/// Per-message cap for `output_throw`, `output_abort`, and `warn` (1 MiB).
const MAX_MSG_BYTES: usize = 1024 * 1024;
const MAX_WARNINGS: usize = 1000;
const MAX_TOTAL_WARN_BYTES: usize = 4 * 1024 * 1024;

// Shared signed error codes (`nix_eval_v1.h`).
const NIX_OK: i32 = 0;
const NIX_ERR_NOT_FOUND: i32 = -1;
const NIX_ERR_NOT_FILE: i32 = -2;
const NIX_ERR_NOT_DIR: i32 = -3;
const NIX_ERR_ACCESS_DENIED: i32 = -4;
const NIX_ERR_INVALID_PATH: i32 = -5;
const NIX_ERR_INVALID_HANDLE: i32 = -6;
const NIX_ERR_LIMIT_EXCEEDED: i32 = -7;
const NIX_ERR_OUT_OF_RANGE: i32 = -8;
const NIX_ERR_IO: i32 = -9;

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

/// Shared Wasmtime engine, host linker, and compiled module caches owned by a `Session`.
pub(crate) struct WasmRuntime {
    engine_and_linker: OnceLock<Result<(Engine, Linker<HostState>), String>>,
    modules: RwLock<FifoCache<[u8; 32], CompiledModule>>,
    path_modules: RwLock<FifoCache<Vec<u8>, CachedPathModule>>,
    on_demand: OnceLock<Result<(Engine, Linker<HostState>), String>>,
    on_demand_modules: RwLock<FifoCache<[u8; 32], InstancePre<HostState>>>,
    /// Whether an engine above writes Wasmtime's disk cache.
    disk_cache: AtomicBool,
    /// The engine compiles use once the session may no longer write that
    /// cache: it turned read-only after an engine was built.
    uncached: OnceLock<Result<(Engine, Linker<HostState>), String>>,
}

impl Default for WasmRuntime {
    fn default() -> Self {
        Self {
            engine_and_linker: OnceLock::new(),
            modules: RwLock::new(FifoCache::new(MAX_CACHED_MODULES)),
            path_modules: RwLock::new(FifoCache::new(MAX_CACHED_MODULES)),
            on_demand: OnceLock::new(),
            on_demand_modules: RwLock::new(FifoCache::new(MAX_CACHED_MODULES)),
            disk_cache: AtomicBool::new(false),
            uncached: OnceLock::new(),
        }
    }
}

impl WasmRuntime {
    fn engine_and_linker(
        &self,
        session: &Session,
        pos: Pos,
    ) -> EvalResult<&(Engine, Linker<HostState>)> {
        self.engine_in(&self.engine_and_linker, session, true, pos)
    }

    fn on_demand_engine(
        &self,
        session: &Session,
        pos: Pos,
    ) -> EvalResult<&(Engine, Linker<HostState>)> {
        self.engine_in(&self.on_demand, session, false, pos)
    }

    /// The engine in `slot` for a compile, built on first use. An engine
    /// cannot drop its disk cache, so once `session` may no longer write it
    /// (`--cache-read-only` set later), compiles use one without it.
    fn engine_in<'a>(
        &'a self,
        slot: &'a OnceLock<Result<(Engine, Linker<HostState>), String>>,
        session: &Session,
        pooled: bool,
        pos: Pos,
    ) -> EvalResult<&'a (Engine, Linker<HostState>)> {
        let build = |pooled| {
            let (built, cached) = make_engine_and_linker(session, pooled);
            if cached {
                self.disk_cache.store(true, Ordering::Relaxed);
            }
            built
        };
        let divert =
            self.disk_cache.load(Ordering::Relaxed) && wasmtime_cache_dir(session).is_none();
        let built = match divert {
            true => self.uncached.get_or_init(|| build(false)),
            false => slot.get_or_init(|| build(pooled)),
        };
        built
            .as_ref()
            .map_err(|msg| Error::boxed(ErrorKind::Eval, msg.clone(), pos))
    }

    fn on_demand_module(
        &self,
        ev: &mut Evaluator,
        compiled: &CompiledModule,
        path_word: Word,
        name: &str,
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
        let (at, shown, _) = paths::realise_file(ev, path_word, pos)?;
        let bytes = paths::read_file_bytes_with_meta(ev, &at, &shown, pos)?.0;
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
        let pre = match compile_module(engine, linker, name, bytes, pos) {
            Ok(pre) => pre,
            Err(e) => {
                // Retry on-demand only if the pool rejected the module's slot shape;
                // validation or link errors fail identically on both engines.
                if let Ok((od_engine, od_linker)) = self.on_demand_engine(session, pos)
                    && let Ok(pre) = compile_module(od_engine, od_linker, name, bytes, pos)
                {
                    pre
                } else {
                    return Err(e);
                }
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
            && d.obs(hash) == c.obs
        {
            ev.trace().file_hashed(&d.path, &d.meta, hash, d.stamp);
            return Ok((c.compiled.clone(), c.name.clone()));
        }

        let (bytes, read) = paths::read_file_bytes_with_meta(ev, &at, &shown, pos)?;
        let name = module_display_name(&shown);
        let compiled = self.compile_bytes(ev.session(), &name, &bytes, pos)?;
        if let Some(d) = read
            && let Some(obs) = d.file_obs(&bytes)
            && !matches!(
                obs,
                Obs::File {
                    mtime_ns: trace::UNTRUSTED_MTIME,
                    ..
                }
            )
        {
            self.path_modules.write().unwrap().insert(
                d.path,
                CachedPathModule {
                    name: name.clone(),
                    obs,
                    compiled: compiled.clone(),
                },
            );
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
    let module = Module::from_binary(engine, bytes).map_err(|e| {
        Error::boxed(
            ErrorKind::Eval,
            format!("failed to compile Wasm module '{name}': {e}"),
            pos,
        )
    })?;

    for imp in module.imports() {
        let m = imp.module();
        if m == "wasi_snapshot_preview1" || m.starts_with("wasi:") {
            bail!(
                ErrorKind::Eval,
                pos,
                "Wasm module '{name}' imports '{m}::{}', but WASI is disabled for deterministic evaluation",
                imp.name()
            );
        }
        if m != HOST_MODULE {
            bail!(
                ErrorKind::Eval,
                pos,
                "Wasm module '{name}' imports '{m}::{}'; only '{HOST_MODULE}' imports are allowed",
                imp.name()
            );
        }
    }

    let mut has_memory = false;
    for exp in module.exports() {
        if let Some(mem_ty) = exp.ty().memory() {
            if mem_ty.is_shared() {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "Wasm module '{name}' exports shared memory, which is disabled for deterministic evaluation"
                );
            }
            if exp.name() == "memory" {
                has_memory = true;
            }
        }
    }
    if !has_memory {
        bail!(
            ErrorKind::Eval,
            pos,
            "Wasm module '{name}' does not export linear memory 'memory'"
        );
    }

    linker.instantiate_pre(&module).map_err(|e| {
        Error::boxed(
            ErrorKind::Eval,
            format!("linking Wasm module '{name}': {e}"),
            pos,
        )
    })
}

/// Where Wasmtime's disk cache, which writes whenever it reads, may go for
/// `session`: nowhere in a read-only run, by the flag or by the setting, nor
/// under a root that is also the base, which nothing writes.
fn wasmtime_cache_dir(session: &Session) -> Option<PathBuf> {
    let settings = session.settings();
    if !settings.cache || session.cache_read_only() || settings.cache_read_only {
        return None;
    }
    let root = cachefs::session_root(session)?;
    let dir = root.join("wasmtime");
    let base = (session.cache_base_dir()).or_else(|| settings.cache_base_dir.clone());
    // the roots, then the stores, as `cachefs::Layered::open` compares them
    let shared = base.is_some_and(|b| {
        cachefs::same_dir(&root, &b) || cachefs::same_dir(&dir, &b.join("wasmtime"))
    });
    (!shared).then_some(dir)
}

/// The engine's configuration, and whether it writes Wasmtime's disk cache.
fn configure_base_engine(session: &Session) -> (Config, bool) {
    let mut config = Config::new();
    // Threads stay compiled out because Wasmtime's `threads` feature is off.
    config.cranelift_nan_canonicalization(true);
    config.wasm_relaxed_simd(false);
    config.wasm_memory64(false);
    config.memory_init_cow(true);
    config.consume_fuel(true);

    let mut cached = false;
    if let Some(dir) = wasmtime_cache_dir(session)
        && cachefs::create_dir(&dir).is_ok()
    {
        let mut cache_cfg = CacheConfig::new();
        cache_cfg.with_directory(dir);
        if let Ok(cache) = Cache::new(cache_cfg) {
            config.cache(Some(cache));
            cached = true;
        }
    }
    (config, cached)
}

/// The engine and its linker, and whether the engine writes Wasmtime's disk
/// cache (when it was configured to, whether it was built or not).
fn make_engine_and_linker(
    session: &Session,
    pooled: bool,
) -> (Result<(Engine, Linker<HostState>), String>, bool) {
    let (base, cached) = configure_base_engine(session);
    (build_engine_and_linker(&base, pooled), cached)
}

fn build_engine_and_linker(
    base: &Config,
    pooled: bool,
) -> Result<(Engine, Linker<HostState>), String> {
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

    let engine = match pooled_engine {
        Some(Ok(engine)) => engine,
        _ => Engine::new(base).map_err(|e| format!("failed to initialize Wasm engine: {e}"))?,
    };

    let mut linker = Linker::new(&engine);
    register_host_functions(&mut linker)
        .map_err(|e| format!("registering Wasm host functions: {e}"))?;
    Ok((engine, linker))
}

struct LoadedCall {
    compiled: CompiledModule,
    path_word: Word,
    name: String,
    function: String,
}

fn load_call_spec(ev: &mut Evaluator, cfg: Word, pos: Pos) -> EvalResult<LoadedCall> {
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

    let path_word = path_attr.cell.get();
    let session = ev.session().clone();
    let (compiled, name) = session.wasm.load_path_module(ev, path_word, pos)?;
    Ok(LoadedCall {
        compiled,
        path_word,
        name,
        function,
    })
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
    let call = load_call_spec(ev, args[0], pos)?;
    let memo = ev.wasm_memo.clone();
    memo.calls.fetch_add(1, Ordering::Relaxed);
    let result = call_memoized(ev, &memo, &call, args[1], pos);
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

fn call_memoized(
    ev: &mut Evaluator,
    memo: &WasmMemo,
    call: &LoadedCall,
    arg: Word,
    pos: Pos,
) -> EvalResult<(Word, &'static str)> {
    let (arg_cbor, roots) = cbor::encode_arg(ev, arg, pos)?;
    let key = memo::strict_key(&call.compiled.hash, &call.function, &arg_cbor, &roots);

    if let Some(hit) = memo.lookup(ev, &key, &roots, pos)? {
        emit_warnings(ev, &call.name, &call.function, &hit.warnings);
        let kind = if hit.from_disk { "disk" } else { "memory" };
        return match hit.outcome {
            LookupOutcome::Ok(word) => Ok((word, kind)),
            LookupOutcome::Throw(msg) => Err(Error::boxed(ErrorKind::Throw, msg, pos)),
        };
    }

    memo.cache_misses.fetch_add(1, Ordering::Relaxed);
    let outcome = execute(ev, call, arg_cbor, roots.clone(), pos).map_err(|mut e| {
        if e.kind != ErrorKind::Cancelled && e.kind != ErrorKind::Throw {
            e.add_trace(pos, "while executing a Wasm module");
        }
        e
    })?;

    emit_warnings(ev, &call.name, &call.function, &outcome.warnings);
    match outcome.result {
        ExecResult::Ok(output_cbor) => {
            let word = cbor::decode_output(ev, &output_cbor, &roots, pos)?;
            if !outcome.impure {
                memo.store(
                    ev,
                    key,
                    outcome.reads,
                    outcome.warnings,
                    MemoOutcome::Ok(output_cbor),
                    Some(word),
                );
            }
            Ok((word, "miss"))
        }
        ExecResult::Throw(msg) => {
            if !outcome.impure {
                memo.store(
                    ev,
                    key,
                    outcome.reads,
                    outcome.warnings,
                    MemoOutcome::Throw(msg.clone()),
                    None,
                );
            }
            Err(Error::boxed(ErrorKind::Throw, msg, pos))
        }
    }
}

enum Terminal {
    None,
    Ok(Vec<u8>),
    Throw(String),
    Abort(String),
}

enum ExecResult {
    Ok(Vec<u8>),
    Throw(String),
}

struct ExecOutcome {
    result: ExecResult,
    warnings: Vec<String>,
    reads: Vec<Obs>,
    impure: bool,
}

struct HostState {
    /// Read-only handle to the active evaluator for the synchronous duration
    /// of `execute`. `nix_eval_v1` never invokes Nix callbacks or mutates the arena.
    ev: NonNull<Evaluator>,
    pos: Pos,
    module_name: String,
    input_cbor: Vec<u8>,
    roots: PathRoots,
    transfer_buf: Vec<u8>,
    memory: Option<Memory>,
    terminal: Terminal,
    host_error: Option<Box<Error>>,
    warnings: Vec<String>,
    warn_bytes: usize,
    reads: Vec<Obs>,
    read_index: FxHashMap<(u8, Vec<u8>, u8), usize>,
    read_bytes: usize,
    impure: bool,
    limits: StoreLimits,
}

impl HostState {
    fn new(
        ev: NonNull<Evaluator>,
        pos: Pos,
        module_name: String,
        input_cbor: Vec<u8>,
        roots: PathRoots,
    ) -> Self {
        // Returning `-1` on memory.grow past 256 MiB keeps the cap deterministic
        // across hosts; host OOM below the cap still aborts uncatchably.
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_WASM_MEMORY_BYTES)
            .table_elements(MAX_WASM_TABLE_ELEMENTS)
            .memories(MAX_WASM_MEMORIES)
            .tables(MAX_WASM_TABLES)
            .trap_on_grow_failure(false)
            .build();
        Self {
            ev,
            pos,
            module_name,
            input_cbor,
            roots,
            transfer_buf: Vec::new(),
            memory: None,
            terminal: Terminal::None,
            host_error: None,
            warnings: Vec::new(),
            warn_bytes: 0,
            reads: Vec::new(),
            read_index: FxHashMap::default(),
            read_bytes: 0,
            impure: false,
            limits,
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
        self.reads.clear();
        self.read_index.clear();
    }

    /// The call depended on something no observation holds, such as an I/O
    /// error or a file over the read cap: neither the memo nor the run's
    /// trace cache may keep a result that came from it.
    fn mark_untraced(&mut self) {
        self.ev().trace().mark_uncacheable();
        self.mark_impure();
    }

    fn record_opt(&mut self, obs: Option<Obs>, want_obs: bool) {
        match obs {
            Some(obs) => self.push_read(obs),
            None if want_obs => self.mark_impure(),
            None => {}
        }
    }

    fn push_read(&mut self, obs: Obs) {
        if self.impure {
            return;
        }
        let (kind, subject, flag) = obs.dedupe_key();
        let key = (kind, subject.into_owned(), flag);
        match self.read_index.get(&key) {
            Some(&i) if self.reads[i] == obs => return,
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
        self.read_index.insert(key, self.reads.len());
        self.reads.push(obs);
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

fn read_guest_bytes(
    caller: &mut Caller<'_, HostState>,
    ptr: u32,
    len: usize,
) -> EvalResult<Vec<u8>> {
    let mem = guest_memory(caller)?;
    let pos = caller.data().pos;
    let data = mem.data(&*caller);
    let range = guest_range(data.len(), ptr, len, pos)?;
    Ok(data[range].to_vec())
}

fn write_guest_bytes(caller: &mut Caller<'_, HostState>, ptr: u32, bytes: &[u8]) -> EvalResult<()> {
    let mem = guest_memory(caller)?;
    let pos = caller.data().pos;
    let data = mem.data_mut(caller);
    let range = guest_range(data.len(), ptr, bytes.len(), pos)?;
    data[range].copy_from_slice(bytes);
    Ok(())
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
    let slice = &data[range];
    let capped = &slice[..slice.len().min(MAX_MSG_BYTES)];
    Ok(String::from_utf8_lossy(capped).into_owned())
}

fn new_store(
    engine: &Engine,
    ev: NonNull<Evaluator>,
    pos: Pos,
    module_name: &str,
    input_cbor: Vec<u8>,
    roots: PathRoots,
) -> EvalResult<Store<HostState>> {
    let mut store = Store::new(
        engine,
        HostState::new(ev, pos, module_name.to_string(), input_cbor, roots),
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
    if err.downcast_ref::<Trap>() == Some(&Trap::OutOfFuel) {
        return Error::boxed(
            ErrorKind::Eval,
            format!("{fallback}: out of fuel (the budget of one call is {MAX_WASM_FUEL})"),
            state.pos,
        );
    }
    Error::boxed(ErrorKind::Eval, format!("{fallback}: {err}"), state.pos)
}

fn execute(
    ev: &mut Evaluator,
    call: &LoadedCall,
    input_cbor: Vec<u8>,
    roots: PathRoots,
    pos: Pos,
) -> EvalResult<ExecOutcome> {
    let module_name = call.name.as_str();
    let function_name = call.function.as_str();
    let arg_len = u32::try_from(input_cbor.len()).map_err(|_| {
        Error::boxed(
            ErrorKind::Eval,
            "CBOR input exceeds 32-bit guest address space",
            pos,
        )
    })?;

    let session = ev.session().clone();
    let pre = &call.compiled.pre;
    let ev_ptr = NonNull::from(&mut *ev);
    let mut store = new_store(
        pre.module().engine(),
        ev_ptr,
        pos,
        module_name,
        input_cbor,
        roots,
    )?;
    let mut instantiated = pre.instantiate(&mut store);
    if matches!(&instantiated, Err(e) if e.is::<PoolConcurrencyLimitError>()) {
        let input_cbor = mem::take(&mut store.data_mut().input_cbor);
        let roots = mem::take(&mut store.data_mut().roots);
        drop(store);
        let pre =
            session
                .wasm
                .on_demand_module(ev, &call.compiled, call.path_word, module_name, pos)?;
        let ev_ptr = NonNull::from(&mut *ev);
        store = new_store(
            pre.module().engine(),
            ev_ptr,
            pos,
            module_name,
            input_cbor,
            roots,
        )?;
        instantiated = pre.instantiate(&mut store);
    }
    let instance = instantiated.map_err(|e| {
        take_host_or_trap(
            store.data_mut(),
            e,
            format!("instantiating Wasm module '{module_name}' failed"),
        )
    })?;

    let Some(mem_exp) = instance.get_memory(&mut store, "memory") else {
        return Err(store.data().no_memory());
    };
    store.data_mut().memory = Some(mem_exp);

    if let Some(init) = typed_export::<(), ()>(
        &instance,
        &mut store,
        module_name,
        "nix_init",
        "() -> ()",
        pos,
    )? && let Err(e) = init.call(&mut store, ())
    {
        return finish_execution(ev, store.data_mut(), call, Some((e, "nix_init")));
    }

    let Some(entry) = typed_export::<i32, ()>(
        &instance,
        &mut store,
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
        .call(&mut store, arg_len.cast_signed())
        .err()
        .map(|e| (e, function_name));
    finish_execution(ev, store.data_mut(), call, trap)
}

fn finish_execution(
    ev: &mut Evaluator,
    state: &mut HostState,
    call: &LoadedCall,
    trap: Option<(wasmtime::Error, &str)>,
) -> EvalResult<ExecOutcome> {
    let warnings = mem::take(&mut state.warnings);
    let reads = mem::take(&mut state.reads);
    let impure = state.impure;
    let pos = state.pos;
    match (mem::replace(&mut state.terminal, Terminal::None), trap) {
        (Terminal::Ok(bytes), None) => Ok(ExecOutcome {
            result: ExecResult::Ok(bytes),
            warnings,
            reads,
            impure,
        }),
        (Terminal::Throw(msg), _) => Ok(ExecOutcome {
            result: ExecResult::Throw(msg),
            warnings,
            reads,
            impure,
        }),
        (Terminal::Abort(msg), _) => {
            emit_warnings(ev, &call.name, &call.function, &warnings);
            Err(Error::boxed(ErrorKind::Abort, msg, pos))
        }
        (Terminal::None, None) => {
            emit_warnings(ev, &call.name, &call.function, &warnings);
            bail!(
                ErrorKind::Eval,
                pos,
                "Wasm function '{}' of module '{}' returned without calling output_ok, output_throw, or output_abort",
                call.function,
                call.name
            )
        }
        (Terminal::None | Terminal::Ok(_), Some((err, fn_label))) => {
            emit_warnings(ev, &call.name, &call.function, &warnings);
            Err(take_host_or_trap(
                state,
                err,
                format!(
                    "Wasm trap in function '{fn_label}' of module '{}'",
                    call.name
                ),
            ))
        }
    }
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
        "host_caps",
        |_c: Caller<'_, HostState>| -> i64 { 0 },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "input_read",
        |mut c: Caller<'_, HostState>,
         dst_ptr: u32,
         offset: u32,
         len: u32|
         -> wasmtime::Result<i32> {
            run_host(&mut c, |c| host_input_read(c, dst_ptr, offset, len))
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
            run_host(&mut c, |c| host_transfer_take(c, dst_ptr, offset, len))
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "output_ok",
        |mut c: Caller<'_, HostState>, ptr: u32, len: u32| -> wasmtime::Result<()> {
            run_host(&mut c, |c| host_output_ok(c, ptr, len))
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "output_throw",
        |mut c: Caller<'_, HostState>, ptr: u32, len: u32| -> wasmtime::Result<()> {
            host_output_throw(&mut c, ptr, len)
        },
    )?;
    linker.func_wrap(
        HOST_MODULE,
        "output_abort",
        |mut c: Caller<'_, HostState>, ptr: u32, len: u32| -> wasmtime::Result<()> {
            host_output_abort(&mut c, ptr, len)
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
    let src = select(state);
    let start = offset as usize;
    let Some(end) = start.checked_add(len as usize) else {
        return Ok(NIX_ERR_OUT_OF_RANGE);
    };
    if end > src.len() {
        return Ok(NIX_ERR_OUT_OF_RANGE);
    }
    let range = guest_range(data.len(), dst_ptr, len as usize, state.pos)?;
    data[range].copy_from_slice(&src[start..end]);
    Ok(NIX_OK)
}

fn host_input_read(
    caller: &mut Caller<'_, HostState>,
    dst_ptr: u32,
    offset: u32,
    len: u32,
) -> EvalResult<i32> {
    copy_host_buf_to_guest(caller, |s| &s.input_cbor, dst_ptr, offset, len)
}

fn host_transfer_take(
    caller: &mut Caller<'_, HostState>,
    dst_ptr: u32,
    offset: u32,
    len: u32,
) -> EvalResult<i32> {
    copy_host_buf_to_guest(caller, |s| &s.transfer_buf, dst_ptr, offset, len)
}

fn deliver_transfer(
    caller: &mut Caller<'_, HostState>,
    bytes: Vec<u8>,
    buf_ptr: u32,
    buf_len: u32,
) -> EvalResult<i64> {
    let Ok(n) = u32::try_from(bytes.len()) else {
        caller.data_mut().transfer_buf.clear();
        return Ok(i64::from(NIX_ERR_LIMIT_EXCEEDED));
    };
    if n <= buf_len {
        write_guest_bytes(caller, buf_ptr, &bytes)?;
        caller.data_mut().transfer_buf.clear();
    } else {
        caller.data_mut().transfer_buf = bytes;
    }
    Ok(i64::from(n))
}

fn host_output_ok(caller: &mut Caller<'_, HostState>, ptr: u32, len: u32) -> EvalResult<()> {
    let pos = caller.data().pos;
    if !matches!(caller.data().terminal, Terminal::None) {
        bail!(
            ErrorKind::Eval,
            pos,
            "Wasm module '{}' called output_ok more than once",
            caller.data().module_name
        );
    }
    if len as usize > MAX_CBOR_BYTES {
        bail!(
            ErrorKind::Eval,
            pos,
            "Wasm output exceeds maximum size of {MAX_CBOR_BYTES} bytes"
        );
    }
    let bytes = read_guest_bytes(caller, ptr, len as usize)?;
    caller.data_mut().terminal = Terminal::Ok(bytes);
    Ok(())
}

fn host_output_terminal(
    caller: &mut Caller<'_, HostState>,
    ptr: u32,
    len: u32,
    mk: fn(String) -> Terminal,
    trap_label: &'static str,
) -> wasmtime::Result<()> {
    match read_guest_message(caller, ptr, len) {
        Ok(msg) => {
            caller.data_mut().terminal = mk(msg);
            Err(wasmtime::Error::msg(trap_label))
        }
        Err(err) => {
            let m = err.msg.clone();
            caller.data_mut().host_error = Some(err);
            Err(wasmtime::Error::msg(m))
        }
    }
}

fn host_output_throw(
    caller: &mut Caller<'_, HostState>,
    ptr: u32,
    len: u32,
) -> wasmtime::Result<()> {
    host_output_terminal(
        caller,
        ptr,
        len,
        Terminal::Throw,
        "nix_eval_v1::output_throw",
    )
}

fn host_output_abort(
    caller: &mut Caller<'_, HostState>,
    ptr: u32,
    len: u32,
) -> wasmtime::Result<()> {
    host_output_terminal(
        caller,
        ptr,
        len,
        Terminal::Abort,
        "nix_eval_v1::output_abort",
    )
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

fn is_within(path: &[u8], root: &[u8]) -> bool {
    if path == root {
        return true;
    }
    if root == b"/" {
        return path.starts_with(b"/");
    }
    path.starts_with(root) && path.get(root.len()) == Some(&b'/')
}

/// What a filesystem import reads: the source, its path once located, and
/// for a source on disk, the directory the read stays below.
struct FsTarget {
    src: SrcPath,
    loc_path: Vec<u8>,
    beneath: Option<Beneath>,
}

/// Resolves `(root, path_bytes)` inside `root`'s bound source tree, checking
/// relative path normalization, symlink containment, and pure/restricted eval.
fn resolve_fs_target(
    caller: &mut Caller<'_, HostState>,
    root_handle: u32,
    path_ptr: u32,
    path_len: u32,
    mode: Follow,
) -> EvalResult<Result<FsTarget, i32>> {
    let raw_path = read_guest_bytes(caller, path_ptr, path_len as usize)?;
    if raw_path.len() > MAX_FS_PATH_BYTES {
        return Ok(Err(NIX_ERR_LIMIT_EXCEEDED));
    }
    let Ok(rel) = from_utf8(&raw_path) else {
        return Ok(Err(NIX_ERR_INVALID_PATH));
    };
    if cbor::validate_rel_path(rel).is_err() {
        return Ok(Err(NIX_ERR_INVALID_PATH));
    }
    let Some(root_path) = caller.data().roots.get(root_handle).map(<[u8]>::to_vec) else {
        return Ok(Err(NIX_ERR_INVALID_HANDLE));
    };

    let joined = cbor::join_root(&root_path, rel);
    let pos = caller.data().pos;
    let ev = caller.data().ev();

    let root_mode = if rel.is_empty() && mode == Follow::Ancestors {
        Follow::Ancestors
    } else {
        Follow::Full
    };
    let Ok(resolved_root) = store_hooks::resolve_links(ev, &root_path, root_mode, pos) else {
        caller.data_mut().mark_untraced();
        return Ok(Err(NIX_ERR_IO));
    };
    let Ok(resolved_target) = store_hooks::resolve_links(ev, &joined, mode, pos) else {
        caller.data_mut().mark_untraced();
        return Ok(Err(NIX_ERR_IO));
    };
    // the check compares with where the root leads, so a memo hit holds only
    // while it leads there still
    if !rel.is_empty() {
        let canon = canon_obs(root_path, &resolved_root);
        caller.data_mut().record_opt(canon, true);
    }
    let ev = caller.data().ev();
    if !is_within(&resolved_target, &resolved_root) {
        let canon = canon_obs(joined, &resolved_target);
        caller.data_mut().record_opt(canon, true);
        return Ok(Err(NIX_ERR_ACCESS_DENIED));
    }

    let (loc_path, at) = match store_hooks::located(ev, joined.clone(), mode, pos) {
        Ok(pair) => pair,
        Err(_) => {
            caller.data_mut().mark_untraced();
            return Ok(Err(NIX_ERR_IO));
        }
    };
    match store_hooks::admits(ev, at.as_ref(), &loc_path, mode, pos) {
        Ok(true) => {}
        // as for `pathExists`, the run's trace holds what decided this
        Ok(false) => {
            caller.data_mut().mark_impure();
            return Ok(Err(NIX_ERR_ACCESS_DENIED));
        }
        Err(_) => {
            caller.data_mut().mark_untraced();
            return Ok(Err(NIX_ERR_IO));
        }
    }

    let in_tree = at.is_some();
    let src = at.unwrap_or_else(|| store_hooks::fs_path(&loc_path));
    let Ok(beneath) = beneath(&src, in_tree, &loc_path, &resolved_root, &resolved_target) else {
        caller.data_mut().mark_untraced();
        return Ok(Err(NIX_ERR_IO));
    };
    if !caller.data().impure {
        let canon = canon_obs(joined, &resolved_target);
        caller.data_mut().record_opt(canon, true);
    }
    Ok(Ok(FsTarget {
        src,
        loc_path,
        beneath,
    }))
}

/// Where a read of `src` on disk stays: below the root's directory, along
/// the path the check resolved from it to `target`. `None` for a source no
/// file system holds. `Err` when the source no longer lines up with the
/// path the check resolved.
fn beneath(
    src: &SrcPath,
    in_tree: bool,
    loc_path: &[u8],
    root: &[u8],
    target: &[u8],
) -> Result<Option<Beneath>, ()> {
    let Src::Fs { root: disk, .. } = &src.src else {
        return Ok(None);
    };
    if !in_tree {
        let root_dir = sys::path_from_internal(root);
        return Ok(Some(Beneath::new(root_dir, below(target, root))));
    }
    // a tree on disk: its path is the source's less the part in the tree
    let tree = match src.rel.is_empty() {
        true => Some(loc_path),
        false => (loc_path.strip_suffix(src.rel.as_slice())).and_then(|t| t.strip_suffix(b"/")),
    };
    match tree {
        Some(_) if loc_path != target => Err(()),
        Some(tree) if is_within(root, tree) => Ok(Some(Beneath::new(
            join_rel(disk, &below(root, tree)),
            below(target, root),
        ))),
        // the root holds the whole tree
        Some(_) => Ok(Some(Beneath::new(disk.clone(), src.rel.clone()))),
        None => Err(()),
    }
}

/// `path` from `base`, which holds it.
fn below(path: &[u8], base: &[u8]) -> Vec<u8> {
    let rest = &path[base.len().min(path.len())..];
    rest.strip_prefix(b"/").unwrap_or(rest).to_vec()
}

fn join_rel(dir: &Path, rel: &[u8]) -> PathBuf {
    match rel.is_empty() {
        true => dir.to_path_buf(),
        false => dir.join(OsStr::from_bytes(rel)),
    }
}

/// The `Obs::Canon` of `joined`, when the kernel resolves it where the walk
/// that gave `resolved` did. `None` when a link moved in between: the target
/// recorded would not be the one the call went on to use. `None` too when
/// the walk followed a link to a missing target, as one missing target
/// cannot be told from another.
fn canon_obs(joined: Vec<u8>, resolved: &[u8]) -> Option<Obs> {
    let target = trace::canon_target(&joined);
    let agrees = resolved == joined.as_slice()
        || (target.is_some() && trace::canon_target(resolved) == target);
    agrees.then_some(Obs::Canon {
        path: joined,
        target,
    })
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

fn file_type_to_code(ft: FileType) -> u8 {
    match ft {
        FileType::Regular => NIX_FILE_REGULAR as u8,
        FileType::Directory => NIX_FILE_DIRECTORY as u8,
        FileType::Symlink => NIX_FILE_SYMLINK as u8,
        FileType::Unknown => NIX_FILE_OTHER as u8,
    }
}

fn map_file_io_err(e: &io::Error) -> i32 {
    match e.kind() {
        io::ErrorKind::NotFound => NIX_ERR_NOT_FOUND,
        io::ErrorKind::PermissionDenied => NIX_ERR_ACCESS_DENIED,
        io::ErrorKind::IsADirectory => NIX_ERR_NOT_FILE,
        _ if errno::is_not_directory(e) => NIX_ERR_NOT_FOUND,
        _ => NIX_ERR_IO,
    }
}

fn map_dir_io_err(e: &io::Error) -> i32 {
    match e.kind() {
        io::ErrorKind::NotFound => NIX_ERR_NOT_FOUND,
        io::ErrorKind::PermissionDenied => NIX_ERR_ACCESS_DENIED,
        _ if errno::is_not_directory(e) => NIX_ERR_NOT_DIR,
        _ => NIX_ERR_IO,
    }
}

/// Records what a failed `fs_read` or `fs_read_dir` of `src` depended on,
/// in the memo and in the run's trace. A stat taken now must agree with
/// `code`: `Missing` for a miss, anything but `wanted` for the wrong type.
/// One that does not (the path changed since the call failed), or any other
/// error, leaves no observation that would tell a later run, so neither the
/// memo nor the run's trace cache keeps the call.
fn record_failure(
    caller: &mut Caller<'_, HostState>,
    target: &FsTarget,
    want_obs: bool,
    code: i32,
    wanted: Kind,
) {
    let agrees = |k: Kind| match code {
        NIX_ERR_NOT_FOUND => k == Kind::Missing,
        _ => k != Kind::Missing && k != wanted,
    };
    if !matches!(code, NIX_ERR_NOT_FOUND | NIX_ERR_NOT_FILE | NIX_ERR_NOT_DIR) {
        return caller.data_mut().mark_untraced();
    }
    let beneath = target.beneath.as_ref();
    let (kind, obs) = (target.src).stat_with_obs(caller.data().ev(), true, want_obs, beneath);
    let now = match kind {
        Ok(k) => Some(k),
        Err(e) if e.kind() == io::ErrorKind::NotFound || errno::is_not_directory(&e) => {
            Some(Kind::Missing)
        }
        Err(_) => None,
    };
    let state = caller.data_mut();
    if !now.is_some_and(agrees) {
        return state.mark_untraced();
    }
    let obs =
        obs.filter(|_| code != NIX_ERR_NOT_FOUND || split_store_path(&target.loc_path).is_none());
    state.record_opt(obs, want_obs);
}

fn host_fs_stat(
    caller: &mut Caller<'_, HostState>,
    root: u32,
    path_ptr: u32,
    path_len: u32,
) -> EvalResult<i32> {
    let target = match resolve_fs_target(caller, root, path_ptr, path_len, Follow::Ancestors)? {
        Ok(target) => target,
        Err(code) => return Ok(code),
    };
    let want_obs = !caller.data().impure;
    let beneath = target.beneath.as_ref();
    let (res, obs) = (target.src).stat_with_obs(caller.data().ev(), false, want_obs, beneath);
    let state = caller.data_mut();
    match res {
        Ok(kind) => {
            state.record_opt(obs, want_obs);
            Ok(kind_to_file_type(kind))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound || errno::is_not_directory(&e) => {
            let obs = obs.filter(|_| split_store_path(&target.loc_path).is_none());
            state.record_opt(obs, want_obs);
            Ok(NIX_FILE_MISSING)
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            state.mark_untraced();
            Ok(NIX_ERR_ACCESS_DENIED)
        }
        Err(_) => {
            state.mark_untraced();
            Ok(NIX_ERR_IO)
        }
    }
}

fn host_fs_read(
    caller: &mut Caller<'_, HostState>,
    root: u32,
    path_ptr: u32,
    path_len: u32,
    buf_ptr: u32,
    buf_len: u32,
) -> EvalResult<i64> {
    let target = match resolve_fs_target(caller, root, path_ptr, path_len, Follow::Full)? {
        Ok(target) => target,
        Err(code) => {
            caller.data_mut().transfer_buf.clear();
            return Ok(i64::from(code));
        }
    };
    let want_obs = !caller.data().impure;
    let read = (target.src).read_file_with_meta_capped(
        caller.data().ev(),
        MAX_FS_READ_BYTES,
        target.beneath.as_ref(),
    );
    match read {
        Ok(Some((bytes, disk))) => {
            let obs = want_obs
                .then(|| disk.and_then(|d| d.file_obs(&bytes)))
                .flatten();
            caller.data_mut().record_opt(obs, want_obs);
            deliver_transfer(caller, bytes, buf_ptr, buf_len)
        }
        // no observation holds a size
        Ok(None) => {
            caller.data_mut().mark_untraced();
            caller.data_mut().transfer_buf.clear();
            Ok(i64::from(NIX_ERR_LIMIT_EXCEEDED))
        }
        Err((_verb, e)) => {
            caller.data_mut().transfer_buf.clear();
            let code = map_file_io_err(&e);
            record_failure(caller, &target, want_obs, code, Kind::Regular);
            Ok(i64::from(code))
        }
    }
}

fn host_fs_read_dir(
    caller: &mut Caller<'_, HostState>,
    root: u32,
    path_ptr: u32,
    path_len: u32,
    buf_ptr: u32,
    buf_len: u32,
) -> EvalResult<i64> {
    let target = match resolve_fs_target(caller, root, path_ptr, path_len, Follow::Full)? {
        Ok(target) => target,
        Err(code) => {
            caller.data_mut().transfer_buf.clear();
            return Ok(i64::from(code));
        }
    };
    let want_obs = !caller.data().impure;
    // a listing that cannot fit the transfer is not read to its end
    let listing = (target.src).read_dir_with_obs(
        caller.data().ev(),
        want_obs,
        Some(MAX_CBOR_BYTES),
        target.beneath.as_ref(),
    );
    match listing {
        Ok(Some((entries, obs))) => {
            caller.data_mut().record_opt(obs, want_obs);
            let coded: Vec<(Vec<u8>, u8)> = entries
                .into_iter()
                .map(|(name, ft)| (name, file_type_to_code(ft)))
                .collect();
            let Ok(cbor) = cbor::encode_dir_listing(&coded) else {
                caller.data_mut().mark_impure();
                caller.data_mut().transfer_buf.clear();
                return Ok(i64::from(NIX_ERR_LIMIT_EXCEEDED));
            };
            deliver_transfer(caller, cbor, buf_ptr, buf_len)
        }
        // stopped before the whole listing, so no observation holds it
        Ok(None) => {
            caller.data_mut().mark_untraced();
            caller.data_mut().transfer_buf.clear();
            Ok(i64::from(NIX_ERR_LIMIT_EXCEEDED))
        }
        Err((_verb, e)) => {
            caller.data_mut().transfer_buf.clear();
            let code = map_dir_io_err(&e);
            record_failure(caller, &target, want_obs, code, Kind::Directory);
            Ok(i64::from(code))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::env::Env;
    use crate::sys::path_to_internal;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// An engine keeps the disk cache it was built with, so a session that
    /// turns read-only after compiles on another engine.
    #[test]
    fn a_session_turned_read_only_compiles_without_the_disk_cache() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::with_env(Env::isolated());
        session.set_cache_dir(dir.path().to_str().unwrap());
        let _entered = session.enter();
        let runtime = WasmRuntime::default();
        let (writable, _) = runtime.engine_and_linker(&session, Pos::NONE).unwrap();
        assert!(dir.path().join("wasmtime").is_dir());
        session.set_cache_read_only();
        let (read_only, _) = runtime.engine_and_linker(&session, Pos::NONE).unwrap();
        assert!(!Engine::same(writable, read_only));
        let (on_demand, _) = runtime.on_demand_engine(&session, Pos::NONE).unwrap();
        assert!(Engine::same(read_only, on_demand));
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
        assert_eq!(canon_obs(at("link"), &at("a")), Some(canon));
        // the walk followed the link to `b` before it moved to `a`
        assert_eq!(canon_obs(at("link"), &at("b")), None);
        assert!(canon_obs(at("a"), &at("a")).is_some());

        // a link to nothing keeps no target, so it cannot be held to one
        symlink("gone", dir.path().join("dangling")).unwrap();
        assert_eq!(canon_obs(at("dangling"), &at("gone")), None);
        let missing = Obs::Canon {
            path: at("gone"),
            target: None,
        };
        assert_eq!(canon_obs(at("gone"), &at("gone")), Some(missing));
    }
}
