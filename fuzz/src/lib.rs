//! Differential fuzzing of iets against Nix 2.36.0 (docs/how-to/fuzz.md).
//!
//! A check tries the same inputs on each run (`run` in nix/fuzz.nix), which
//! holds only while an input gives libFuzzer the same coverage and compared
//! values each time. So code that a target reaches must not
//!
//! - compare a clock reading: `sys::elapsed` is zero in a fuzzing build;
//! - use a hash table with a random seed (`HashMap::new`): take `FxHashMap`,
//!   `BTreeMap` or a `Vec`;
//! - run in a thread beside the input: the wire target has a child process
//!   for its daemon.

pub mod canon;
pub mod drv;
pub mod drveval;
pub mod eval;
pub mod known;
pub mod nar;
pub mod oracle;
pub mod parse;
pub mod sx;
pub mod wire;

use std::panic::{self, AssertUnwindSafe};
use std::{mem, ptr};

/// One input that the two sides answer differently.
pub struct Divergence {
    /// What differs; one of the target's `KINDS`. A known divergence
    /// matches on it.
    pub kind: &'static str,
    pub nix: String,
    pub iets: String,
    /// Where two trees part, or empty.
    pub at: String,
}

pub enum Verdict {
    Same,
    Expected(String),
    Bug(Divergence),
}

pub trait Target {
    fn check(&mut self, input: &[u8]) -> Verdict;
}

/// The verdict on `d`: expected when an entry of `known` matches.
pub fn classify(known: &[known::Entry], d: Option<Divergence>, input: &[u8]) -> Verdict {
    let Some(d) = d else { return Verdict::Same };
    match known.iter().find(|k| k.matches(&d, input)) {
        Some(k) => Verdict::Expected(k.id.clone()),
        None => Verdict::Bug(d),
    }
}

/// Runs `f`, turning a panic into its message.
pub fn no_panic<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    panic::catch_unwind(AssertUnwindSafe(f)).map_err(|p| {
        p.downcast_ref::<String>()
            .cloned()
            .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default()
    })
}

/// The target `name`, with its known divergences.
pub fn target(name: &str) -> Result<Box<dyn Target + Send>, String> {
    Ok(match name {
        "parse" => Box::new(parse::Parse::new(known::from_env("parse", parse::KINDS)?)),
        "eval" => Box::new(eval::Eval::new(known::from_env("eval", eval::KINDS)?)),
        "drv-eval" => Box::new(eval::Eval::with(
            known::from_env("drv-eval", eval::KINDS)?,
            drveval::generate,
        )),
        "nar-read" | "nar-gen" | "nar-tree" => {
            let mode = match name {
                "nar-read" => nar::Mode::Read,
                "nar-gen" => nar::Mode::Gen,
                _ => nar::Mode::Tree,
            };
            Box::new(nar::Nar::new(known::from_env("nar", nar::KINDS)?, mode))
        }
        "wire" => Box::new(wire::Wire::new(known::from_env("wire", wire::KINDS)?)),
        "drv-read" | "drv-gen" => {
            let mode = match name {
                "drv-read" => drv::Mode::Read,
                _ => drv::Mode::Gen,
            };
            Box::new(drv::Drv::new(known::from_env("drv", drv::KINDS)?, mode))
        }
        _ => {
            return Err(format!(
                "unknown target `{name}`: parse, eval, drv-eval, nar-read, nar-gen, nar-tree, wire, drv-read or drv-gen"
            ));
        }
    })
}

/// What libFuzzer does with an input: keep it, drop it (a known divergence
/// teaches the fuzzer nothing new), or stop on a bug.
pub fn corpus(name: &str, v: Verdict) -> libfuzzer_sys::Corpus {
    match v {
        Verdict::Same => libfuzzer_sys::Corpus::Keep,
        Verdict::Expected(_) => libfuzzer_sys::Corpus::Reject,
        Verdict::Bug(d) => panic!(
            "{name} divergence ({}{})\n  nix:  {}\n  iets: {}",
            d.kind,
            if d.at.is_empty() {
                String::new()
            } else {
                format!(" at {}", d.at)
            },
            d.nix,
            d.iets
        ),
    }
}

/// Makes the kernel restart a system call that libFuzzer's `-timeout` alarm
/// interrupts. Interrupted, the call fails with `EINTR` at a moment that
/// depends on timing, and the retry is coverage libFuzzer steers by. Call it
/// once libFuzzer has set its handler, at the first input.
pub fn restart_on_alarm() {
    // SAFETY: reads the installed action and sets it again with one more flag.
    unsafe {
        let mut sa: libc::sigaction = mem::zeroed();
        if libc::sigaction(libc::SIGALRM, ptr::null(), &mut sa) == 0
            && sa.sa_sigaction != libc::SIG_DFL
        {
            sa.sa_flags |= libc::SA_RESTART;
            libc::sigaction(libc::SIGALRM, &sa, ptr::null_mut());
        }
    }
}

/// The body of a fuzz target binary.
#[macro_export]
macro_rules! fuzz_main {
    ($name:literal) => {
        static TARGET: std::sync::LazyLock<std::sync::Mutex<Box<dyn $crate::Target + Send>>> =
            std::sync::LazyLock::new(|| {
                $crate::restart_on_alarm();
                std::sync::Mutex::new($crate::target($name).unwrap_or_else(|e| panic!("{e}")))
            });
        libfuzzer_sys::fuzz_target!(
            init: $crate::wire::daemon_if_asked(),
            |input: &[u8]| -> libfuzzer_sys::Corpus {
                $crate::corpus($name, TARGET.lock().unwrap().check(input))
            }
        );
    };
}
