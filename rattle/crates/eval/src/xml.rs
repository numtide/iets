//! `toXML` and `--xml`.
//!
//! NOT DONE (team E).

use crate::error::Failed;
use crate::vm::Vm;
use crate::word::{CtxId, Word};

impl Vm {
    pub fn xml(&mut self, _v: Word, _out: &mut Vec<u8>, _c: &mut CtxId) -> Result<(), Failed> {
        Err(self.unsupported("XML"))
    }
}
