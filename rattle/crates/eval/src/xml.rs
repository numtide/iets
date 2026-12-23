//! `builtins.toXML`
//!
//! NOT DONE (team E): `print_xml` of team G is the writer for `--xml` and for this. When both are in one tree, the body of
//! `xml` is `self.print_xml(v, Xml { strict: true, location: false }, out, c)`, and `recorded_xml` in `builtins/cases.rs`
//! tests it.

use crate::error::Failed;
use crate::vm::Vm;
use crate::word::{CtxId, Word};

impl Vm {
    pub fn xml(&mut self, _v: Word, _out: &mut Vec<u8>, _c: &mut CtxId) -> Result<(), Failed> {
        Err(self.unsupported("XML"))
    }
}
