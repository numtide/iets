//! The program of `build.sh test`. It runs the test whose id is its argument, and `run_tests.sh` reads its exit status.
//!
//! Adapted from rusty-rattle's tools/harness: MIT, Copyright (c) 2026 T3 Tools Inc., ../LICENSE.rusty-rattle.

/// The exit status after a test returned. It isn't 0, so a test that ends the process early doesn't pass.
const PASSED: u8 = 50;
const RETURNED_AN_ERROR: u8 = 51;
const NO_SUCH_TEST: u8 = 52;

/// Calls a macro with the id and the path of each test.
macro_rules! with_tests {
    ($callback:ident) => { builtin # with_tests };
}

macro_rules! run_requested {
    ($($id:literal => $test:path,)*) => {
        match requested() {
            $(Some($id) => $test().status(),)*
            _ => NO_SUCH_TEST,
        }
    };
}

fn requested() -> Option<u64> {
    u64::from_str_radix(&std::env::args().nth(1)?, 16).ok()
}

trait Outcome {
    fn status(self) -> u8;
}

impl Outcome for () {
    fn status(self) -> u8 {
        PASSED
    }
}

/// The compiler turns the `Result` of a test into the exit status of a `main`.
impl Outcome for u8 {
    fn status(self) -> u8 {
        if self == 0 { PASSED } else { RETURNED_AN_ERROR }
    }
}

fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(with_tests!(run_requested))
}
