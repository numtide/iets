//! Shared AST. The parser produces it, `compile` consumes it. The shape is
//! deliberately raw: attrpaths are not merged, scopes are not resolved,
//! `inherit` is kept as written. Those transforms live in `compile`.
//!
//! Every variable-length payload (attrpaths, string parts, bindings,
//! arguments, formals, literal bytes) lives in one side table of the
//! `Ast` and a node holds a `Range` into it. A file parses into nine
//! vectors, not one heap block per node, so building and dropping the
//! tree costs a handful of allocations.

use super::symbol::Sym;

use std::ops;

use crate::lint::allow::Allows;

/// Index into `Ast::exprs`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct ExprId(pub u32);

/// Index into the evaluator's file table.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct FileId(pub u32);

/// Byte range in the file. Line and column are derived from a line table.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

/// Contiguous run in one of the `Ast` side tables.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Range {
    pub start: u32,
    pub len: u32,
}

impl Range {
    #[inline]
    pub fn len(self) -> usize {
        self.len as usize
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn bounds(self) -> ops::Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }
}

/// One parsed file. `exprs[i]` and `spans[i]` describe the same node.
#[derive(Default)]
pub struct Ast {
    pub file: FileId,
    pub exprs: Vec<Expr>,
    pub spans: Vec<Span>,
    pub root: ExprId,
    /// List items and application arguments.
    pub ids: Vec<ExprId>,
    /// Attribute paths.
    pub elems: Vec<AttrElem>,
    /// String and path parts.
    pub parts: Vec<StrPart>,
    /// Decoded text of every `StrPart::Lit`.
    pub bytes: Vec<u8>,
    pub binds: Vec<Bind>,
    /// `inherit` names.
    pub names: Vec<(Sym, Span)>,
    /// Each function's `@` name, where it is written.
    pub at_names: Vec<(Sym, Span)>,
    pub formals: Vec<Formal>,
    /// Constructs the parser accepts but a lint may report (docs/reference/lints.md).
    pub notes: Vec<Note>,
    /// The lines `# iets: allow` comments cover (docs/reference/lints.md).
    pub allows: Allows,
}

/// A construct the parser saw and a lint may report: a `url-literal`
/// node, and a `# iets: allow` word the registry does
/// not know (`unknown-allow`), with its byte offset and its message in
/// `bytes`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Note {
    Url(ExprId),
    UnknownAllow { at: u32, msg: Range },
}

impl Ast {
    #[inline]
    pub fn expr(&self, id: ExprId) -> &Expr {
        &self.exprs[id.0 as usize]
    }
    #[inline]
    pub fn span(&self, id: ExprId) -> Span {
        self.spans[id.0 as usize]
    }
    #[inline]
    pub fn ids(&self, r: Range) -> &[ExprId] {
        &self.ids[r.bounds()]
    }
    #[inline]
    pub fn elems(&self, r: Range) -> &[AttrElem] {
        &self.elems[r.bounds()]
    }
    #[inline]
    pub fn parts(&self, r: Range) -> &[StrPart] {
        &self.parts[r.bounds()]
    }
    #[inline]
    pub fn bytes(&self, r: Range) -> &[u8] {
        &self.bytes[r.bounds()]
    }
    #[inline]
    pub fn binds(&self, r: Range) -> &[Bind] {
        &self.binds[r.bounds()]
    }
    #[inline]
    pub fn names(&self, r: Range) -> &[(Sym, Span)] {
        &self.names[r.bounds()]
    }
    /// A function's `@` name, as `Param::Formals::bind` indexes it.
    #[inline]
    pub fn at_name(&self, i: u32) -> (Sym, Span) {
        self.at_names[i as usize]
    }
    #[inline]
    pub fn formals(&self, r: Range) -> &[Formal] {
        &self.formals[r.bounds()]
    }

    /// The text of a string that is exactly one literal part.
    pub fn single_lit(&self, parts: Range) -> Option<&[u8]> {
        match self.parts(parts) {
            [StrPart::Lit(l)] => Some(self.bytes(*l)),
            _ => None,
        }
    }

