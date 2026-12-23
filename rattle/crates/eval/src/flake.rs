//! Flakes with a lock file, without the network.
//!
//! NOT DONE (team F).

use crate::vm::Vm;
use crate::word::{ERR, Word};

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Flakes {}

impl Vm {
    pub fn get_flake(&mut self, _dir: &[u8]) -> Word {
        self.unsupported("flakes");
        ERR
    }
}
