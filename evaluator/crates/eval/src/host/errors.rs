//! Errors of both sides.

use std::collections::HashSet;

use native::host::asking;
use native::host::layout::{Failure, Text, Trace, class};

use super::{ASKER_FILE, Vm, is_asker, number_of_place, place_of_number};
use crate::builtins::basics::ABORTED_BY_WARNING;
use crate::error::{Class, EvalError, Failed, Msg, Place, TOO_MANY_CALLS};
use crate::word::{NONE, Word};

/// The errors of `native::host::desk` have the numbers below this one.
const FIRST_NUMBER: u64 = 2;

/// An error that the host can ask for until it gives the number back.
pub(super) struct Kept {
    failure: Failure,
    /// The number of the error in `Errors`.
    raised: u32,
    /// See `Errors::cycle`.
    cycle: Word,
    /// `failure` points into these. They do not change.
    _texts: Vec<Vec<u8>>,
    _traces: Vec<Trace>,
    _similar: Vec<Text>,
    _distances: Vec<i32>,
}

/// An error of the host, or one of this evaluator that comes back from it.
pub(super) struct HostError {
    number: u64,
    class: u32,
    /// The number of the error that this evaluator made, or 0.
    origin: u64,
    pos: u64,
    /// The outermost first.
    traces: Vec<(Vec<u8>, u64, bool)>,
}

impl Kept {
    pub fn number_in_errors(&self) -> u32 {
        self.raised
    }

    /// The number of the error of the host that this one is, or 0.
    pub fn origin(&self) -> u64 {
        self.failure.origin
    }

    pub fn move_words(&mut self, renew: &dyn Fn(Word) -> Option<Word>) {
        self.cycle = renew(self.cycle).unwrap_or(NONE);
    }
}

impl HostError {
    /// Only the asking thread can call it.
    pub(super) fn new(number: u64) -> HostError {
        let failure = asking::error(number);
        let traces = if failure.origin == 0 { Vec::new() } else { failure.traces() };
        HostError { number, class: failure.class, origin: failure.origin, pos: failure.pos, traces }
    }

    /// Whether it comes from a value of this evaluator.
    fn is_own(&self) -> bool {
        self.origin >= FIRST_NUMBER
    }

    /// The number if the second pass does not have to find the error again.
    pub(super) fn number_if_of_host(&self) -> Option<u64> {
        (!self.is_own()).then_some(self.number)
    }
}

fn class_number(class: Class, text: &[u8]) -> u32 {
    match class {
        Class::Throw => class::THROWN,
        Class::Assert => class::ASSERTION,
        Class::Abort => class::ABORT,
        Class::Type => class::TYPE,
        Class::Eval if text == ABORTED_BY_WARNING.as_bytes() => class::EVAL_BASE,
        Class::Eval | Class::Overflow => class::EVAL,
        Class::Undefined => class::UNDEFINED_VARIABLE,
        Class::MissingArg => class::MISSING_ARGUMENT,
        Class::Recursion if text == TOO_MANY_CALLS.as_bytes() => class::STACK_OVERFLOW,
        Class::Recursion => class::INFINITE_RECURSION,
        Class::Syntax => class::PARSE,
        Class::InvalidPath => class::INVALID_PATH,
        Class::Forbidden => class::RESTRICTED_PATH,
        Class::Interrupted => class::INTERRUPTED,
        Class::Usage => class::USAGE,
        _ => class::ERROR,
    }
}

/// `abort`, `throw`, and `warn` with `abort-on-warn`
fn is_from_expression(class: Class, text: &[u8]) -> bool {
    matches!(class, Class::Throw | Class::Abort) || text == ABORTED_BY_WARNING.as_bytes()
}

impl Vm {
    /// Keeps the current error for the host. The result is its number.
    pub(super) fn keep_error(&mut self) -> u64 {
        let raised = self.error.keep();
        let lines = self.error_lines(self.options.show_trace);
        let error = self.error.current.clone();
        let origin = self.host_number_of(&error).unwrap_or(0);

        let mut texts: Vec<Vec<u8>> = Vec::new();
        let mut keep = |text: Vec<u8>| {
            texts.push(text);
            Text::new(texts.last().expect("a text"))
        };
        let mut lines = lines.into_iter();
        let first = lines.next().expect("the error");
        let (text, pos) = (keep(first.text), number_of_place(first.at));
        let traces = lines.rev().filter(|line| !line.text.is_empty());
        let traces: Vec<Trace> = traces
            .map(|line| Trace {
                text: keep(line.text),
                pos: number_of_place(line.at),
                always: line.always as u32,
                zero: 0,
            })
            .collect();
        let distances: Vec<i32> = error.similar.iter().map(|similar| similar.0 as i32).collect();
        let similar: Vec<Text> = error.similar.into_iter().map(|similar| keep(similar.1)).collect();
        let failure = Failure {
            class: class_number(error.class, error.msg.as_bytes()),
            status: 1,
            is_from_expression: is_from_expression(error.class, error.msg.as_bytes()) as u32,
            zero: 0,
            origin,
            text,
            pos,
            trace_count: traces.len(),
            traces: traces.as_ptr(),
            suggestion_count: similar.len(),
            suggestions: similar.as_ptr(),
            distances: distances.as_ptr(),
            copy_of: error.copy_of,
        };
        let number = self.host.last_error.max(FIRST_NUMBER - 1) + 1;
        self.host.last_error = number;
        self.error.tell(raised, number);
        let kept = Kept {
            failure,
            raised,
            cycle: self.error.cycle,
            _texts: texts,
            _traces: traces,
            _similar: similar,
            _distances: distances,
        };
        self.host.errors.insert(number, kept);
        number
    }

