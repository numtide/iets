//! The evaluator and everything else below the command line.

/// One line to this thread's session log, in place of `eprintln!`: a
/// library writes to no descriptor of its own (docs/reference/library.md).
#[macro_export]
macro_rules! errln {
    ($($t:tt)*) => {
        $crate::session::Session::current().log.errln(&format!($($t)*))
    };
}

pub use iets_syntax as syntax;
pub use iets_sys as sys;
pub use iets_sys::{bytescan, events, json_string};

pub mod api;
pub mod argv;
pub mod build;
pub mod builtins;
pub mod cachefs;
pub mod compile;
pub mod config;
pub mod display;
pub mod env;
pub mod error;
pub mod eval;
pub mod fetch;
pub mod flake;
pub mod git;
pub mod ignored;
pub mod jobs;
pub mod lint;
pub mod log;
pub mod nixbin;
pub mod parallel;
pub mod print;
pub mod profile;
pub mod progress;
pub mod project;
pub mod provenance;
pub mod remote;
#[cfg(not(target_os = "wasi"))]
mod rpc;
pub mod runtime;
pub mod session;
pub mod settings;
pub mod sink;
pub mod source;
pub mod stdout;
pub mod store;
pub mod trace;
pub mod treestore;
