//! The `inNixShell` argument `nix-shell` passes.

use crate::compile::ir::ParamIr;
use crate::eval::{Error, Evaluator, Pos};
use crate::runtime::{Value, Word};
use crate::syntax::symbol::Sym;

/// nix-build.cc:takesNixShellAttr: a function with an `inNixShell` formal gets
/// it passed as `true`.
pub fn takes_in_nix_shell(ev: &Evaluator, w: Word) -> bool {
    let Value::Lambda(l) = w.view() else {
        return false;
    };
    let ParamIr::Formals { formals, .. } = &l.lam.param else {
        return false;
    };
    formals
        .iter()
        .any(|f| ev.interner.name(f.sym) == b"inNixShell")
}

pub fn with_in_nix_shell(ev: &mut Evaluator, args: Word) -> Result<Word, Box<Error>> {
    let mut entries: Vec<(Sym, Pos, Word)> = args
        .as_attrs()
        .map(|a| a.iter().map(|x| (x.sym, x.pos, x.cell.get())).collect())
        .unwrap_or_default();
    entries.push((ev.sym(b"inNixShell"), Pos::NONE, Word::TRUE));
    ev.mk_attrs(&mut entries, Pos::NONE)
}
