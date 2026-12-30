//! What each evaluation of this program did, for the tests: lines in a file. `../../../../docs/testing.md` has their meaning.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use nixeval::ahead::{self, pace};
use nixeval::sys;
use nixeval::vm::Vm;

const COUNTS: &[u8] = b"NIXEVAL_COUNTS";
/// Measures `longest-work`, which makes the helpers slower.
const PACE: &[u8] = b"NIXEVAL_PACE";
/// A file for all names in the order of Nix. This takes the time of a parse of all files.
const NAMES: &[u8] = b"NIXEVAL_NAMES";

pub fn start() {
    if sys::env(PACE).is_some() {
        pace::measure();
    }
}

/// Adds lines in one step, because several programs can write to one file.
pub fn note(lines: &str) {
    if let Some(path) = sys::env(COUNTS)
        && let Ok(mut file) = OpenOptions::new().append(true).create(true).open(OsStr::from_bytes(&path))
    {
        let _ = file.write_all(format!("{lines}\n").as_bytes());
    }
}

/// At the end of an evaluation.
pub fn note_work(vm: &mut Vm) {
    if let Some(path) = sys::env(NAMES) {
        let _ = std::fs::write(OsStr::from_bytes(&path), vm.names_of_nix());
    }
    let (spans, effects) = vm.effects_of_helpers();
    let team = &vm.par.team;
    let copies = native::copy::count();
    note(&format!(
        "threads {}\ntasks {}\ncopies {copies}\ncollections {}\nreturns {}\nlost {}\nasked {}\nlongest-work {}\nunasked {}\nspans {spans}\neffects {effects}",
        team.width(),
        team.taken(),
        vm.collections(),
        vm.returns(),
        team.lost(),
        vm.par.asked,
        pace::longest(),
        ahead::unasked(),
    ));
}
