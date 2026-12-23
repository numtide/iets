//! POSIX extended regular expressions, as `std::regex` of libstdc++ understands them.

mod parse;
mod program;
mod run;

use std::collections::HashMap;
use std::rc::Rc;

use crate::word::Sym;
pub use run::Matcher;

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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Invalid,
    /// It has more states than libstdc++ allows.
    TooLarge,
}

pub struct Regex {
    program: program::Program,
}

impl Regex {
    pub fn new(text: &[u8]) -> Result<Regex, Error> {
        Ok(Regex { program: program::compile(text)? })
    }

    pub fn groups(&self) -> usize {
        self.program.groups
    }
}
