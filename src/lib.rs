/// One line to this thread's session log, in place of `eprintln!`: a
/// library writes to no descriptor of its own (docs/reference/library.md).
#[macro_export]
macro_rules! errln {
    ($($t:tt)*) => {
        $crate::session::Session::current().log.errln(&format!($($t)*))
    };
}

pub mod api;
pub mod argv;
pub mod build;
pub mod builtins;
pub mod bytescan;
pub mod cachefs;
pub mod cli;
pub mod compile;
pub mod config;
pub mod devenv;
pub mod display;
pub mod env;
pub mod error;
pub mod eval;
pub mod events;
pub mod fetch;
pub(crate) mod flake;
pub mod ignored;
pub mod jobs;
mod json_string;
pub mod lint;
pub mod log;
pub mod nixbin;
pub mod parallel;
pub mod print;
pub mod profile;
pub mod progress;
pub mod project;
#[cfg_attr(target_os = "wasi", path = "proto_none.rs")]
pub mod proto;
pub mod provenance;
pub mod remote;
pub mod runtime;
pub mod session;
pub mod settings;
pub mod sink;
pub mod source;
pub mod stdout;
pub mod store;
pub mod syntax;
pub mod sys;
pub mod trace;
pub mod treestore;
