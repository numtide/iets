use std::collections::BTreeMap;
#[cfg(not(target_os = "wasi"))]
use std::ffi::CStr;
use std::fs;
#[cfg(not(target_os = "wasi"))]
use std::ptr;
use std::time::Duration;

use serde::{Serialize, Serializer};

use super::Evaluator;
use crate::builtins::text;
#[cfg(not(target_os = "wasi"))]
use crate::builtins::wasm::WasmStats;
use crate::compile::ir::Ir;
use crate::runtime::arena::STAT_NAMES;
use crate::settings::StatsFormat;
use crate::syntax::symbol::Sym;
use crate::sys;

#[derive(Serialize)]
struct Stats {
    files: usize,
    thunks: u64,
    calls: u64,
    drvs: u64,
    store_adds: u64,
    arena_bytes: u64,
    arena_mapped: u64,
    rss_kb: u64,
    #[serde(serialize_with = "duration_seconds")]
    compile: Duration,
    ir_size: usize,
    allocations: BTreeMap<&'static str, Allocation>,
    non_arena: NonArena,
    #[cfg(not(target_os = "wasi"))]
    #[serde(skip_serializing_if = "Option::is_none")]
    wasm: Option<WasmStats>,
    mimalloc: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    census: Option<String>,
}

#[derive(Serialize)]
struct Allocation {
    count: u64,
    bytes: u64,
}

#[derive(Serialize)]
struct NonArena {
    line_tables: usize,
    file_paths: usize,
    symbols: usize,
    symbol_name_bytes: usize,
    symbol_map_bytes_estimate: usize,
    import_cache: usize,
    drvs: usize,
    aterm_bytes: usize,
    regex_cache: usize,
}

impl Stats {
    fn collect(ev: &mut Evaluator) -> Self {
        let a = ev.arena_use();
        let c = ev.counts();
        let files = ev.files.len();
        let rss_kb = fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map_or(0, |pages| pages * (sys::vm::page_size() as u64 / 1024));
        let mut allocations = BTreeMap::new();
        for (i, &name) in STAT_NAMES.iter().enumerate() {
            allocations.insert(
                name,
                Allocation {
                    count: a.counts[i],
                    bytes: a.kind_bytes[i],
                },
            );
        }
        let mut line_table = 0usize;
        let mut file_paths = 0usize;
        for i in 0..ev.files.len() {
            let f = &ev.files[i];
            line_table += f.line_starts.capacity() * 4;
            file_paths += f.path.capacity();
        }
        let mut sym_bytes = 0usize;
        for i in 0..ev.interner.len() {
            sym_bytes += ev.interner.name(Sym(i as u32)).len();
        }
        let (drvs, aterm_bytes) = {
            let drvs = ev.drv.drvs.lock();
            let bytes: usize = drvs
                .values()
                .filter_map(|d| d.aterm.as_ref())
                .map(|a| a.len())
                .sum();
            (drvs.len(), bytes)
        };
        Self {
            files,
            thunks: c.thunks,
            calls: c.calls,
            drvs: c.derivations,
            store_adds: c.store_adds,
            arena_bytes: a.bytes,
            arena_mapped: a.mapped,
            rss_kb,
            compile: c.compile,
            ir_size: size_of::<Ir>(),
            allocations,
            non_arena: NonArena {
                line_tables: line_table,
                file_paths,
                symbols: ev.interner.len(),
                symbol_name_bytes: sym_bytes,
                symbol_map_bytes_estimate: ev.interner.len() * 32,
                import_cache: ev.import_cache.len(),
                drvs,
                aterm_bytes,
                regex_cache: text::regex_cache_len(),
            },
            #[cfg(not(target_os = "wasi"))]
            wasm: {
                let w = ev.wasm_stats();
                (w.calls > 0).then_some(w)
            },
            mimalloc: None,
            census: None,
        }
    }

    fn print_plain(&self) {
        errln!(
            "files={} thunks={} calls={} drvs={} store_adds={} arena_bytes={} arena_mapped={} rss_kb={} compile={:?} ir_size={}",
            self.files,
            self.thunks,
            self.calls,
            self.drvs,
            self.store_adds,
            self.arena_bytes,
            self.arena_mapped,
            self.rss_kb,
            self.compile,
            self.ir_size,
        );
        for name in STAT_NAMES {
            let Allocation { count, bytes } = self.allocations[name];
            errln!(
                "{name:>12} count={count:>9} bytes={bytes:>11} ({:.1} MiB)",
                bytes as f64 / (1 << 20) as f64
            );
        }
        let n = &self.non_arena;
        errln!(
            "non-arena: line_tables={} file_paths={} symbols={} (name bytes {}, map entries ~{}) import_cache={} drvs={} (aterm bytes {}) regex_cache={}",
            n.line_tables,
            n.file_paths,
            n.symbols,
            n.symbol_name_bytes,
            n.symbol_map_bytes_estimate,
            n.import_cache,
            n.drvs,
            n.aterm_bytes,
            n.regex_cache,
        );
        #[cfg(not(target_os = "wasi"))]
        if let Some(w) = &self.wasm {
            errln!(
                "wasm: calls={} hits={} (disk={}) misses={} time={:.1}ms",
                w.calls,
                w.cache_hits,
                w.disk_hits,
                w.cache_misses,
                w.exec_ns as f64 / 1_000_000.0
            );
        }
    }
}

impl Evaluator {
    /// `IETS_STATS=1`: allocation and phase counters on stderr. The arena
    /// figures are the run's, summed over every worker's arena; a fiber
    /// running elsewhere right now has not folded its last task yet.
    pub fn print_stats(&mut self) {
        let mut stats = Stats::collect(self);
        let settings = self.session.settings();
        match settings.stats_format {
            StatsFormat::Plain => {
                stats.print_plain();
                // SAFETY: a null argument prints to stderr.
                #[cfg(not(target_os = "wasi"))]
                unsafe {
                    libmimalloc_sys::mi_stats_print(ptr::null_mut())
                };
                if settings.stats >= 2 {
                    self.session.log.err(self.census_report().as_bytes());
                }
            }
            StatsFormat::Json => {
                #[cfg(not(target_os = "wasi"))]
                {
                    stats.mimalloc = mimalloc_stats();
                }
                if settings.stats >= 2 {
                    stats.census = Some(self.census_report());
                }
                // should never fail
                let json = serde_json::to_string(&stats).expect("serializing stats");
                self.session.log.errln(&json);
            }
        }
    }

    fn census_report(&self) -> String {
        #[cfg(feature = "stats2")]
        {
            let mut out = String::new();
            self.arena.stats.census.report(&mut out);
            out
        }
        #[cfg(not(feature = "stats2"))]
        String::from("census: build with --features stats2\n")
    }
}

fn duration_seconds<S: Serializer>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(duration.as_secs_f64())
}

#[cfg(not(target_os = "wasi"))]
fn mimalloc_stats() -> Option<serde_json::Value> {
    // SAFETY: passing null gives us an owned C string which we free later
    unsafe {
        let buf = libmimalloc_sys::mi_stats_get_json(0, ptr::null_mut());
        if buf.is_null() {
            return None;
        }
        let stats = serde_json::from_slice(CStr::from_ptr(buf.cast()).to_bytes()).ok();
        libmimalloc_sys::mi_free(buf.cast());
        stats
    }
}
