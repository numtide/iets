//! Deterministic WebAssembly execution for `builtins.wasm` via Wasmtime.

use std::collections::VecDeque;
use std::hash::Hash;
use std::ops::Range;
use std::ptr::NonNull;
use std::sync::{OnceLock, RwLock};

use smallvec::SmallVec;
use wasmtime::{
    Cache, CacheConfig, Caller, Config, Engine, Instance, InstanceAllocationStrategy, InstancePre,
    Linker, Memory, Module, PoolConcurrencyLimitError, PoolingAllocationConfig, Store, StoreLimits,
    StoreLimitsBuilder, Trap, TypedFunc, WasmParams, WasmResults,
};

use crate::builtins::core::say;
use crate::builtins::paths;
use crate::builtins::store_hooks::DiskFile;
use crate::cachefs;
use crate::compile::canon_path;
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::parallel;
use crate::print::lexicographic_order;
use crate::runtime::{Attr, AttrsObj, Value, ValueType, Word};
use crate::session::Session;
use crate::syntax::symbol::FxHashMap;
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

/// Bounded FIFO cache that evicts one entry at a time instead of flushing all entries.
struct FifoCache<K, V> {
    cap: usize,
    map: FxHashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Eq + Hash + Clone, V> FifoCache<K, V> {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            map: FxHashMap::default(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    fn insert(&mut self, key: K, value: V) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = value;
            return;
        }
        while self.map.len() >= self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }
}

