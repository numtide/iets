use super::operand_pos;
use crate::compile::ir::{AttrElemIr, Ir, IrRef, LambdaIr};
use crate::runtime::{AttrsObj, EnvObj};
use crate::store::hash::Hash;
use crate::syntax::symbol::Sym;
use std::fmt;

/// Byte offset into the concatenation of all loaded sources; the evaluator
/// maps it back to a file and a local offset. 4 bytes so `Attr` and every IR
/// node stay small.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Pos(pub u32);

impl Pos {
    pub const NONE: Pos = Pos(u32::MAX);

    #[inline]
    pub fn is_none(self) -> bool {
        self.0 == u32::MAX
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ErrorKind {
    Eval,
    Type,
    /// `builtins.throw`. Caught by `tryEval`.
    Throw,
    /// Failed `assert`. Caught by `tryEval`.
    Assert,
    /// `builtins.abort`. Never caught.
    Abort,
    UndefinedVar,
    InfiniteRecursion,
    StackOverflow,
    Parse,
    MissingAttr,
    Io,
    /// A parallel helper fiber was told to stop. Never caught.
    Cancelled,
    /// A feature iets does not implement (network fetchers, flakes without a
    /// lock, an import it cannot build). Classic mode turns this into an exec
    /// of the real nix; see `crate::cli::classic`.
    Unsupported,
    /// A lint at level `error`. Never caught by `tryEval`.
    Lint,
    /// A fetched tree whose hash is not the one the lock or the call named.
    HashMismatch,
}

impl ErrorKind {
    /// The stable code of docs/reference/errors.md.
    pub fn code(self) -> &'static str {
        match self {
            ErrorKind::Eval => "eval",
            ErrorKind::Type => "type",
            ErrorKind::Throw => "throw",
            ErrorKind::Assert => "assert",
            ErrorKind::Abort => "abort",
            ErrorKind::UndefinedVar => "undefined-var",
            ErrorKind::InfiniteRecursion => "infinite-recursion",
            ErrorKind::StackOverflow => "stack-overflow",
            ErrorKind::Parse => "parse",
            ErrorKind::MissingAttr => "missing-attr",
            ErrorKind::Io => "io",
            ErrorKind::Cancelled => "cancelled",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::Lint => "lint",
            ErrorKind::HashMismatch => "hash-mismatch",
        }
    }
}

/// One step of the unwind, as the facts the frame had. Formatted by
/// `eval::report` when the error reaches a user, never before: most errors
/// are caught by `tryEval` or thrown away by a parallel helper, so a frame
/// costs a push and no text. The pointers are into the session heap, which
/// outlives the error (`api::report_of` renders it).
pub enum Frame {
    /// `add_trace`: a context a builtin or `addErrorContext` gave.
    Text {
        pos: Pos,
        msg: Box<str>,
    },
    /// A lambda's body failed: the lambda, its name, the call site.
    Call {
        lam: Pos,
        name: Option<Sym>,
        site: Pos,
    },
    /// A call failed while binding its arguments.
    CallSite {
        site: Pos,
    },
    Builtin {
        name: &'static str,
        site: Pos,
    },
    /// The attribute `sym`, defined at `pos`, was forced.
    Attr {
        pos: Pos,
        sym: Sym,
    },
    /// The same, selected through a path of static names.
    AttrPath {
        pos: Pos,
        path: &'static [AttrElemIr],
    },
    /// An element of a list, forced where `pos` is, when that is known.
    ListIndex {
        pos: Pos,
        index: u32,
    },
    /// The command's own input: `'FILE'`, `the expression`, with its
    /// `-A` path. The outermost frame of a command's error.
    Entry {
        what: Box<str>,
    },
    /// The frames before it are the ones between the two forces of the
    /// thunk an infinite recursion found blackholed.
    CycleEnd,
    /// A lazy value, where its expression is, being forced.
    Thunk {
        pos: Pos,
    },
    /// The derivation `name` was being made; `pos` is where its `name`
    /// attribute is, the position iets names a derivation by.
    Derivation {
        name: &'static str,
        pos: Pos,
    },
}

// a frame is pushed once per unwound call: keep it within half a cache line
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Frame>() <= 32);

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Frame::Text { pos, msg } => f
                .debug_struct("Text")
                .field("pos", pos)
                .field("msg", msg)
                .finish(),
            Frame::Call { lam, name, site } => (f.debug_struct("Call"))
                .field("lam", lam)
                .field("name", name)
                .field("site", site)
                .finish(),
            Frame::CallSite { site } => f.debug_struct("CallSite").field("site", site).finish(),
            Frame::Builtin { name, site } => (f.debug_struct("Builtin"))
                .field("name", name)
                .field("site", site)
                .finish(),
            Frame::Attr { pos, sym } => f
                .debug_struct("Attr")
                .field("pos", pos)
                .field("sym", sym)
                .finish(),
            Frame::AttrPath { pos, path } => (f.debug_struct("AttrPath"))
                .field("pos", pos)
                .field("len", &path.len())
                .finish(),
            Frame::ListIndex { pos, index } => (f.debug_struct("ListIndex"))
                .field("pos", pos)
                .field("index", index)
                .finish(),
            Frame::Entry { what } => f.debug_struct("Entry").field("what", what).finish(),
            Frame::CycleEnd => f.write_str("CycleEnd"),
            Frame::Thunk { pos } => f.debug_struct("Thunk").field("pos", pos).finish(),
            Frame::Derivation { name, pos } => (f.debug_struct("Derivation"))
                .field("name", name)
                .field("pos", pos)
                .finish(),
        }
    }
}