    /// The smallest node of `kind` that starts at byte `off`. Nodes share a
    /// start when one is the first operand of the next (`a`, `a.b`,
    /// `a.b c`), so the kind says which one is meant.
    pub fn node_at(&self, off: u32, kind: impl Fn(&Expr) -> bool) -> Option<(ExprId, Span)> {
        let nodes = self.exprs.iter().zip(&self.spans).enumerate();
        let here = nodes.filter(|(_, (e, s))| s.start == off && kind(e));
        let (i, (_, s)) = here.min_by_key(|(_, (_, s))| s.end)?;
        Some((ExprId(i as u32), *s))
    }

    /// Where the variable `var` is bound: the binding of the innermost
    /// `let` or `rec` set around it that binds its name, or the parameter
    /// of a function. Only the start of the span is exact: it is where the
    /// binding or the parameter's name starts. A `with` never shadows a
    /// name bound so, so it is passed over; `None` means nothing in the
    /// file binds the name.
    pub fn binder_of(&self, var: ExprId) -> Option<Span> {
        let Expr::Var(name) = *self.expr(var) else {
            return None;
        };
        let at = self.span(var);
        let mut scope: Vec<(Sym, Span)> = Vec::new();
        let mut id = self.root;
        while id != var {
            self.bound(id, &mut scope);
            let within = |c: &ExprId| {
                let s = self.span(*c);
                s.start <= at.start && at.end <= s.end
            };
            id = self.children(id).into_iter().find(within)?;
        }
        let (_, s) = scope.iter().rev().find(|(n, _)| *n == name)?;
        Some(*s)
    }

    /// The names `id` binds for every node below it.
    fn bound(&self, id: ExprId, scope: &mut Vec<(Sym, Span)>) {
        let start = |s: Span| Span {
            start: s.start,
            end: s.start,
        };
        match *self.expr(id) {
            Expr::Let { binds, .. } | Expr::Attrs { rec: true, binds } => {
                for b in self.binds(binds) {
                    match b.kind {
                        BindKind::Value { path, .. } => {
                            if let Some(AttrElem::Static(s)) = self.elems(path).first() {
                                scope.push((*s, start(b.span)));
                            }
                        }
                        BindKind::Inherit { names, .. } => scope.extend(self.names(names)),
                    }
                }
            }
            Expr::Lambda { param, .. } => {
                let here = start(self.span(id));
                match param {
                    Param::Ident(s) => scope.push((s, here)),
                    Param::Formals { bind, formals, .. } => {
                        scope.extend(bind.map(|i| self.at_name(i)));
                        scope.extend(self.formals(formals).iter().map(|f| (f.name, f.span)));
                    }
                }
            }
            _ => {}
        }
    }