    /// The text of the current error. Of one of the host, `Errors` has only the number.
    pub(crate) fn text_of_error(&mut self) -> Vec<u8> {
        let error = &self.error.current;
        match self.host_number_of(error) {
            // SAFETY: the current error is one that `lost_errors` keeps.
            Some(number) => native::host::there(|| unsafe { asking::error(number).text.bytes().to_vec() }),
            None => error.msg.as_bytes().to_vec(),
        }
    }

    fn host_number_of(&self, error: &EvalError) -> Option<u64> {
        let is_of_host = matches!(error.class, Class::Host | Class::HostCaught | Class::HostPassing);
        std::str::from_utf8(error.msg.as_bytes()).ok().filter(|_| is_of_host)?.parse().ok()
    }

    /// The errors of the host that nothing here has any more.
    pub(super) fn lost_errors(&self) -> Vec<u64> {
        let mut failures = native::host::failures();
        if failures.is_empty() {
            return Vec::new();
        }
        let raised = self.error.errors().filter_map(|error| self.host_number_of(error));
        let kept = self.host.errors.values().map(Kept::origin);
        let needed: HashSet<u64> = raised.chain(kept).chain(self.host.calls.errors()).collect();
        let (needed, lost) = failures.drain(..).partition(|number| needed.contains(number));
        *failures = needed;
        lost
    }

    pub(super) fn kept_error(&self, number: u64) -> Failure {
        self.host.errors.get(&number).unwrap_or_else(|| panic!("the host does not have the error {number}")).failure
    }

    /// Makes an error of the host the current one.
    pub(super) fn fail_host(&mut self, error: HostError) -> Failed {
        if !error.is_own() {
            let class = match error.class {
                class::ASSERTION | class::THROWN => Class::HostCaught,
                class::INTERRUPTED | class::RECOVERABLE => Class::HostPassing,
                _ => Class::Host,
            };
            return self.failed(class, error.number.to_string());
        }
        let Kept { raised, cycle, .. } = self.host.errors[&error.origin];
        self.error.repeat(raised);
        self.error.cycle = cycle;
        let of_host = |pos| place_of_number(pos).filter(|at| at.file != ASKER_FILE);
        if is_asker(self.error.current.at)
            && let Some(at) = of_host(error.pos)
        {
            self.error.current.at = Place::Source(at);
        }
        for (text, pos, always) in error.traces.into_iter().rev() {
            // Only the host knew where it asked.
            let at = of_host(pos).map_or(Place::Unknown, Place::Source);
            if always {
                self.trace_always_at(Msg::from(text), at);
            } else {
                self.trace_at(Msg::from(text), at);
            }
        }
        Failed
    }

    /// Nix keeps the error of a file until `:r`, also if the file changes.
    pub(crate) fn note_failed_file(&mut self, file: &[u8]) {
        let is_last_pass = !self.is_helper() && !self.has_second_pass();
        if native::host::is_there() && is_last_pass && !self.error.current.class.is_passing() {
            let raised = self.error.keep();
            self.host.failed_files.insert(file.to_vec(), (raised, self.host.questions));
        }
    }

    /// Fails with the error that this file had in an earlier question.
    pub(crate) fn failed_before(&mut self, file: &[u8]) -> Result<(), Failed> {
        match self.host.failed_files.get(file) {
            Some(&(raised, question)) if question != self.host.questions => {
                self.error.repeat(raised);
                Err(Failed)
            }
            _ => Ok(()),
        }
    }

    /// As `fail_host`, for the number of an error from a function that any thread can call.
    pub(crate) fn fail_host_file(&mut self, number: u64) -> Failed {
        if self.need_main().is_err() {
            return Failed;
        }
        let error = native::host::there(|| HostError::new(number));
        self.fail_host(error)
    }
}
