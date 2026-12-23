//! Errors. A failure is the word `ERR` or the value `Failed`, and the error itself is in `vm.error`. There is no unwinding.

use crate::pos::Pos;
use crate::vm::Vm;
use crate::word::{ERR, NONE, Sym, Word};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    Throw,
    Assert,
    Abort,
    Type,
    Eval,
    Undefined,
    MissingArg,
    Recursion,
    Overflow,
    Syntax,
    Io,
    /// A part of this evaluator that does not exist yet.
    Unsupported,
}

impl Class {
    /// `tryEval` catches it.
    pub fn is_caught(self) -> bool {
        matches!(self, Class::Throw | Class::Assert)
    }
}

/// The text of an error. Names and strings can have any bytes, so it is not a `String`.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Msg(Vec<u8>);

impl Msg {
    pub fn new(text: &str) -> Msg {
        Msg(text.as_bytes().to_vec())
    }

    pub fn text(mut self, text: &str) -> Msg {
        self.0.extend_from_slice(text.as_bytes());
        self
    }

    pub fn bytes(mut self, bytes: &[u8]) -> Msg {
        self.0.extend_from_slice(bytes);
        self
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl From<&str> for Msg {
    fn from(text: &str) -> Msg {
        Msg::new(text)
    }
}

impl From<String> for Msg {
    fn from(text: String) -> Msg {
        Msg(text.into_bytes())
    }
}

impl From<Vec<u8>> for Msg {
    fn from(bytes: Vec<u8>) -> Msg {
        Msg(bytes)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    Unknown,
    /// The address of the operation that failed. `Vm::code_pos` turns it into a position, only when somebody reads it.
    Code(u32),
    Source(Pos),
}

#[derive(Clone, Debug)]
pub struct Trace {
    pub msg: Msg,
    pub at: Place,
}

#[derive(Clone, Debug)]
pub struct EvalError {
    pub class: Class,
    pub msg: Msg,
    pub at: Place,
    /// The first one is the nearest to the error.
    pub traces: Vec<Trace>,
}

/// The error is in `vm.error`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Failed;

/// The fields of `Vm` for this module.
pub struct Errors {
    /// The error of the last failure. It stays until the next one.
    pub current: EvalError,
    /// The errors of failed thunks, by number.
    kept: Vec<EvalError>,
    /// The number of `current` in `kept`, or `NONE`.
    number: u32,
}

impl Errors {
    pub fn new() -> Errors {
        let current = EvalError { class: Class::Eval, msg: Msg::default(), at: Place::Unknown, traces: Vec::new() };
        Errors { current, kept: Vec::new(), number: NONE }
    }

    /// Says where the current error is, if nobody did.
    pub(crate) fn set_place(&mut self, at: Place) {
        if self.current.at == Place::Unknown {
            self.current.at = at;
        }
    }

    /// The number that a failed thunk keeps for the current error.
    pub(crate) fn keep(&mut self) -> u32 {
        if self.number == NONE {
            self.number = self.kept.len() as u32;
            self.kept.push(self.current.clone());
        }
        self.number
    }

    /// Fails again with the error of a failed thunk.
    pub(crate) fn repeat(&mut self, number: u32) {
        self.current = self.kept[number as usize].clone();
        self.number = number;
    }
}

impl Vm {
    /// Always `ERR`.
    #[cold]
    #[inline(never)]
    pub fn fail(&mut self, class: Class, msg: impl Into<Msg>) -> Word {
        self.error.current = EvalError { class, msg: msg.into(), at: Place::Unknown, traces: Vec::new() };
        self.error.number = NONE;
        ERR
    }

    /// `fail` for a function that returns a `Result`.
    #[cold]
    pub fn failed(&mut self, class: Class, msg: impl Into<Msg>) -> Failed {
        self.fail(class, msg);
        Failed
    }

    #[cold]
    pub fn unsupported(&mut self, what: &str) -> Failed {
        self.failed(Class::Unsupported, format!("not supported yet: {what}"))
    }

    /// Adds a trace if `result` is a failure.
    pub fn explain<T>(&mut self, result: Result<T, Failed>, msg: &str) -> Result<T, Failed> {
        if result.is_err() {
            self.trace(msg, None);
        }
        result
    }

    /// Adds a line about what the evaluator did when the current error came.
    #[cold]
    pub fn trace(&mut self, msg: impl Into<Msg>, at: Option<Pos>) {
        let at = at.map_or(Place::Unknown, Place::Source);
        self.error.current.traces.push(Trace { msg: msg.into(), at });
        self.error.number = NONE;
    }

    pub(crate) fn missing_attribute(&mut self, name: Sym) -> Failed {
        let msg = Msg::new("attribute '").bytes(self.syms.text(name)).text("' missing");
        self.failed(Class::Eval, msg)
    }

    /// The error as Nix prints it.
    ///
    /// STAND-IN (team D): it prints no position and no source line, and `full` changes nothing. Traces are printed with
    /// `full` only.
    pub fn report(&mut self, out: &mut Vec<u8>, full: bool) {
        let error = self.error.current.clone();
        if full && !error.traces.is_empty() {
            out.extend_from_slice(b"error:\n");
            for trace in error.traces.iter().rev() {
                out.extend_from_slice("       … ".as_bytes());
                out.extend_from_slice(trace.msg.as_bytes());
                out.extend_from_slice(b"\n\n");
            }
            out.extend_from_slice(b"       ");
        }
        out.extend_from_slice(b"error: ");
        out.extend_from_slice(error.msg.as_bytes());
        out.push(b'\n');
    }
}
