//! The start of the evaluator for a host. `eval_core.h` is the interface.

use std::thread::Builder;

use native::host;
use native::host::layout::{self, flag};
use nixeval::builtins::messages::{self, Level};
use nixeval::check::CheckMode;
use nixeval::host::HostBuiltin;
use nixeval::par::Settings;
use nixeval::store::Reference;
use nixeval::vm::{Lint, Options};

const STACK: usize = 1 << 30;

/// Starts the thread of the evaluator. The result is 0 or the number of an error of the system. See `native/desk.c`.
#[unsafe(no_mangle)]
pub extern "C" fn nixeval_serve(from: &layout::Options) -> i32 {
    std::panic::set_hook(Box::new(|info| host::end(&info.to_string())));
    let is_shown = from.flags & flag::WARNINGS_ARE_SHOWN != 0;
    messages::set_level(if is_shown { Level::Info } else { Level::Error });
    let options = options(from);
    let [_, home] = from.folders();
    let body = move || {
        native::fault::use_signal_stack();
        nixeval::host::serve(options, home);
    };
    match Builder::new().stack_size(STACK).spawn(body) {
        Ok(_) => 0,
        Err(error) => error.raw_os_error().unwrap_or(11),
    }
}

fn options(from: &layout::Options) -> Options {
    let has = |flag: u32| from.flags & flag != 0;
    let [urls, short_paths, absolute_paths] = from.lints.map(lint);
    let threads = threads(from);
    let [store_dir, _] = from.folders();
    Options {
        check: if threads.most == 1 { CheckMode::All } else { CheckMode::Import },
        pure: has(flag::PURE),
        read_only: has(flag::READ_ONLY),
        trace_verbose: has(flag::TRACE_VERBOSE),
        show_trace: has(flag::SHOW_TRACE),
        abort_on_warn: has(flag::ABORT_ON_WARN),
        max_call_depth: from.max_call_depth,
        lint_urls: urls,
        lint_short_paths: short_paths,
        lint_absolute_paths: absolute_paths,
        features: from.features(),
        store_dir,
        store: Reference::Dummy,
        threads,
        builtins: Some(from.builtins().iter().map(builtin).collect()),
        ..Options::default()
    }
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
