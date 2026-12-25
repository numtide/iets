//! Errors. A failure is the word `ERR` or the value `Failed`, and the error itself is in `vm.error`. There is no unwinding.
//!
//! What the evaluator did when the error came is a list of steps, from the error outward. `Vm::unwind` makes one for each
//! control record that it removes, so a step holds only numbers. `report.rs` makes the text of Nix from them, and only if
//! somebody reads the error.

use crate::ahead::part_of_message;
use crate::builtins::BUILTINS;
use crate::builtins::host::is_nameless;
use crate::colors::{MAGENTA, paint};
use crate::pos::Pos;
use crate::print::write_path;
use crate::vm::Vm;
use crate::word::{BodyId, ERR, NONE, OriginId, ShapeId, Sym, Word};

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
    /// A path that pure evaluation may not read. `pathExists` catches it.
    Forbidden,
    /// Nix takes it for a wrong command line, and says how to get help.
    Usage,
    /// An exception of a library that Nix uses. Nix adds no traces to it.
    Library,
    /// A part of this evaluator that does not exist yet.
    Unsupported,
    /// One of several threads gives up. See `team.rs`.
    Stopped,
    /// An error of the host. The message is its number.
    Host,
    /// The same, for one that `tryEval` catches.
    HostCaught,
    /// The same, for one that a new question can be free of.
    HostPassing,
    /// The host wants the end of this question.
    Interrupted,
}

impl Class {
    /// `tryEval` catches it.
    pub fn is_caught(self) -> bool {
        matches!(self, Class::Throw | Class::Assert | Class::HostCaught)
    }

