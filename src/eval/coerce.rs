//! String coercion, equality, and ordering, mirroring `EvalState::coerceToString`,
//! `eqValues`, and `CompareValues`.

use std::borrow::Cow;

use super::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::builtins::store_hooks;
use crate::lint::{LintId, coerce};
use crate::parallel::fanout_list_coerce;
use crate::print::show_value_short;
use crate::runtime::{Cell, Ctx, Taint, Value, ValueType, Word};

impl Evaluator {
    /// Coerce a value to a string, collecting context into `ctx`.
    ///
    /// `coerce_more` also converts ints, floats, bools, null and lists (as
    /// `toString` does). `copy_to_store` turns paths into store paths.
    /// `canonicalize` is false only for the first segment of an
    /// interpolated path, preserving a trailing slash.
    #[allow(clippy::too_many_arguments)]
    pub fn coerce_to_string(
        &mut self,
        w: Word,
        ctx: &mut Vec<Ctx>,
        pos: Pos,
        err_ctx: &str,
        coerce_more: bool,
        copy_to_store: bool,
        canonicalize: bool,
    ) -> EvalResult<Cow<'static, [u8]>> {
        self.coerce_string_with(
            w,
            ctx,
            pos,
            err_ctx,
            coerce_more,
            copy_to_store,
            canonicalize,
            |_, bytes| bytes,
        )
    }

    /// Complete a coercion with the value that supplied its bytes. Following
    /// outPath or __toString preserves the leaf without evaluating it twice.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn coerce_string_with<T>(
        &mut self,
        w: Word,
        ctx: &mut Vec<Ctx>,
        pos: Pos,
        err_ctx: &str,
        coerce_more: bool,
        copy_to_store: bool,
        canonicalize: bool,
        finish: impl FnOnce(Word, Cow<'static, [u8]>) -> T,
    ) -> EvalResult<T> {
        self.enter_call(pos)?;
        let r = self.coerce_inner(
            w,
            ctx,
            pos,
            err_ctx,
            coerce_more,
            copy_to_store,
            canonicalize,
            finish,
        );
        self.call_depth -= 1;
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn coerce_inner<T>(
        &mut self,
        w: Word,
        ctx: &mut Vec<Ctx>,
        pos: Pos,
        err_ctx: &str,
        coerce_more: bool,
        copy_to_store: bool,
        canonicalize: bool,
        finish: impl FnOnce(Word, Cow<'static, [u8]>) -> T,
    ) -> EvalResult<T> {
        let w = self.force(w)?;
        let bytes: EvalResult<Cow<'static, [u8]>> = match w.view() {
            Value::String(s) => {
                ctx.extend_from_slice(s.ctx);
                Ok(Cow::Borrowed(s.bytes))
            }
            Value::Path(p) => {
                if copy_to_store {
                    let sp = self.copy_path_to_store(p.path, pos)?;
                    coerce::path_copy(self, p.path, sp, pos)?;
                    ctx.push(Ctx::Opaque(sp));
                    Ok(Cow::Borrowed(sp))
                } else {
                    // the text of a path outside the store: marked so a
                    // derivation that receives it can be linted
                    if !self.is_store_path_text(p.path) {
                        ctx.push(Ctx::Impure(Taint::Path(p.path)));
                    }
                    Ok(Cow::Borrowed(p.path))
                }
            }
            Value::Attrs(a) => {
                if let Some(f) = a.get(self.s.to_string) {
                    self.to_string_calls = self.to_string_calls.wrapping_add(1);
                    let f = self.force_cell(&f.cell)?;
                    let r = self.call1(f, w, pos)?;
                    return self.coerce_string_with(
                        r,
                        ctx,
                        pos,
                        "while evaluating the result of the `__toString` attribute",
                        coerce_more,
                        copy_to_store,
                        canonicalize,
                        finish,
                    );
                }
                return match a.get(self.s.out_path) {
                    Some(o) => {
                        let v = o.cell.get();
                        self.coerce_string_with(
                            v,
                            ctx,
                            pos,
                            err_ctx,
                            coerce_more,
                            copy_to_store,
                            canonicalize,
                            finish,
                        )
                    }
                    None => self.cannot_coerce(w, pos, err_ctx),
                };
            }
            Value::Bool(b) if coerce_more => Ok(Cow::Borrowed(if b { b"1" } else { b"" })),
            Value::Int(i) if coerce_more => Ok(Cow::Owned(i.to_string().into_bytes())),
            // std::to_string(double) is glibc's %f, which keeps a NaN's sign bit
            Value::Float(f) if coerce_more => Ok(Cow::Owned(
                match (f.is_nan(), f.is_sign_negative()) {
                    (true, true) => "-nan".to_string(),
                    (true, false) => "nan".to_string(),
                    _ => format!("{f:.6}"),
                }
                .into_bytes(),
            )),
            Value::Null if coerce_more => Ok(Cow::Borrowed(b"")),
            Value::List(l) if coerce_more => {
                // a helper that walks ahead skips this list while its cell is
                // being forced here, and would not come back to it
                fanout_list_coerce(self, l);
                let mut out: Vec<u8> = Vec::new();
                let cells = l.cells();
                for (n, c) in cells.iter().enumerate() {
                    let v = c.get();
                    let s = self
                        .coerce_to_string(
                            v,
                            ctx,
                            pos,
                            "while evaluating one element of the list",
                            coerce_more,
                            copy_to_store,
                            canonicalize,
                        )
                        .map_err(|mut e| {
                            e.add_trace(pos, err_ctx);
                            e
                        })?;
                    out.extend_from_slice(&s);
                    if n + 1 < cells.len() {
                        let v2 = self.force(v)?;
                        let empty_list = matches!(v2.view(), Value::List(l2) if l2.len == 0);
                        if !empty_list {
                            out.push(b' ');
                        }
                    }
                }
                Ok(Cow::Owned(out))
            }
            _ => self.cannot_coerce(w, pos, err_ctx),
        };
        Ok(finish(w, bytes?))
    }

    /// `path` lies under the store directory.
    pub fn is_store_path_text(&self, path: &[u8]) -> bool {
        path.starts_with(&self.store_dir)
            && path.get(self.store_dir.len()).is_none_or(|b| *b == b'/')
    }

    fn cannot_coerce<T>(&self, w: Word, pos: Pos, err_ctx: &str) -> EvalResult<T> {
        let mut e = Error::new(
            ErrorKind::Type,
            format!(
                "cannot coerce {} to a string: {}",
                w.value_type().name(),
                show_value_short(self, w)
            ),
            pos,
        );
        if !err_ctx.is_empty() {
            e.add_trace(pos, err_ctx);
        }
        Err(Box::new(e))
    }

    pub fn copy_path_to_store(
        &mut self,
        path: &'static [u8],
        pos: Pos,
    ) -> EvalResult<&'static [u8]> {
        if path.ends_with(b".drv") {
            bail!(
                ErrorKind::Eval,
                pos,
                "file names are not allowed to end in '.drv'"
            );
        }
        coerce::store_path_recopy(self, path, pos)?;
        self.demand_during_dump()?;
        store_hooks::copy_path_to_store(self, path, pos)
    }

    /// The `==` operator. Nix compares two fresh operand temporaries
    /// (`ExprOpEq::eval`), so a function is never equal here.
    pub fn eq_values_top(&mut self, a: Word, b: Word, pos: Pos) -> EvalResult<bool> {
        let a = self.force(a)?;
        let b = self.force(b)?;
        if self.lint_on(LintId::EqTypeMismatch) || self.lint_on(LintId::EqFunction) {
            coerce::eq(self, a, b, pos)?;
        }
        // the operands are fresh copies in Nix, so its slot shortcut never
        // applies here: a function is unequal and a NaN is unequal to itself
        if a == b
            && (self.nix_eq || matches!(a.value_type(), ValueType::Function | ValueType::Float))
        {
            return self.eq_forced(a, b, pos);
        }
        self.eq_values(a, a, b, b, pos)
    }

    /// Nix `eqValues` on `a` and `b`, the words before forcing. Equal forced
    /// words are equal (the pointer shortcut, kept for speed where Nix would
    /// compare two slots); a function only when it is one slot, the word
    /// before forcing, since two thunks can force to one function.
    pub fn eq_values(
        &mut self,
        a: Word,
        fa: Word,
        b: Word,
        fb: Word,
        pos: Pos,
    ) -> EvalResult<bool> {
        if fa == fb && (a == b || (!self.nix_eq && fa.value_type() != ValueType::Function)) {
            return Ok(true);
        }
        self.eq_forced(fa, fb, pos)
    }

    fn eq_cells(&mut self, x: &Cell, y: &Cell, pos: Pos) -> EvalResult<bool> {
        let (a, b) = (x.get(), y.get());
        let fa = self.force_cell(x)?;
        let fb = self.force_cell(y)?;
        self.deeper(pos, |ev| ev.eq_values(a, fa, b, fb, pos))
    }

    fn eq_forced(&mut self, a: Word, b: Word, pos: Pos) -> EvalResult<bool> {
        match (a.view(), b.view()) {
            (Value::Int(x), Value::Int(y)) => Ok(x == y),
            (Value::Int(x), Value::Float(y)) => Ok(x as f64 == y),
            (Value::Float(x), Value::Int(y)) => Ok(x == y as f64),
            (Value::Float(x), Value::Float(y)) => Ok(x == y),
            (Value::Bool(x), Value::Bool(y)) => Ok(x == y),
            (Value::Null, Value::Null) => Ok(true),
            (Value::String(x), Value::String(y)) => Ok(a == b || x.bytes == y.bytes),
            (Value::Path(x), Value::Path(y)) => Ok(x.path == y.path),
            (Value::List(x), Value::List(y)) => {
                if x.len != y.len {
                    return Ok(false);
                }
                for (cx, cy) in x.cells().iter().zip(y.cells()) {
                    if !self.eq_cells(cx, cy, pos)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (Value::Attrs(x), Value::Attrs(y)) => {
                if self.is_derivation(a)? && self.is_derivation(b)? {
                    let i = x.get(self.s.out_path);
                    let j = y.get(self.s.out_path);
                    if let (Some(i), Some(j)) = (i, j) {
                        return self.eq_cells(&i.cell, &j.cell, pos);
                    }
                }
                if x.len() != y.len() {
                    return Ok(false);
                }
                for (ax, ay) in x.iter().zip(y.iter()) {
                    if ax.sym != ay.sym || !self.eq_cells(&ax.cell, &ay.cell, pos)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// eval.cc `assertEqValues`: for an `assert a == b` that failed, the
    /// error that says how `a` and `b` differ. It must take the steps of
    /// `eq_forced`. Attributes go in symbol order, which is iets's own, so
    /// of several differences the one named can be another than Nix names.
    pub fn assert_eq_values(&mut self, a: Word, b: Word, pos: Pos) -> EvalResult<()> {
        let a = self.force(a)?;
        let b = self.force(b)?;
        let fail = |msg: String| -> EvalResult<()> {
            Err(Box::new(Error::new(ErrorKind::Assert, msg, pos)))
        };
        let show = |ev: &Self, w: Word| show_value_short(ev, w);
        let (ta, tb) = (a.value_type(), b.value_type());
        let number = |t| matches!(t, ValueType::Int | ValueType::Float);
        if number(ta) && number(tb) {
            if self.eq_forced(a, b, pos)? {
                return Ok(());
            }
            return fail(format!(
                "{} with value '{}' is not equal to {} with value '{}'",
                ta.name(),
                show(self, a),
                tb.name(),
                show(self, b)
            ));
        }
        if ta != tb {
            return fail(format!(
                "{} of value '{}' is not equal to {} of value '{}'",
                ta.name(),
                show(self, a),
                tb.name(),
                show(self, b)
            ));
        }
        match (a.view(), b.view()) {
            (Value::Bool(x), Value::Bool(y)) if x != y => fail(format!(
                "boolean '{}' is not equal to boolean '{}'",
                show(self, a),
                show(self, b)
            )),
            (Value::String(x), Value::String(y)) if x.bytes != y.bytes => fail(format!(
                "string '{}' is not equal to string '{}'",
                show(self, a),
                show(self, b)
            )),
            (Value::Path(x), Value::Path(y)) if x.path != y.path => fail(format!(
                "path '{}' is not equal to path '{}'",
                show(self, a),
                show(self, b)
            )),
            (Value::List(x), Value::List(y)) => {
                if x.len != y.len {
                    return fail(format!(
                        "list of size '{}' is not equal to list of size '{}', left hand side is '{}', right hand side is '{}'",
                        x.len,
                        y.len,
                        show(self, a),
                        show(self, b)
                    ));
                }
                for (n, (cx, cy)) in x.cells().iter().zip(y.cells()).enumerate() {
                    if let Err(mut e) = self.assert_eq_cells(cx, cy, pos) {
                        e.add_trace(pos, format!("while comparing list element {n}"));
                        return Err(e);
                    }
                }
                Ok(())
            }
            (Value::Attrs(x), Value::Attrs(y)) => {
                if self.is_derivation(a)? && self.is_derivation(b)? {
                    let i = x.get(self.s.out_path);
                    let j = y.get(self.s.out_path);
                    if let (Some(i), Some(j)) = (i, j) {
                        if let Err(mut e) = self.assert_eq_cells(&i.cell, &j.cell, pos) {
                            e.add_trace(
                                pos,
                                "while comparing a derivation by its 'outPath' attribute",
                            );
                            return Err(e);
                        }
                        return Ok(());
                    }
                }
                if x.len() != y.len() {
                    return fail(format!(
                        "attribute names of attribute set '{}' differs from attribute set '{}'",
                        show(self, a),
                        show(self, b)
                    ));
                }
                for (ax, ay) in x.iter().zip(y.iter()) {
                    if ax.sym != ay.sym {
                        if y.get(ax.sym).is_none() {
                            return fail(format!(
                                "attribute name '{}' is contained in '{}', but not in '{}'",
                                self.interner.name_str(ax.sym),
                                show(self, a),
                                show(self, b)
                            ));
                        }
                        return fail(format!(
                            "attribute name '{}' is missing in '{}', but is contained in '{}'",
                            self.interner.name_str(ay.sym),
                            show(self, a),
                            show(self, b)
                        ));
                    }
                    if let Err(mut e) = self.assert_eq_cells(&ax.cell, &ay.cell, pos) {
                        if ay.pos != Pos::NONE {
                            e.add_trace(ay.pos, "where right hand side is");
                        }
                        if ax.pos != Pos::NONE {
                            e.add_trace(ax.pos, "where left hand side is");
                        }
                        e.add_trace(
                            pos,
                            format!(
                                "while comparing attribute '{}'",
                                self.interner.name_str(ax.sym)
                            ),
                        );
                        return Err(e);
                    }
                }
                Ok(())
            }
            (Value::Lambda(_) | Value::PrimOp(_) | Value::PrimOpApp(_), _) => fail(
                "distinct functions and immediate comparisons of identical functions compare as unequal"
                    .into(),
            ),
            _ => Ok(()),
        }
    }

    /// `assert_eq_values` on two cells, with the shortcut `eq_cells` takes:
    /// one word after forcing is equal, a function only when it was one word
    /// before, so the error names the difference `==` saw.
    fn assert_eq_cells(&mut self, x: &Cell, y: &Cell, pos: Pos) -> EvalResult<()> {
        let (a, b) = (x.get(), y.get());
        let fa = self.force_cell(x)?;
        let fb = self.force_cell(y)?;
        if fa == fb && (a == b || (!self.nix_eq && fa.value_type() != ValueType::Function)) {
            return Ok(());
        }
        self.assert_eq_values(fa, fb, pos)
    }

    /// Nix `<` (also used by `lessThan` and `sort`).
    pub fn less_than(&mut self, a: Word, b: Word, pos: Pos) -> EvalResult<bool> {
        let a = self.force(a)?;
        let b = self.force(b)?;
        match (a.view(), b.view()) {
            (Value::Int(x), Value::Int(y)) => Ok(x < y),
            (Value::Float(x), Value::Int(y)) => Ok(x < y as f64),
            (Value::Int(x), Value::Float(y)) => Ok((x as f64) < y),
            (Value::Float(x), Value::Float(y)) => Ok(x < y),
            (Value::String(x), Value::String(y)) => Ok(x.bytes < y.bytes),
            (Value::Path(x), Value::Path(y)) => Ok(x.path < y.path),
            (Value::List(x), Value::List(y)) => {
                let (cx, cy) = (x.cells(), y.cells());
                for (left, right) in cx.iter().zip(cy) {
                    if !self.eq_cells(left, right, pos)? {
                        return self.less_than(left.get(), right.get(), pos);
                    }
                }
                Ok(cx.len() < cy.len())
            }
            _ => bail!(
                ErrorKind::Eval,
                pos,
                "cannot compare {} with {}; values are {} and {}",
                a.value_type().name(),
                b.value_type().name(),
                show_value_short(self, a),
                show_value_short(self, b)
            ),
        }
    }
}