    /// The nodes directly below `id`.
    fn children(&self, id: ExprId) -> Vec<ExprId> {
        let mut out = Vec::new();
        let path = |out: &mut Vec<ExprId>, r: Range| {
            out.extend(self.elems(r).iter().filter_map(|e| match e {
                AttrElem::Dynamic(d) => Some(*d),
                AttrElem::Static(_) => None,
            }))
        };
        let parts = |out: &mut Vec<ExprId>, r: Range| {
            out.extend(self.parts(r).iter().filter_map(|p| match p {
                StrPart::Interp(e) => Some(*e),
                StrPart::Lit(_) => None,
            }))
        };
        match *self.expr(id) {
            Expr::Int(_) | Expr::Float(_) | Expr::Var(_) => {}
            Expr::Str(r) => parts(&mut out, r),
            Expr::Path(p) => parts(&mut out, p.parts),
            Expr::Select {
                subject,
                path: p,
                default,
            } => {
                out.push(subject);
                path(&mut out, p);
                out.extend(default);
            }
            Expr::HasAttr { subject, path: p } => {
                out.push(subject);
                path(&mut out, p);
            }
            Expr::Attrs { binds, .. } | Expr::Let { binds, .. } => {
                for b in self.binds(binds) {
                    match b.kind {
                        BindKind::Value { path: p, value } => {
                            path(&mut out, p);
                            out.push(value);
                        }
                        BindKind::Inherit { from, .. } => out.extend(from),
                    }
                }
                if let Expr::Let { body, .. } = *self.expr(id) {
                    out.push(body);
                }
            }
            Expr::List(r) => out.extend(self.ids(r)),
            Expr::Lambda { param, body } => {
                if let Param::Formals { formals, .. } = param {
                    out.extend(self.formals(formals).iter().filter_map(|f| f.default));
                }
                out.push(body);
            }
            Expr::Apply { func, args } => {
                out.push(func);
                out.extend(self.ids(args));
            }
            Expr::With { scope, body } => out.extend([scope, body]),
            Expr::If { cond, then, else_ } => out.extend([cond, then, else_]),
            Expr::Assert { cond, body } => out.extend([cond, body]),
            Expr::Unary { expr, .. } => out.push(expr),
            Expr::Binary { lhs, rhs, .. } => out.extend([lhs, rhs]),
        }
        out
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Expr {
    Int(i64),
    Float(f64),
    /// `"..."` and `''...''`. Indentation of `''` strings is already
    /// stripped; escapes are already decoded. A plain string is one `Lit`.
    Str(Range),
    /// `./foo`, `/abs`, `~/x`, `<nixpkgs>`, with optional interpolation.
    Path(PathExpr),
    Var(Sym),
    /// `e.a.b or d`
    Select {
        subject: ExprId,
        path: Range,
        default: Option<ExprId>,
    },
    /// `e ? a.b`
    HasAttr {
        subject: ExprId,
        path: Range,
    },
    Attrs {
        rec: bool,
        binds: Range,
    },
    List(Range),
    Lambda {
        param: Param,
        body: ExprId,
    },
    /// `f a b c` is one node with `args = [a, b, c]`.
    Apply {
        func: ExprId,
        args: Range,
    },
    Let {
        binds: Range,
        body: ExprId,
    },
    With {
        scope: ExprId,
        body: ExprId,
    },
    If {
        cond: ExprId,
        then: ExprId,
        else_: ExprId,
    },
    Assert {
        cond: ExprId,
        body: ExprId,
    },
    Unary {
        op: UnOp,
        expr: ExprId,
    },
    Binary {
        op: BinOp,
        lhs: ExprId,
        rhs: ExprId,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum StrPart {
    /// Range in `Ast::bytes`.
    Lit(Range),
    Interp(ExprId),
}

#[derive(Clone, Copy, Debug)]
pub struct PathExpr {
    pub kind: PathKind,
    /// The literal text after the kind prefix, plus interpolations.
    /// For `<nixpkgs/lib>` this is the text between the angle brackets.
    pub parts: Range,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PathKind {
    /// `./x` or `../x`; parts start with `./` or `../` as written.
    Relative,
    /// `/x`; parts start with `/`.
    Absolute,
    /// `~/x`; parts start with `/` (the `~` is dropped).
    Home,
    /// `<x>`.
    Search,
}

/// One element of an attribute path: `a`, `"a"`, `${e}`, `"a${e}"`.
#[derive(Clone, Copy, Debug)]
pub enum AttrElem {
    Static(Sym),
    /// Interpolated or `${}`; a string whose value must coerce to a name.
    Dynamic(ExprId),
}

#[derive(Clone, Copy, Debug)]
pub struct Bind {
    pub span: Span,
    pub kind: BindKind,
}

#[derive(Clone, Copy, Debug)]
pub enum BindKind {
    /// `a.b.c = e;`
    Value { path: Range, value: ExprId },
    /// `inherit a b;` or `inherit (e) a b;`
    Inherit { from: Option<ExprId>, names: Range },
}

#[derive(Clone, Copy, Debug)]
pub enum Param {
    Ident(Sym),
    Formals {
        /// `name @ { ... }` or `{ ... } @ name`: the name's index in
        /// `Ast::at_names`, with where it is written.
        bind: Option<u32>,
        formals: Range,
        ellipsis: bool,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Formal {
    pub name: Sym,
    pub default: Option<ExprId>,
    pub span: Span,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnOp {
    Not,
    Neg,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BinOp {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    And,
    Or,
    Impl,
    Update,
    Concat,
    Add,
    Sub,
    Mul,
    Div,
}