    /// The next question for the value evaluates it again.
    pub(crate) fn is_passing(self) -> bool {
        matches!(self, Class::HostPassing | Class::Interrupted)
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

    /// A part that is not the same in each message of this kind. Nix gives it a color.
    pub fn bytes(mut self, bytes: &[u8]) -> Msg {
        paint(MAGENTA, &mut self.0, |out| out.extend_from_slice(part_of_message(bytes)));
        self
    }

    /// The same for a name or a number.
    pub fn shown(self, value: impl std::fmt::Display) -> Msg {
        self.bytes(value.to_string().as_bytes())
    }

    /// The same for a path as the user wrote it.
    pub fn path(mut self, path: &[u8]) -> Msg {
        paint(MAGENTA, &mut self.0, |out| write_path(path, out));
        self
    }

    /// A value from `Vm::show`, or another message. It has its colors already.
    pub fn plain(mut self, bytes: &[u8]) -> Msg {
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

/// Where an error or a trace is. `report.rs` turns it into a position.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    /// Nix gives no position.
    Unknown,
    /// The address of an operation.
    Code(u32),
    Source(Pos),
    /// What an operation uses. See `Vm::used_pos`.
    Used(u32),
    /// The head of the function with this body.
    Function(BodyId),
    /// The function that takes this argument of the body.
    Argument(BodyId, u32),
    /// The set with this origin and shape.
    Set(OriginId, ShapeId),
    /// The definition of a name in a set with this origin.
    Attribute(OriginId, Sym),
    /// The definition of a name whose value is a thunk with this body.
    Binding(BodyId, Sym),
    /// The operation of the next `Step::At`: the one that failed, or that called the builtin that failed.
    Caller,
    /// The same. Without a position, Nix leaves the whole line out.
    PlacedCaller,
    /// What this operation uses. See `Vm::used_pos`.
    Operand,
    /// In the second of two passes: only a new start shows whether Nix knows the place.
    Early,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EvalError {
    pub class: Class,
    pub msg: Msg,
    pub at: Place,
    /// Names that somebody could mean instead of an absent one, the best one first.
    pub similar: Vec<Similar>,
}

/// How many letters are different, and the name.
pub type Similar = (usize, Vec<u8>);

/// A line of a trace that has its text already.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Trace {
    pub msg: Msg,
    pub at: Place,
    /// Nix prints it without `--show-trace`, too, however many there are.
    pub always: bool,
}

/// A part of a trace.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// The index in `Errors::traces`.
    Text(u32),
    /// The next step is at a selection, which had this attribute already. The index is as for `Text`, and the text is only
    /// the path. The address is the operation that found the attribute.
    Defined(u32, u32),
    /// The value of a dynamic name for the next operation. The index is as for `Text`, and the place is the operation that
    /// takes the name.
    Name(u32),
    /// The operation at this address failed.
    At(u32),
    /// The operator at this address did not start, because there are too many calls.
    Call(u32),
    /// The operation that ends at this address waited for what failed.
    Before(u32),
    /// The last argument of this builtin failed, before its function ran.
    Argument(u32),
    /// The value that this builtin gave as its result failed.
    Result(u32),
    /// The value of the attribute that is here made the call that failed. `None` if the attribute has no position.
    Attribute(Option<Pos>),
    /// The function that is here made the call that failed. This is so if Nix forces a call that nobody waited for.
    Applied(Place),
    /// The host called the function that failed, from this place. It says that itself.
    Called(Place),
    /// A native function waited for a part of an operand. The next operation is the operator.
    Operand,
    /// Something without a position waited for what failed.
    Native,
}

/// The error is in `vm.error`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Failed;

struct Link {
    step: Step,
    /// The step before it, nearer to the error, or `NONE`.
    inner: u32,
}

struct Raised {
    error: EvalError,
    /// Its last step, or `NONE`.
    last: u32,
}

/// The fields of `Vm` for this module.
pub struct Errors {
    /// The error of the last failure. It stays until the next one.
    pub current: EvalError,
    /// The last step of the current error, or `NONE`.
    last: u32,
    /// The index of the current error in `raised`, if a failed thunk keeps it, or `NONE`.
    number: u32,
    raised: Vec<Raised>,
    links: Vec<Link>,
    traces: Vec<Trace>,
    /// `raised` needs the links and the traces before these numbers. A new error can use the other ones again.
    kept: (usize, usize),
    /// The thunk that needs its own value.
    pub(crate) cycle: Word,
    /// Set by `ask_again`, until something else happens.
    asked: bool,
    /// Whether a `tryEval` will catch the current error. `None` if nobody looked.
    pub(crate) is_caught: Option<bool>,
    /// How many expressions ran again. See `MAX_AGAIN`.
    pub(crate) again: u32,
}

/// An error that waits while something else runs.
pub(crate) struct Waiting {
    error: EvalError,
    last: u32,
    number: u32,
    cycle: Word,
    is_caught: Option<bool>,
}

impl Errors {
    pub fn new() -> Errors {
        let current = EvalError { class: Class::Eval, msg: Msg::default(), at: Place::Unknown, similar: Vec::new() };
        Errors {
            current,
            last: NONE,
            number: NONE,
            raised: Vec::new(),
            links: Vec::new(),
            traces: Vec::new(),
            kept: (0, 0),
            cycle: NONE,
            asked: false,
            is_caught: None,
            again: 0,
        }
    }

    pub fn bytes(&self) -> usize {
        let raised = self.raised.iter().map(|raised| raised.error.msg.0.len() + size_of::<Raised>());
        let traces = self.traces.iter().map(|trace| trace.msg.0.len() + size_of::<Trace>());
        raised.sum::<usize>() + traces.sum::<usize>() + self.links.len() * size_of::<Link>()
    }

    /// All places that a message can need.
    pub(crate) fn places(&self) -> impl Iterator<Item = Place> {
        let errors = self.raised.iter().map(|raised| &raised.error).chain([&self.current]);
        let of_step = |link: &Link| if let Step::Applied(at) = link.step { Some(at) } else { None };
        let steps = self.links.iter().filter_map(of_step);
        errors.map(|error| error.at).chain(self.traces.iter().map(|trace| trace.at)).chain(steps)
    }

    fn start(&mut self, error: EvalError) {
        self.finish();
        self.current = error;
        self.last = NONE;
        self.number = NONE;
        self.cycle = NONE;
        self.is_caught = None;
        self.asked = false;
        self.links.truncate(self.kept.0);
        self.traces.truncate(self.kept.1);
    }

