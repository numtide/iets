//! The checks of a whole file that Nix makes at its import: grammar, double names, free names.
//!
//! NOT DONE (team B). `check` accepts everything, and only `CheckMode::Off` works. The parser and the generator report
//! the errors that they meet, so an error in a value that nobody uses stays unknown.

use crate::error::Failed;
use crate::parse::SyntaxError;
use crate::sym::Syms;
use crate::vm::Vm;
use crate::word::{FileId, Sym};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CheckMode {
    /// For measurements only.
    Off,
    /// On helper threads, while the evaluation runs.
    Helpers,
    /// At the import, on the thread of the evaluator. The symbols get their numbers in the order of the parser of Nix.
    All,
}

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Checks {}

impl Checks {
    /// Whether `skip_value` gives a wrong end in this file, so no value of it may be late.
    pub fn is_exact(&self, _f: FileId) -> bool {
        false
    }
}

/// `extra` has the names of `scopedImport`. It interns names in the order of the parser of Nix.
pub fn check(_t: &[u8], _y: &mut Syms, _extra: &[Sym]) -> Result<(), SyntaxError> {
    Ok(())
}

impl Vm {
    /// Checks a file that is about to be compiled, or gives it to a helper.
    pub fn check_file(&mut self, _f: FileId, _extra: &[Sym]) -> Result<(), Failed> {
        match self.options.check {
            CheckMode::Off => Ok(()),
            CheckMode::Helpers => Err(self.unsupported("--check helpers")),
            CheckMode::All => Err(self.unsupported("--check all")),
        }
    }

    /// Waits for all helpers. The caller must do this before it prints or writes anything. An error of a check wins over an
    /// error of the evaluation.
    pub fn finish_checks(&mut self) -> Result<(), Failed> {
        Ok(())
    }
}
