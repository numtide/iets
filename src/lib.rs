//! The command line, over the layers of `iets-core`, which keep their names here.

pub use iets_core::{
    api, argv, build, builtins, bytescan, cachefs, compile, config, display, env, errln, error,
    eval, events, fetch, flake, ignored, jobs, json_string, lint, log, nixbin, parallel, print,
    profile, progress, project, provenance, remote, runtime, session, settings, sink, source,
    stdout, store, syntax, sys, trace, treestore,
};

pub mod cli;
pub mod devenv;