    /// The current error gets no more steps.
    fn finish(&mut self) {
        if self.number != NONE {
            self.raised[self.number as usize].last = self.last;
            self.keep_steps();
        }
    }

    /// Forgets the current error. Those that failed thunks keep stay.
    pub(crate) fn forget(&mut self) {
        self.start(Errors::new().current);
        self.again = 0;
    }

    fn keep_steps(&mut self) {
        self.kept = (self.links.len(), self.traces.len());
    }

    /// A builtin waits for what failed. If it needs its own value, the error has no position.
    pub(crate) fn forget_caller(&mut self) {
        if self.current.class == Class::Recursion && self.current.at == Place::Caller && self.last == NONE {
            self.current.at = Place::Unknown;
        }
    }

    /// Says where the current error is, if nobody did.
    pub(crate) fn set_place(&mut self, at: Place) {
        if self.current.at == Place::Unknown {
            self.current.at = at;
        }
    }

    /// `set_place` for an error of the check of a type, and not for one that came before it.
    pub(crate) fn place_wrong_type(&mut self, at: Place) {
        if self.current.class == Class::Type && self.last == NONE {
            self.set_place(at);
        }
    }

    pub(crate) fn add(&mut self, step: Step) {
        self.links.push(Link { step, inner: self.last });
        self.last = self.links.len() as u32 - 1;
    }

    /// Says more about what waited than the `Step::Native` that is the last step.
    pub(crate) fn set_step(&mut self, step: Step) {
        if let Some(link) = self.links.get_mut(self.last as usize)
            && link.step == Step::Native
        {
            link.step = step;
        }
    }

    pub(crate) fn add_trace(&mut self, trace: Trace) {
        let index = self.new_trace(trace);
        self.add(Step::Text(index));
    }

    pub(crate) fn new_trace(&mut self, trace: Trace) -> u32 {
        self.traces.push(trace);
        self.traces.len() as u32 - 1
    }

    /// The number that a failed thunk keeps for the current error.
    pub(crate) fn keep(&mut self) -> u32 {
        if self.number == NONE {
            self.number = self.raised.len() as u32;
            self.raised.push(Raised { error: self.current.clone(), last: NONE });
        }
        self.number
    }

    /// Fails again with the error of a failed thunk.
    ///
    /// It starts with all steps of the first failure, also with those outside of the thunk. This is so for Nix, too: the
    /// thunk keeps the exception, which gets the other lines later.
    pub(crate) fn repeat(&mut self, number: u32) {
        if std::mem::take(&mut self.asked) && self.number == number {
            return;
        }
        self.finish();
        let Raised { error, last } = &self.raised[number as usize];
        let (error, last) = (error.clone(), *last);
        self.start(error);
        self.last = last;
    }

    /// Prepares for the next question for the value of a thunk that has failed for a native function. The answer is then as
    /// if this were the first question.
    pub(crate) fn ask_again(&mut self) {
        if self.number == NONE {
            return;
        }
        if let Some(link) = self.links.get(self.last as usize)
            && link.step == Step::Native
        {
            self.last = link.inner;
        }
        self.asked = true;
    }

    pub(crate) fn set_aside(&mut self) -> Waiting {
        self.finish();
        self.keep_steps();
        let Errors { last, number, cycle, is_caught, .. } = *self;
        Waiting { error: self.current.clone(), last, number, cycle, is_caught }
    }

    pub(crate) fn resume(&mut self, waiting: Waiting) {
        self.finish();
        self.current = waiting.error;
        self.last = waiting.last;
        self.number = waiting.number;
        self.cycle = waiting.cycle;
        self.is_caught = waiting.is_caught;
        self.is_caught = None;
    }

    /// The steps of the current error. The first one is the nearest to the error.
    pub fn steps(&self) -> Vec<Step> {
        if self.current.class == Class::Library {
            return Vec::new();
        }
        let mut steps = Vec::new();
        let mut next = self.last;
        while next != NONE {
            let link = &self.links[next as usize];
            steps.push(link.step);
            next = link.inner;
        }
        steps.reverse();
        steps
    }

