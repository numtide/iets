//! The start of the evaluator for a host. `eval_core.h` is the interface, and `native::host` has the functions of `ec_core`.

use std::thread::{Builder, JoinHandle};

use native::host;
use native::host::layout::{self, flag};
use native::host::processor;
use nixeval::builtins::messages::{self, Level};
use nixeval::check::CheckMode;
use nixeval::host::HostBuiltin;
use nixeval::par::Settings;
use nixeval::settings::unknown_feature;
use nixeval::store::Reference;
use nixeval::vm::{Lint, Options};

/// A system with 1 GB of memory refuses the first one. The end of a smaller one is the end of the evaluator, and not of the host.
const STACKS: [usize; 2] = [1 << 30, 1 << 28];

mod memory;
#[global_allocator]
static HEAP: memory::Memory = memory::Memory;

/// # Safety
/// As `eval_core.h` says: `host` and what `options` points to stay until `end`, and `why` has `room` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn eval_core_open(
    host: *const layout::Host,
    options: *const layout::Options,
    why: *mut u8,
    room: usize,
) -> *const layout::Core {
    // Nothing else can be in this function: the compiler uses the new instructions in each one.
    if !processor::is_new_enough() {
        return unsafe { refuse(processor::TOO_OLD, why, room) };
    }
    unsafe { open(host, options, why, room) }
}

#[inline(never)]
unsafe fn open(
    host: *const layout::Host,
    options: *const layout::Options,
    why: *mut u8,
    room: usize,
) -> *const layout::Core {
    match host::open(unsafe { &*host }, unsafe { &*options }, start) {
        Ok(core) => core,
        Err(reason) => unsafe { refuse(&reason, why, room) },
    }
}

/// Runs on an old processor, too. `tests/host/run.sh` proves it.
#[inline(never)]
unsafe fn refuse(reason: &str, why: *mut u8, room: usize) -> *const layout::Core {
    if let Some(most) = room.checked_sub(1) {
        let size = reason.len().min(most);
        unsafe {
            std::ptr::copy_nonoverlapping(reason.as_ptr(), why, size);
            why.add(size).write(0);
        }
    }
    std::ptr::null()
}

/// Starts the thread of the evaluator.
fn start(from: &layout::Options) -> Result<JoinHandle<()>, String> {
    if let Some(feature) = unknown_feature(&from.features()) {
        return Err(format!("the experimental feature '{feature}' is not known"));
    }
    std::panic::set_hook(Box::new(|info| host::end_by_fault(&info.to_string())));
    let is_shown = from.flags & flag::WARNINGS_ARE_SHOWN != 0;
    messages::set_level(if is_shown { Level::Info } else { Level::Error });
    if from.max_bytes != 0 {
        nixeval::sys::limit_memory(from.max_bytes as usize);
    }
    let options = options(from);
    let [_, home] = from.folders();
    let start = |stack| {
        let (options, home) = (options.clone(), home.clone());
        Builder::new().stack_size(stack).spawn(move || {
            native::fault::use_signal_stack();
            nixeval::host::serve(options, home);
        })
    };
    start(STACKS[0]).or_else(|_| start(STACKS[1])).map_err(|error| error.to_string())
}

fn options(from: &layout::Options) -> Options {
    let has = |flag: u32| from.flags & flag != 0;
    let [store_dir, _] = from.folders();
    Options {
        check: CheckMode::Import,
        pure: has(flag::PURE),
        read_only: has(flag::READ_ONLY),
        trace_verbose: has(flag::TRACE_VERBOSE),
        show_trace: has(flag::SHOW_TRACE),
        abort_on_warn: has(flag::ABORT_ON_WARN),
        max_call_depth: from.max_call_depth,
        lint_urls: lint(from.lint_urls),
        lint_short_paths: lint(from.lint_short_paths),
        lint_absolute_paths: lint(from.lint_absolute_paths),
        features: from.features(),
        store_dir,
        store: Reference::Dummy,
        threads: match stress() {
            0 => threads(from),
            _ => Settings { start: 0, batch: 1, ..threads(from) },
        },
        builtins: Some(from.builtins().iter().map(builtin).collect()),
        // The host has numbers of values, so there is no way back to an older heap.
        heap_step: usize::MAX,
        collect_stress: stress(),
        ..Options::default()
    }
}

/// For tests: a collection at each `N`th place where one is possible, and helpers from the first cell on.
fn stress() -> u32 {
    std::env::var("_NIX_EVAL_CORE_STRESS").ok().and_then(|count| count.parse().ok()).unwrap_or(0)
}

fn threads(from: &layout::Options) -> Settings {
    let has_order = from.flags & flag::IN_ORDER != 0 || nixeval::sys::has_address_limit();
    match from.threads {
        _ if has_order => Settings::with_threads(1),
        0 => Settings::for_processors(std::thread::available_parallelism().map_or(1, |count| count.get())),
        count => Settings::with_threads(count),
    }
}

fn lint(number: u32) -> Lint {
    match number {
        0 => Lint::Ignore,
        1 => Lint::Warn,
        _ => Lint::Fatal,
    }
}

fn builtin(from: &layout::Builtin) -> HostBuiltin {
    HostBuiltin {
        name: from.name(),
        arity: from.arity,
        is_internal: from.is_internal != 0,
        is_global: from.is_global != 0,
        is_external: from.is_external != 0,
        value: from.value,
    }
}