/// An environment of the session heap, kept by an error for its report.
#[derive(Clone, Copy)]
pub(crate) struct HeapEnv(pub(crate) &'static EnvObj);

// SAFETY: nothing in the session heap is freed while the session lives,
// so the environment outlives the error. Its `up` pointer is written once,
// before the environment is published, and its slots are `Cell`s, atomic
// words read with acquire. A report may run while helper fibers still
// force thunks of the same environment (`Run::eval` reports inside the
// main fiber), and `report::forced` reads a thunk's state with the same
// acquire check as the parallel fast path, so it sees a value or nothing.
unsafe impl Send for HeapEnv {}
unsafe impl Sync for HeapEnv {}

/// What an error's report may say beyond its message, as the facts at hand
/// where it was raised: pointers into the session heap, read when the
/// error reaches a user (`eval::report`) and never before.
pub(crate) enum Detail {
    None,
    /// `name` was looked up in `attrs`.
    MissingAttr {
        attrs: &'static AttrsObj,
        name: Sym,
    },
    /// `lam` was called with the argument `name` it does not take.
    UnexpectedArg {
        lam: &'static LambdaIr,
        name: Sym,
    },
    /// `name` is not among the visible `names`.
    Names {
        names: Box<[Sym]>,
        name: Sym,
    },
    /// An infinite recursion forced the thunk whose state cell is at
    /// `thunk` while it was already being forced.
    Cycle {
        thunk: u64,
    },
    /// The condition `cond`, evaluated in `env`, of a failed `assert`.
    Assert {
        env: HeapEnv,
        cond: IrRef,
    },
    /// The operands `parts`, evaluated in `env`, of a `+` (`join`) or an
    /// interpolation whose operand at `failed` is not a string.
    Concat {
        env: HeapEnv,
        parts: &'static [IrRef],
        failed: u16,
        join: bool,
    },
    /// The value `subject.path`, evaluated in `env`, of a selection, which
    /// is not a set; `path` is empty when it is the subject's own.
    Operand {
        env: HeapEnv,
        subject: IrRef,
        path: &'static [AttrElemIr],
    },
}

impl fmt::Debug for Detail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Detail::None => f.write_str("None"),
            Detail::MissingAttr { attrs, name } => (f.debug_struct("MissingAttr"))
                .field("attrs", &attrs.len())
                .field("name", name)
                .finish(),
            Detail::UnexpectedArg { name, .. } => {
                f.debug_struct("UnexpectedArg").field("name", name).finish()
            }
            Detail::Names { names, name } => (f.debug_struct("Names"))
                .field("names", &names.len())
                .field("name", name)
                .finish(),
            Detail::Cycle { thunk } => f.debug_struct("Cycle").field("thunk", thunk).finish(),
            Detail::Assert { .. } => f.write_str("Assert"),
            Detail::Concat {
                parts,
                failed,
                join,
                ..
            } => (f.debug_struct("Concat"))
                .field("parts", &parts.len())
                .field("failed", failed)
                .field("join", join)
                .finish(),
            Detail::Operand { .. } => f.write_str("Operand"),
        }
    }
}

#[derive(Debug)]
pub struct Error {
    pub kind: ErrorKind,
    pub msg: String,
    pub pos: Pos,
    /// Innermost first: what each frame the error left was doing.
    pub trace: Vec<Frame>,
    /// The fix, when it is certain; the text shows it only for a usage or
    /// unsupported error (docs/reference/errors.md).
    pub hint: Option<String>,
    detail: Detail,
}