    /// Whether the last step names this builtin already. For a partial application, a failure of the builtin itself and one
    /// of its result look the same to the caller.
    pub(crate) fn is_about_builtin(&self, builtin: u32) -> bool {
        match self.links.get(self.last as usize).map(|link| link.step) {
            Some(Step::Argument(number)) => number == builtin,
            Some(Step::Text(index)) => {
                let Trace { msg, at, .. } = self.trace(index);
                *at == Place::Caller && msg.as_bytes() == calling_builtin(BUILTINS[builtin as usize].name).as_bytes()
            }
            _ => false,
        }
    }

    pub fn trace(&self, index: u32) -> &Trace {
        &self.traces[index as usize]
    }
}

impl Vm {
    /// Always `ERR`. The error has no position: `fail_here` gives it one.
    #[cold]
    #[inline(never)]
    pub fn fail(&mut self, class: Class, msg: impl Into<Msg>) -> Word {
        self.error.start(EvalError { class, msg: msg.into(), at: Place::Unknown, similar: Vec::new() });
        ERR
    }

    /// `fail` for a function that returns a `Result`.
    #[cold]
    pub fn failed(&mut self, class: Class, msg: impl Into<Msg>) -> Failed {
        self.fail(class, msg);
        Failed
    }

    /// Always `ERR`. The error is at the operation that runs now. For a builtin, this is its call.
    #[cold]
    pub fn fail_here(&mut self, class: Class, msg: impl Into<Msg>) -> Word {
        self.fail(class, msg);
        self.error.current.at = Place::Caller;
        ERR
    }

    #[cold]
    pub fn unsupported(&mut self, what: &str) -> Failed {
        self.fail_unsupported(Msg::new("not supported yet: ").text(what))
    }

    /// This evaluator cannot do it. A host can.
    #[cold]
    pub(crate) fn fail_unsupported(&mut self, msg: impl Into<Msg>) -> Failed {
        let msg = msg.into();
        if native::host::is_there() {
            return self.leave_to_host(&String::from_utf8_lossy(msg.as_bytes()));
        }
        self.failed(Class::Unsupported, msg)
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
        self.trace_at(msg, at.map_or(Place::Unknown, Place::Source));
    }

    #[cold]
    pub(crate) fn trace_at(&mut self, msg: impl Into<Msg>, at: Place) {
        if self.has_second_pass() {
            return;
        }
        self.error.add_trace(Trace { msg: msg.into(), at, always: false });
    }

    /// Adds a line that the short form of a report also has.
    #[cold]
    pub(crate) fn trace_always(&mut self, msg: impl Into<Msg>) {
        self.trace_always_at(msg, Place::Unknown);
    }

    #[cold]
    pub(crate) fn trace_always_at(&mut self, msg: impl Into<Msg>, at: Place) {
        self.error.add_trace(Trace { msg: msg.into(), at, always: true });
    }

    /// Says which builtin failed. Its function has returned `Failed`.
    #[cold]
    #[inline(never)]
    pub(crate) fn fail_builtin(&mut self, name: &str) -> Word {
        if is_nameless(name) {
            return ERR;
        }
        self.trace_at(calling_builtin(name), Place::Caller);
        ERR
    }

    pub(crate) fn missing_attribute(&mut self, name: Sym) -> Failed {
        let msg = Msg::new("attribute '").bytes(&self.quoted_name(name)).text("' missing");
        self.failed(Class::Type, msg)
    }

