//! The exports of the library for a host. `eval_core.h` is the interface.

use std::sync::mpsc::channel;
use std::thread::Builder;

use native::host::{self, HOST, Ref, Text};
use nixeval::check::CheckMode;
use nixeval::par::Settings;
use nixeval::store::Reference;
use nixeval::vm::Options;

const STACK: usize = 1 << 30;

/// `ec_builtin`
#[repr(C)]
pub struct HostBuiltin {
    name: Text,
    arity: u32,
    is_internal: u32,
    is_global: u32,
    is_external: u32,
    value: Ref,
}

/// `ec_options`
#[repr(C)]
pub struct HostOptions {
    version: u32,
    size: u32,
    flags: u32,
    threads: u32,
    max_call_depth: u32,
    lints: [u32; 3],
    now: i64,
    max_bytes: u64,
    store_folder: Text,
    home: Text,
    feature_count: usize,
    features: *const Text,
    builtin_count: usize,
    builtins: *const HostBuiltin,
}

fn options(from: &HostOptions) -> (Options, Vec<(String, u64)>) {
    let text = |text: Text| String::from_utf8_lossy(unsafe { text.bytes() }).into_owned();
    let features = unsafe { std::slice::from_raw_parts(from.features, from.feature_count) };
    let builtins = unsafe { std::slice::from_raw_parts(from.builtins, from.builtin_count) };
    let constants = builtins.iter().filter(|builtin| builtin.arity == 0 && builtin.value.side == HOST);
    let threads = if from.threads == 0 { 4 } else { from.threads };
    let threads = if from.flags & 1 << 6 != 0 { 1 } else { threads };
    let options = Options {
        check: if threads == 1 { CheckMode::All } else { CheckMode::Helpers },
        pure: from.flags & 1 != 0,
        read_only: from.flags & 2 != 0,
        show_trace: from.flags & 4 != 0,
        trace_verbose: from.flags & 8 != 0,
        abort_on_warn: from.flags & 16 != 0,
        max_call_depth: from.max_call_depth,
        features: features.iter().map(|feature| text(*feature)).collect(),
        store: Reference::Dummy,
        store_dir: unsafe { from.store_folder.bytes() }.to_vec(),
        // One thread with the code for many: this code looks for `stop`.
        threads: Settings { most: threads.max(2), ..Settings::with_threads(threads) },
        ..Options::default()
    };
    (options, constants.map(|builtin| (text(builtin.name), builtin.value.id)).collect())
}

/// Starts the thread of the evaluator. The result is 0 or a number of an error.
#[unsafe(no_mangle)]
pub extern "C" fn nixeval_serve(from: &HostOptions) -> i32 {
    if nixeval::sys::has_address_limit() {
        return 12;
    }
    std::panic::set_hook(Box::new(|info| host::end(&format!("{info}"))));
    host::set(from.flags & 2 == 0);
    let (options, constants) = options(from);
    let (tell, told) = channel();
    let body = move || {
        native::fault::use_signal_stack();
        nixeval::host::serve(options, constants, |started| {
            let _ = tell.send(started.map_or_else(|error| error.raw_os_error().unwrap_or(5), |()| 0));
        });
    };
    match Builder::new().stack_size(STACK).spawn(body) {
        Ok(_) => told.recv().unwrap_or(5),
        Err(error) => error.raw_os_error().unwrap_or(11),
    }
}
