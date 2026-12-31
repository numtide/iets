//! `json` with `EC_JSON_META`: the attributes `meta` of a package as Nix gives them to a program, in one question.
//!
//! Each error, and each value that only the host can judge, ends the question with `EC_NOT_MINE`. Then the host asks for one
//! attribute after the other, as without this, so the message and the traces are those of Nix. What this evaluated is ready then.

use super::Vm;
use crate::error::Failed;
use crate::escape::{write_integer, write_json_string};
use crate::json::float_text;
use crate::sym;
use crate::word::*;

impl Vm {
    /// `PackageInfo::queryMetaJSON`. False if only the host can do it.
    pub(super) fn write_meta(&mut self, meta: Word, out: &mut Vec<u8>) -> Result<bool, Failed> {
        let meta = self.forced(meta)?;
        if !self.is_set(meta) {
            return Ok(false);
        }
        let shape = self.shape_of(meta);
        for k in 0..self.set_size(meta) {
            let (name, cell) = self.nth_by_name(meta, shape, k);
            match self.is_for_meta(cell)? {
                None => return Ok(false),
                Some(false) => continue,
                Some(true) => {}
            }
            out.push(if out.is_empty() { b'{' } else { b',' });
            if !self.write_name(name, out) || !self.write_checked(cell, out)? {
                return Ok(false);
            }
        }
        out.extend_from_slice(if out.is_empty() { b"null" } else { b"}" });
        Ok(true)
    }

    /// `PackageInfo::checkMeta`. If the answer is yes, all parts are evaluated.
    fn is_for_meta(&mut self, cell: Word) -> Result<Option<bool>, Failed> {
        self.nested(|vm| {
            let v = vm.forced(cell)?;
            if vm.heap.is_list(v) {
                for i in 0..vm.length(v) {
                    let part = vm.is_for_meta(vm.heap.item(v, i))?;
                    if part != Some(true) {
                        return Ok(part);
                    }
                }
                return Ok(Some(true));
            }
            if vm.is_set(v) {
                if vm.get_known(v, sym::OUT_PATH).is_some() {
                    return Ok(Some(false));
                }
                let shape = vm.shape_of(v);
                let slots = 0..vm.set_size(v);
                // The order decides which error comes first, and what is not evaluated after a `false`.
                let is_open = slots.clone().any(|slot| {
                    let cell = vm.slot(v, slot);
                    vm.heap.settled(cell).is_none()
                });
                if is_open && !vm.knows_order() {
                    return Ok(None);
                }
                for slot in if is_open { vm.slot_order(shape) } else { slots.collect() } {
                    let cell = vm.slot(v, slot);
                    let part = vm.is_for_meta(cell)?;
                    if part != Some(true) {
                        return Ok(part);
                    }
                }
                return Ok(Some(true));
            }
            let is_number = vm.heap.as_int(v).is_some() || vm.heap.as_float(v).is_some();
            Ok(Some(is_number || matches!(v, TRUE | FALSE) || vm.heap.is_string(v)))
        })
    }

    /// A value for which `is_for_meta` says yes. False if a text is not UTF-8, or for a call of `__toString`.
    fn write_checked(&mut self, cell: Word, out: &mut Vec<u8>) -> Result<bool, Failed> {
        let Some(v) = self.heap.settled(cell) else { return Ok(false) };
        if let Some((text, _)) = self.heap.str(&self.syms, v) {
            return Ok(write_text(text, out));
        }
        if self.heap.is_list(v) {
            out.push(b'[');
            for i in 0..self.length(v) {
                if i > 0 {
                    out.push(b',');
                }
                let item = self.heap.item(v, i);
                if !self.recursive(|vm| vm.write_checked(item, out))? {
                    return Ok(false);
                }
            }
            out.push(b']');
            return Ok(true);
        }
        if self.is_set(v) {
            if self.get_known(v, sym::TO_STRING).is_some() {
                return Ok(false);
            }
            let shape = self.shape_of(v);
            out.push(b'{');
            for k in 0..self.set_size(v) {
                let (name, cell) = self.nth_by_name(v, shape, k);
                if k > 0 {
                    out.push(b',');
                }
                if !self.write_name(name, out) || !self.recursive(|vm| vm.write_checked(cell, out))? {
                    return Ok(false);
                }
            }
            out.push(b'}');
            return Ok(true);
        }
        match (self.heap.as_int(v), self.heap.as_float(v)) {
            (Some(i), _) => write_integer(i, out),
            (_, Some(f)) => out.extend_from_slice(float_text(f).as_bytes()),
            _ => out.extend_from_slice(if v == TRUE { b"true" } else { b"false" }),
        }
        Ok(true)
    }

    fn write_name(&self, name: Sym, out: &mut Vec<u8>) -> bool {
        let is_good = write_text(self.syms.text(name), out);
        out.push(b':');
        is_good
    }
}

/// False if it is not UTF-8.
fn write_text(text: &[u8], out: &mut Vec<u8>) -> bool {
    write_json_string(text, out) || std::str::from_utf8(text).is_ok()
}