    /// The error of a selection. It names what is there and has nearly the same name.
    #[cold]
    #[inline(never)]
    pub(crate) fn fail_missing_in(&mut self, set: Word, name: Sym) -> Word {
        let Failed = self.missing_attribute(name);
        self.error.current.class = Class::Eval;
        let shape = self.shape_of(set);
        let names = self.shapes.names(shape).iter().map(|&other| self.syms.text(other));
        self.error.current.similar = similar_names(self.syms.text(name), names);
        ERR
    }
}

pub(crate) const TOO_MANY_CALLS: &str = "stack overflow; max-call-depth exceeded";
pub(crate) const INTERRUPTED: &str = "interrupted by the user";
pub(crate) const CALL_SITE: &str = "from call site";

/// `name` can have the `__` of the global name.
pub(crate) fn calling_builtin(name: &str) -> Msg {
    Msg::new("while calling the '").shown(name.strip_prefix("__").unwrap_or(name)).text("' builtin")
}

/// What Nix says if the last argument of a builtin fails, for those with `Last::Value`. The other ones force it themselves.
pub(crate) fn argument_text(builtin: u32) -> Option<&'static str> {
    let name = BUILTINS[builtin as usize].name;
    ARGUMENT_TEXTS.iter().find(|entry| entry.0 == name).map(|entry| entry.1)
}

const ARGUMENT_TEXTS: [(&str, &str); 12] = [
    ("__elemAt", "while evaluating the second argument passed to 'builtins.elemAt'"),
    ("__genList", "while evaluating the second argument passed to builtins.genList"),
    ("__ceil", "while evaluating the first argument passed to builtins.ceil"),
    ("__floor", "while evaluating the first argument passed to builtins.floor"),
    ("__getEnv", "while evaluating the first argument passed to builtins.getEnv"),
    ("placeholder", "while evaluating the first argument passed to builtins.placeholder"),
    ("__hasContext", "while evaluating the argument passed to builtins.hasContext"),
    ("__getContext", "while evaluating the argument passed to builtins.getContext"),
    ("__parseDrvName", "while evaluating the first argument passed to builtins.parseDrvName"),
    ("__splitVersion", "while evaluating the first argument passed to builtins.splitVersion"),
    ("__fromJSON", "while evaluating the first argument passed to builtins.fromJSON"),
    ("fromTOML", "while evaluating the argument passed to builtins.fromTOML"),
];

/// Names within two changes of `name`: at most five, the best one first. `Suggestions` in N/../libutil/suggestions.cc.
pub(crate) fn similar_names<'n>(name: &[u8], all: impl Iterator<Item = &'n [u8]>) -> Vec<Similar> {
    let mut near: Vec<(usize, &[u8])> = all
        .filter(|other| other.len().abs_diff(name.len()) <= MAX_CHANGES)
        .map(|other| (changes(name, other), other))
        .filter(|&(count, _)| count <= MAX_CHANGES)
        .collect();
    near.sort_unstable();
    near.truncate(5);
    near.into_iter().map(|(count, other)| (count, other.to_vec())).collect()
}

const MAX_CHANGES: usize = 2;

/// The Levenshtein distance.
fn changes(a: &[u8], b: &[u8]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut corner = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above + 1).min(row[j] + 1).min(corner + (x != y) as usize);
            corner = above;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::vm;

    #[test]
    fn names_that_are_near() {
        let all: [&[u8]; 6] = [b"y", b"xy", b"abc", b"x1", b"zzz", b"foo"];
        let near = similar_names(b"x", all.into_iter());
        assert_eq!(near, [(1, b"x1".to_vec()), (1, b"xy".to_vec()), (1, b"y".to_vec())]);
        assert_eq!(changes(b"kitten", b"sitting"), 3);
        assert_eq!(changes(b"", b"ab"), 2);
    }

    #[test]
    fn a_failed_thunk_keeps_the_error() {
        let (_lock, mut vm) = vm();
        vm.fail(Class::Throw, "a");
        vm.trace("inner", None);
        let number = vm.error.keep();
        vm.trace("outer", None);
        vm.fail(Class::Type, "b");
        vm.trace("other", None);
        vm.error.repeat(number);
        assert_eq!(vm.error.current.class, Class::Throw);
        vm.trace("again", None);
        let texts: Vec<&[u8]> = vm
            .error
            .steps()
            .into_iter()
            .map(|step| match step {
                Step::Text(index) => vm.error.trace(index).msg.as_bytes(),
                _ => panic!("{step:?}"),
            })
            .collect();
        assert_eq!(texts, [&b"inner"[..], b"outer", b"again"]);
        assert_eq!(vm.error.links.len(), 3);
    }
}
