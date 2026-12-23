//! The program: `nix-instantiate --eval` of Nix 2.36.0.

mod cli;

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::process::ExitCode;

use nixeval::sys::room_for;

/// The evaluator uses native recursion, up to 10,000 levels.
const STACK: usize = 1 << 30;

fn main() -> ExitCode {
    native::fault::catch(1);
    let arguments = std::env::args_os().map(OsString::into_vec).collect();
    let status = native::stack::with_stack(room_for(STACK), move || cli::run(arguments));
    std::process::exit(status)
}
