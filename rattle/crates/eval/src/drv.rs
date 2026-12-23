//! `derivationStrict`.
//!
//! STAND-IN (team F): it forces and coerces the attributes in the right order, but the paths come from `spath::stand_in` of a
//! simple text of all attributes, and nothing is written. Two evaluations that see the same derivations give the same paths.

use crate::ctx::{Elem, tag};
use crate::error::{Class, Failed, Msg};
use crate::ops::Coerce;
use crate::spath::{check_name, stand_in};
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Drvs {
    /// How many derivations were made, and the bytes of their texts.
    pub count: u64,
    pub bytes: u64,
}

impl Vm {
    /// `attrs` is a value.
    pub fn derivation_strict(&mut self, attrs: Word) -> Word {
        self.make_derivation(attrs).unwrap_or(ERR)
    }

    fn make_derivation(&mut self, attrs: Word) -> Result<Word, Failed> {
        let attrs = self.need_set(attrs)?;
        let name = self.need_attr(attrs, sym::NAME)?;
        let name = self.need_plain_text(name)?;
        if let Err(error) = check_name(&name) {
            let msg = format!("invalid derivation name: {}. Please pass a different 'name'.", error.0);
            return Err(self.failed(Class::Eval, msg));
        }
        let structured = self.flag(attrs, sym::STRUCTURED_ATTRS)?;
        let ignore_nulls = self.flag(attrs, sym::IGNORE_NULLS)?;
        let out = self.syms.intern(b"out");
        let (mut text, mut context, mut outputs) = (Vec::with_capacity(4096), 0, vec![out]);
        let shape = self.shape_of(attrs);
        for k in 0..self.set_size(attrs) {
            let (key, cell) = self.nth_by_name(attrs, shape, k);
            let value = self.forced(cell)?;
            if ignore_nulls && value == NULL {
                continue;
            }
            text.extend_from_slice(b",(\"");
            text.extend_from_slice(self.syms.text(key));
            text.extend_from_slice(b"\",\"");
            if key == sym::OUTPUTS {
                outputs = self.output_names(value)?;
            }
            if key == sym::ARGS {
                let args = self.need_list(value)?;
                for i in 0..self.length(args) {
                    self.coerce(self.heap.item(args, i), Coerce::ENV, &mut text, &mut context)?;
                }
            } else if structured {
                self.json(value, true, &mut text, &mut context)?;
            } else {
                self.coerce(value, Coerce::ENV, &mut text, &mut context)?;
            }
            text.extend_from_slice(b"\")");
        }
        self.drvs.count += 1;
        self.drvs.bytes += text.len() as u64;
        Ok(self.derivation_paths(&name, &outputs, out, text))
    }

    fn flag(&mut self, attrs: Word, name: Sym) -> Result<bool, Failed> {
        match self.get(attrs, name) {
            Some(cell) => self.need_bool(cell),
            None => Ok(false),
        }
    }

    fn output_names(&mut self, list: Word) -> Result<Vec<Sym>, Failed> {
        let list = self.need_list(list)?;
        if list == EMPTY_LIST {
            return Err(self.failed(Class::Eval, Msg::new("derivation cannot have an empty set of outputs")));
        }
        (0..self.length(list)).map(|i| self.need_name(self.heap.item(list, i))).collect()
    }

    fn derivation_paths(&mut self, name: &[u8], outputs: &[Sym], out: Sym, mut text: Vec<u8>) -> Word {
        let drv = self.syms.intern(&stand_in(&[name, b".drv"].concat(), &text));
        let whole = self.ctxs.one(Elem { item: drv, tag: tag::WHOLE });
        let path = self.syms.text(drv).to_vec();
        let mut entries = vec![(sym::DRV_PATH, self.heap.string(&path, whole))];
        for &output in outputs {
            let mut full_name = name.to_vec();
            if output != out {
                full_name.push(b'-');
                full_name.extend_from_slice(self.syms.text(output));
            }
            text.extend_from_slice(self.syms.text(output));
            let context = self.ctxs.one(Elem { item: drv, tag: tag::OUTPUT | output << 2 });
            entries.push((output, self.heap.string(&stand_in(&full_name, &text), context)));
        }
        self.set_of(&mut entries, 0)
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn attributes_are_lazy_and_checked() {
        let eval = |attrs: &str| eval(&format!("(derivation {{ {attrs} }}).name"));
        assert_eq!(eval("name = \"a\"; builder = throw \"b\"; system = \"s\";"), "\"a\"");
        let path = |attrs: &str| crate::testing::eval(&format!("(derivation {{ {attrs} }}).drvPath"));
        assert_eq!(path("name = \"a\"; builder = throw \"b\"; system = \"s\";"), "error: b");
        assert_eq!(path("builder = 1;"), "error: attribute 'name' missing");
        assert!(path("name = \"a\"; builder = \"b\"; system = \"s\";").ends_with("-a.drv\""));
    }
}