impl Error {
    pub fn new(kind: ErrorKind, msg: String, pos: Pos) -> Error {
        Error {
            kind,
            msg,
            pos,
            trace: Vec::new(),
            hint: None,
            detail: Detail::None,
        }
    }

    /// `self` with what its report may explain.
    #[cold]
    pub(crate) fn with_detail(mut self: Box<Self>, d: Detail) -> Box<Self> {
        self.detail = d;
        self
    }

    /// `self` with `d`, when it is the type error raised at `at` itself,
    /// not one raised while forcing the value there.
    #[cold]
    #[inline(never)]
    pub(crate) fn explained(self: Box<Self>, at: Pos, d: Detail) -> Box<Self> {
        match self.kind == ErrorKind::Type && self.pos == at && matches!(self.detail, Detail::None)
        {
            true => self.with_detail(d),
            false => self,
        }
    }

    /// `self` raised at the operand `ir`'s own position, with the context
    /// it took there, when it is the type error raised at `at` itself: a
    /// variable's lint site is its string's, but its error is its own.
    #[cold]
    #[inline(never)]
    pub(crate) fn moved(mut self: Box<Self>, at: Pos, ir: &Ir) -> Box<Self> {
        if self.kind == ErrorKind::Type && self.pos == at {
            let to = operand_pos(ir, at);
            self.pos = to;
            if let Some(Frame::Text { pos, .. }) = self.trace.first_mut()
                && *pos == at
            {
                *pos = to;
            }
        }
        self
    }

    pub(crate) fn detail(&self) -> &Detail {
        &self.detail
    }

    #[cold]
    #[inline(never)]
    pub fn boxed(kind: ErrorKind, msg: impl Into<String>, pos: Pos) -> Box<Error> {
        Box::new(Error::new(kind, msg.into(), pos))
    }

    /// `boxed` for `bail!`: the message is formatted here, out of line, so
    /// the hot callers keep only the arguments in their code.
    #[cold]
    #[inline(never)]
    pub fn boxed_fmt(kind: ErrorKind, args: fmt::Arguments<'_>, pos: Pos) -> Box<Error> {
        Box::new(Error::new(kind, fmt::format(args), pos))
    }

    pub fn stack_overflow(pos: Pos) -> Box<Error> {
        Error::boxed(
            ErrorKind::StackOverflow,
            "stack overflow; max-call-depth exceeded",
            pos,
        )
    }

    /// `infinite recursion encountered` at `pos`, forcing the thunk whose
    /// state cell is at `thunk` again.
    #[cold]
    #[inline(never)]
    pub fn recursion(pos: Pos, thunk: u64) -> Box<Error> {
        let e = Error::boxed(
            ErrorKind::InfiniteRecursion,
            "infinite recursion encountered",
            pos,
        );
        e.with_detail(Detail::Cycle { thunk })
    }

    /// The error leaves the first force of the thunk at `cell`: when that
    /// thunk is the one its recursion found, the frames so far are the
    /// cycle.
    #[inline]
    pub(crate) fn close_cycle(&mut self, cell: u64) {
        if let Detail::Cycle { thunk } = self.detail
            && thunk == cell
        {
            self.push(Frame::CycleEnd);
            self.detail = Detail::None;
        }
    }

    /// A tree that hashes to `got`, not to what the call or the lock named;
    /// `at` is where the hash literal is, when that is known.
    pub fn hash_mismatch(msg: String, got: &Hash, at: Option<String>, pos: Pos) -> Box<Error> {
        let mut e = Error::new(ErrorKind::HashMismatch, msg, pos);
        let at = at.map(|p| format!(" at {p}")).unwrap_or_default();
        e.hint = Some(format!("set narHash{at} to '{}'", got.to_sri()));
        Box::new(e)
    }

    pub fn add_trace(&mut self, pos: Pos, msg: impl Into<String>) {
        let msg = msg.into().into_boxed_str();
        self.push(Frame::Text { pos, msg });
    }

    /// One more frame, on the way out. Out of line, so the unwinding
    /// closures of the hot paths keep only their arguments.
    #[cold]
    #[inline(never)]
    pub(crate) fn push(&mut self, f: Frame) {
        self.trace.push(f);
    }

    /// Errors that `tryEval` turns into `{ success = false; }`.
    pub fn is_catchable(&self) -> bool {
        matches!(self.kind, ErrorKind::Throw | ErrorKind::Assert)
    }
}

impl Frame {
    /// The frame of the element at `index` of a list.
    pub fn list_index(pos: Pos, index: usize) -> Frame {
        let index = u32::try_from(index).unwrap_or(u32::MAX);
        Frame::ListIndex { pos, index }
    }
}

pub type EvalResult<T> = Result<T, Box<Error>>;