/// A compiled, linked module; cloning it shares the compiled code. No copy
/// of its source stays with it: the rare call that finds the pool full reads
/// the source again (`ModuleSource`) and checks it against `hash`.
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

    if session.settings().cache {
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
            })
        }
        Value::Attrs(attrs) => {
            let s_path = ev.s.path;
            let s_wat = ev.sym(b"wat");
            let s_function = ev.sym(b"function");
            for attr in attrs.iter() {
                if attr.sym != s_path && attr.sym != s_wat && attr.sym != s_function {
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

pub fn wasm_builtin(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let call = load_call_spec(ev, args[0], pos)?;
    // forced outside `run_pinned`, so evaluating the result can park and fan out
    execute(ev, &call, args[1], pos)
        .and_then(|w| ev.force(w))
        .map_err(|mut e| {
            if e.kind != ErrorKind::Cancelled {
                e.add_trace(pos, "while executing a Wasm module");
            }
            e
        })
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
    memory: Option<Memory>,
    alloc_fn: Option<TypedFunc<(i32, i32), i32>>,
    host_error: Option<Box<Error>>,
    /// The entries of the last attrset `copy_attrset` or `copy_attrname`
    /// indexed, in bytewise name order.
    attr_order: Option<(ValueId, Vec<&'static Attr>)>,
    /// Bytes charged against `MAX_WASM_HOST_BYTES`.
    host_bytes: usize,
    limits: StoreLimits,
}

impl HostState {
    fn new(ev: NonNull<Evaluator>, pos: Pos, module_name: String) -> Self {
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_WASM_MEMORY_BYTES)
            .table_elements(MAX_WASM_TABLE_ELEMENTS)
            .memories(MAX_WASM_MEMORIES)
            .tables(MAX_WASM_TABLES)
            .trap_on_grow_failure(true)
            .build();
        Self {
            ev,
            pos,
            module_name,
            function_name: None,
            values: vec![Word::EMPTY],
            memory: None,
            alloc_fn: None,
            host_error: None,
            attr_order: None,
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

    fn add_value(&mut self, w: Word) -> EvalResult<ValueId> {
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
        Ok(id)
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
) -> EvalResult<Store<HostState>> {
    let mut store = Store::new(engine, HostState::new(ev, pos, module_name.to_string()));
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

/// Runs `function_name` on `arg` and returns its result unforced. The
/// `Store`, and with it every pointer to `ev`, is gone when this returns.
fn execute(ev: &mut Evaluator, call: &LoadedCall, arg: Word, pos: Pos) -> EvalResult<Word> {
    let (compiled, module_name, function_name) = (&call.compiled, &call.name, &call.function);
    parallel::run_pinned(ev, |ev| {
        let session = ev.session().clone();
        let engine = compiled.pre.module().engine();
        let mut store = new_store(engine, NonNull::from(&mut *ev), pos, module_name)?;
        let mut instantiated = compiled.pre.instantiate(&mut store);
        // allocation fails before any guest code runs, so this is a clean retry
        if matches!(&instantiated, Err(e) if e.is::<PoolConcurrencyLimitError>()) {
            // the store's pointer to `ev` goes before the source is read again,
            // and the new store takes one made after that use of `ev`
            drop(store);
            let pre = session
                .wasm
                .on_demand_module(ev, compiled, call.source, module_name, pos)?;
            store = new_store(
                pre.module().engine(),
                NonNull::from(&mut *ev),
                pos,
                module_name,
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

        let arg_id = store.data_mut().add_value(arg)?;
        store.data_mut().function_name = Some(function_name.to_string());

        let ret_raw = entry.call(&mut store, arg_id.cast_signed()).map_err(|e| {
            take_host_or_trap(
                store.data_mut(),
                e,
                format!("Wasm trap in function '{function_name}' of module '{module_name}'"),
            )
        })?;

        store.data().get_value(ret_raw.cast_unsigned())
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

/// The values of the `count` `ValueId`s at `ptr`.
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
        .map(|chunk| state.get_value(u32::from_le_bytes(*chunk)))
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
    Ok(match forced.value_type() {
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
    caller
        .data_mut()
        .ev_mut()
        .force_int(w, pos, "while evaluating a value from Wasm")
}

fn host_make_float(caller: &mut Caller<'_, HostState>, x: f64) -> EvalResult<ValueId> {
    let x = if x.is_nan() { f64::NAN } else { x };
    let w = caller.data_mut().ev_mut().mk_float(x);
    caller.data_mut().add_value(w)
}

fn host_get_float(caller: &mut Caller<'_, HostState>, id: ValueId) -> EvalResult<f64> {
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let x = caller
        .data_mut()
        .ev_mut()
        .force_float(w, pos, "while evaluating a value from Wasm")?;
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
    let s =
        caller
            .data_mut()
            .ev_mut()
            .force_string(w, pos, "while evaluating a value from Wasm")?;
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
    copy_into_guest(caller, p.path, ptr, max_len, "path")
}

fn host_make_bool(caller: &mut Caller<'_, HostState>, b: i32) -> EvalResult<ValueId> {
    caller.data_mut().add_value(Word::from_bool(b != 0))
}

fn host_get_bool(caller: &mut Caller<'_, HostState>, id: ValueId) -> EvalResult<i32> {
    let w = caller.data().get_value(id)?;
    let pos = caller.data().pos;
    let b = caller
        .data_mut()
        .ev_mut()
        .force_bool(w, pos, "while evaluating a value from Wasm")?;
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
    if count <= max_len {
        let mem = guest_memory(caller)?;
        let (data, state) = mem.data_and_store_mut(&mut *caller);
        let range = guest_array(data.len(), ptr, count, 4, pos)?;
        let dst = &mut data[range];
        for (slot, cell) in dst.as_chunks_mut::<4>().0.iter_mut().zip(list.cells()) {
            let val_id = state.add_value(cell.get())?;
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
            let val_id = state.add_value(attr.cell.get())?;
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
        let val_id = state.add_value(attr.cell.get())?;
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
        let Some(sym) = state.ev_mut().interner.get(name) else {
            return Ok(0);
        };
        match attrs.get(sym) {
            Some(attr) => state.add_value(attr.cell.get()),
            None => Ok(0),
        }
    })
}

fn host_call_function(
    caller: &mut Caller<'_, HostState>,
    fun_id: ValueId,
    ptr: u32,
    len: u32,
) -> EvalResult<ValueId> {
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

/// The bytes of the file `path_id` names, read like `builtins.readFile`.
fn read_guest_file(caller: &mut Caller<'_, HostState>, path_id: ValueId) -> EvalResult<Vec<u8>> {
    let pos = caller.data().pos;
    let path_w = caller.data().get_value(path_id)?;
    let ev = caller.data_mut().ev_mut();
    let (at, shown, _) = paths::realise_file(ev, path_w, pos)?;
    paths::read_file_bytes(ev, &at, &shown, pos)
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
    let total = guest_len(&bytes, "file", caller.data().pos)?;
    let ptr = alloc_in_guest(caller, total, 1)?;
    let dst = guest_slice_mut(caller, ptr, bytes.len())?;
    dst.copy_from_slice(&bytes);
    Ok(pack_ptr_len(ptr, total))
}
