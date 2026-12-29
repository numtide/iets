//! POSIX extended regular expressions, as `std::regex` of libstdc++ understands them. On macOS, Nix has libc++, and `system.rs` calls
//! that.

#[cfg(not(target_os = "macos"))]
mod parse;
#[cfg(not(target_os = "macos"))]
mod program;
#[cfg(not(target_os = "macos"))]
mod run;
#[cfg(target_os = "macos")]
mod system;

use std::rc::Rc;

use crate::maps::HashMap;
use crate::word::Sym;
#[cfg(not(target_os = "macos"))]
pub use run::Matcher;
#[cfg(target_os = "macos")]
pub use system::{Error, Matcher, Regex};

/// The fields of `Vm` for this module: each expression is compiled once.
#[derive(Default)]
pub struct Regexes {
    known: HashMap<Sym, Result<Rc<Regex>, Error>>,
    pub matcher: Matcher,
}

impl Regexes {
    /// `text` is the text of the symbol.
    pub fn get(&mut self, symbol: Sym, text: &[u8]) -> Result<Rc<Regex>, Error> {
        self.known.entry(symbol).or_insert_with(|| Regex::new(text).map(Rc::new)).clone()
    }
}

#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Invalid,
    /// It has more states than libstdc++ allows.
    TooLarge,
}

#[cfg(not(target_os = "macos"))]
pub struct Regex {
    program: program::Program,
}

#[cfg(not(target_os = "macos"))]
impl Regex {
    pub fn new(text: &[u8]) -> Result<Regex, Error> {
        Ok(Regex { program: program::compile(text)? })
    }

    pub fn groups(&self) -> usize {
        self.program.groups
    }

    /// The matcher asks itself.
    pub fn time_for(&self, _size: usize) -> usize {
        0
    }
}
