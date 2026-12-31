//! Questions to the host: its values, its functions, its builtins, builds and messages.

use std::collections::HashMap;
use std::time::Instant;

use native::host::asking::{self, Answer};
use native::host::layout::{MessageKind, Text, Trace};
use native::host::{self, there};

use super::errors::HostError;
use super::{Vm, number_of_place};
use crate::builtins::messages::{Message, is_muted};
use crate::code::{Code, op};
use crate::ctx::{Elem, tag};
use crate::error::{CALL_SITE, Class, Failed, INTERRUPTED, Place};
use crate::run::{IN_BUILTIN, Record, record};
use crate::word::*;

/// What the host did for a question. The second pass must not do it again, and neither must an evaluation for the text of an
/// error: a build that failed, a download, a message.
#[derive(Default)]
pub(super) struct Log {
    calls: Vec<Call>,
    /// About the memory of `calls`, also in the host.
    bytes: usize,
    /// So many of these bytes stayed the last time that some calls went away.
    kept: usize,
    /// The place after the last answer that was used again. The second pass has the order of the first one.
    next: usize,
    realised: HashMap<Vec<Vec<u8>>, Result<Vec<u8>, u64>>,
    /// The files that it did not read, with the number of the error. Another open of a pipe can wait for ever.
    unread: HashMap<Vec<u8>, u64>,
}

struct Call {
    /// Empty for a function of Nix.
    name: String,
    /// The number of this function, or 0.
    function: u64,
    arguments: Vec<Word>,
    /// The value, or the number of the error.
    answer: Result<Word, u64>,
}

/// The memory of an error in the host.
pub(super) const BYTES_OF_ERROR: usize = 2600;

impl Call {
    fn bytes(&self) -> usize {
        150 + if self.answer.is_err() { BYTES_OF_ERROR } else { 0 }
    }
}

impl Log {
    /// A program can call a function of Nix millions of times. The oldest calls go away then: if an error asks for them again,
    /// Nix does them again. What only a builtin of Nix can do stays.
    fn push(&mut self, call: Call) {
        const MOST: usize = 8 << 20;
        self.bytes += call.bytes();
        self.calls.push(call);
        if self.bytes < MOST.max(2 * self.kept) {
            return;
        }
        let (half, mut place) = (self.calls.len() / 2, 0);
        self.calls.retain(|call| {
            place += 1;
            place > half || !call.name.is_empty()
        });
        self.bytes = self.calls.iter().map(Call::bytes).sum();
        self.kept = self.bytes;
        self.next = 0;
    }

    /// The numbers of functions of the host.
    pub(super) fn functions(&self) -> impl Iterator<Item = u64> {
        self.calls.iter().map(|call| call.function)
    }

    /// The numbers of errors of the host.
    pub(super) fn errors(&self) -> impl Iterator<Item = u64> {
        let of_calls = self.calls.iter().filter_map(|call| call.answer.err());
        of_calls
            .chain(self.realised.values().filter_map(|text| text.as_ref().err().copied()))
            .chain(self.unread.values().copied())
    }

    pub(super) fn words(&mut self) -> impl Iterator<Item = &mut Word> {
        self.calls.iter_mut().flat_map(|call| call.arguments.iter_mut().chain(call.answer.as_mut().ok()))
    }

    pub(super) fn clear(&mut self) {
        self.calls.clear();
        (self.bytes, self.kept) = (0, 0);
        self.next = 0;
        self.realised.clear();
        self.unread.clear();
    }
}

/// So many parts of two arguments are compared. After this, they are not the same. For a function, all its calls together get
/// so many.
const MOST_PARTS: u32 = 100_000;

/// Where the code of a record goes on, and whether it waits for a thunk.
fn place_of_record(of: &Record) -> Option<(u32, bool)> {
    let is_thunk = is_thunk(of.kind);
    let has_code = is_thunk || matches!(of.kind & 0xFF, record::RETURN | record::BUILTIN | record::NATIVE);
    Some((of.pc, is_thunk)).filter(|&(pc, _)| has_code && pc & !IN_BUILTIN != Code::RETURN)
}

impl Vm {
    /// Asks on the asking thread, and copies the answer there.
    fn ask_host(&mut self, depth: u32, ask: impl FnOnce(u64, u32) -> Answer) -> Result<Word, HostError> {
        self.say_held();
        let pos = self.place_that_asks();
        let before = std::mem::replace(&mut self.host.depth, depth);
        let start = Instant::now();
        let answer = there(|| match ask(pos, depth) {
            Ok(value) => Ok(self.value_of_host(&value)),
            Err(number) => Err(HostError::new(number)),
        });
        self.par.started += start.elapsed();
        self.host.depth = before;
        answer.map(|value| self.value_or_strange(value).unwrap_or(ERR))
    }

    /// The place of the operation that needs the host. If the question itself does, this is the place that came with it. A
    /// builtin of Nix gives no place when it calls a function or forces a value, also if the value is its result.
    fn place_that_asks(&mut self) -> u64 {
        let native = self.native_place();
        let operation = if native & IN_BUILTIN != 0 {
            Some(native & !IN_BUILTIN)
        } else {
            match self.records().iter().rev().find_map(place_of_record) {
                None | Some((0, _)) => return self.host.asker,
                Some((pc, _)) if pc & IN_BUILTIN != 0 => None,
                Some((pc, is_thunk)) => crate::details::operation_before(&self.code, pc)
                    .filter(|&pc| !is_thunk || self.code.word(pc) & 0xFF != op::CALL),
            }
        };
        number_of_place(operation.and_then(|pc| self.code_pos(pc)))
    }

    /// The depth for a question to the host, if this thread can ask one now.
    fn depth_to_ask(&mut self) -> Result<u32, Failed> {
        self.need_main()?;
        let depth = self.depth_now();
        // After `stop`, the depth can be wrong.
        if host::was_stopped() { Err(self.failed(Class::Interrupted, INTERRUPTED)) } else { Ok(depth) }
    }

    pub(crate) fn force_host(&mut self, value: u64) -> Result<Word, Failed> {
        let depth = self.depth_to_ask()?;
        // The call of `hostValue` is none for Nix.
        let answer = self.ask_host(depth.saturating_sub(1), |pos, depth| asking::force(value, pos, depth));
        self.answer_or_fail(answer)
    }

    fn answer_or_fail(&mut self, answer: Result<Word, HostError>) -> Result<Word, Failed> {
        match answer {
            Ok(ERR) => Err(Failed),
            Ok(value) => Ok(value),
            Err(error) => Err(self.fail_host(error)),
        }
    }

    pub(crate) fn call_host(&mut self, function: u64, argument: Word) -> Result<Word, Failed> {
        self.ask_one_time("", function, &[argument]).inspect_err(|_| {
            if self.options.show_trace && self.place_that_asks() == 0 {
                self.trace_at(CALL_SITE, Place::PlacedCaller);
            }
        })
    }

    /// Runs a builtin of Nix. `name` has no `__`.
    pub(crate) fn host_builtin(&mut self, name: &str, arguments: &[Word]) -> Result<Word, Failed> {
        self.ask_one_time(name, 0, arguments)
    }

    /// `findFile`. Nix gives the error for a wrong argument.
    pub(crate) fn file_of_host(&mut self, search: Word, argument: Word) -> Result<Word, Failed> {
        match self.plain_text_of(argument) {
            Some(name) => self.find_file_of_host(search, &name),
            None => self.host_builtin("findFile", &[search, argument]),
        }
    }

    /// The text of a string without a context that is there already.
    fn plain_text_of(&self, argument: Word) -> Option<Vec<u8>> {
        let text =
            self.heap.done(argument).filter(|&text| self.heap.is_string(text) && self.heap.context(text) == 0)?;
        Some(self.text_of(text).to_vec())
    }

    /// `<name>`. Only the own search path of Nix stays the same.
    pub(crate) fn find_file_of_host(&mut self, search: Word, name: &[u8]) -> Result<Word, Failed> {
        let symbol = self.syms.intern(name);
        let (is_usual, known) = {
            let _lock = self.host.known.lock();
            let nix_path = self.host.known.nix_path;
            let is_usual = nix_path.is_some_and(|path| path == search || self.heap.done(path) == Some(search));
            (is_usual, self.host.known.files.get(&symbol).copied())
        };
        if let Some(found) = known.filter(|_| is_usual) {
            return Ok(found);
        }
        let text = self.heap.string(name, 0);
        let found = self.host_builtin("findFile", &[search, text])?;
        if is_usual {
            let _lock = self.host.known.lock();
            self.host.known.files.insert(symbol, found);
        }
        Ok(found)
    }

    /// `getEnv`. Nix gives the error for a wrong argument.
    pub(crate) fn variable_of_host(&mut self, argument: Word) -> Result<Word, Failed> {
        let Some(name) = self.plain_text_of(argument) else { return self.host_builtin("getEnv", &[argument]) };
        let symbol = self.syms.intern(&name);
        let known = {
            let _lock = self.host.known.lock();
            self.host.known.variables.get(&symbol).copied()
        };
        if let Some(value) = known {
            return Ok(value);
        }
        let value = self.host_builtin("getEnv", &[argument])?;
        let _lock = self.host.known.lock();
        self.host.known.variables.insert(symbol, value);
        Ok(value)
    }

    /// The search path can have other files from now on.
    pub(crate) fn forget_files_of_host(&mut self) {
        let _lock = self.host.known.lock();
        self.host.known.files.clear();
    }

    /// `function` is for a call without a name.
    fn ask_one_time(&mut self, name: &str, function: u64, arguments: &[Word]) -> Result<Word, Failed> {
        let depth = self.depth_to_ask()?;
        if self.asks_again()
            && let Some(answer) = self.known_answer(name, function, arguments)?
        {
            return match answer {
                Ok(value) => Ok(value),
                Err(number) => {
                    let error = there(|| HostError::new(number));
                    Err(self.fail_host(error))
                }
            };
        }
        let refs: Vec<_> = arguments.iter().map(|&argument| self.ref_of(argument)).collect();
        let answer = match name {
            // Nix counts the call itself.
            "" => self.ask_host(depth.saturating_sub(1), |pos, depth| asking::call(function, refs[0], pos, depth)),
            _ => self.ask_host(depth, |pos, depth| asking::builtin(name, &refs, pos, depth)),
        };
        let known = match &answer {
            Ok(ERR) => None,
            Ok(value) => Some(Ok(*value)),
            Err(error) => error.number_if_of_host().map(Err),
        };
        if let Some(answer) = known {
            self.host.calls.push(Call { name: name.to_string(), function, arguments: arguments.to_vec(), answer });
            // The heap can be small while the tables of both sides grow.
            if self.host.calls.calls.len().is_multiple_of(256) && self.has_many_tables() {
                self.look_at_next_start();
            }
        }
        self.answer_or_fail(answer)
    }

    pub(crate) fn note_unread(&mut self, path: &[u8], number: u64) {
        self.host.calls.unread.insert(path.to_vec(), number);
    }

    /// Fails if the first evaluation could not read the file.
    pub(crate) fn check_unread(&mut self, path: &[u8]) -> Result<(), Failed> {
        match self.host.calls.unread.get(path) {
            Some(&number) if self.asks_again() => Err(self.fail_host_file(number)),
            _ => Ok(()),
        }
    }

    /// Whether this evaluation is the second one of something.
    fn asks_again(&self) -> bool {
        is_muted()
    }

    /// The answer of the first time.
    fn known_answer(
        &mut self,
        name: &str,
        function: u64,
        arguments: &[Word],
    ) -> Result<Option<Result<Word, u64>>, Failed> {
        /// A function of Nix that is not among so many calls runs again.
        const MOST_CALLS: usize = 1000;
        let is_function = name.is_empty();
        let (next, count) = (self.host.calls.next, self.host.calls.calls.len());
        let most = if is_function { MOST_CALLS } else { usize::MAX };
        let mut parts = MOST_PARTS;
        for i in (next..count).chain(0..next).take(most) {
            // The comparison can ask Nix, which changes the log.
            let Some(call) = self.host.calls.calls.get(i) else { break };
            let is_other = match is_function {
                true => call.function != function || !self.can_be_same(call.arguments[0], arguments[0]),
                false => call.name != name || call.arguments.len() != arguments.len(),
            };
            if is_other {
                continue;
            }
            let (old, answer) = (call.arguments.clone(), call.answer);
            // To run a function again is cheap, to build something again is not.
            if !is_function {
                parts = MOST_PARTS;
            }
            let mut is_same = true;
            for (old, &new) in old.into_iter().zip(arguments) {
                is_same = is_same && self.is_same(old, new, is_function, &mut parts)?;
            }
            if is_same {
                self.host.calls.next = i + 1;
                return Ok(Some(answer));
            }
        }
        Ok(None)
    }

    /// The quick part of `is_same` for the argument of a function.
    fn can_be_same(&self, old: Word, new: Word) -> bool {
        let values = self.heap.done(old).zip(self.heap.done(new));
        old == new || values.is_some_and(|(old, new)| old == new || is_obj(old) && is_obj(new))
    }

    /// Whether `new` is what `old` was in the first pass. What nobody needed then has no meaning.
    ///
    /// The answer of a function of Nix can have its argument inside, and perhaps nobody ever needs this argument.
    fn is_same(&mut self, old: Word, new: Word, is_function: bool, parts: &mut u32) -> Result<bool, Failed> {
        if old == new {
            return Ok(true);
        }
        let Some(old_value) = self.heap.done(old) else { return Ok(!is_function) };
        let new_value = match self.heap.done(new) {
            Some(value) => value,
            None if is_function => return Ok(false),
            None => self.forced(new)?,
        };
        if old_value == new_value {
            return Ok(true);
        }
        *parts = parts.saturating_sub(1);
        if *parts == 0 {
            return Ok(false);
        }
        if self.heap.is_list(old_value) && self.heap.is_list(new_value) {
            let count = self.length(old_value);
            if count != self.length(new_value) {
                return Ok(false);
            }
            for i in 0..count {
                if !self.is_same(self.heap.item(old_value, i), self.heap.item(new_value, i), is_function, parts)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if self.is_set(old_value) && self.is_set(new_value) {
            let (old_shape, new_shape) = (self.shape_of(old_value), self.shape_of(new_value));
            if self.set_size(old_value) != self.set_size(new_value) {
                return Ok(false);
            }
            for k in 0..self.set_size(old_value) {
                let (old_name, old) = self.nth_by_name(old_value, old_shape, k);
                let (new_name, new) = self.nth_by_name(new_value, new_shape, k);
                if old_name != new_name || !self.is_same(old, new, is_function, parts)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let has_text = |vm: &Vm, value| vm.heap.is_string(value) || vm.heap.as_path(value).is_some();
        if has_text(self, old_value) || has_text(self, new_value) {
            return Ok(self.heap.is_string(old_value) == self.heap.is_string(new_value)
                && has_text(self, old_value) == has_text(self, new_value)
                && self.heap.context(old_value) == self.heap.context(new_value)
                && self.value_eq(old_value, new_value)?);
        }
        if self.heap.is_function(old_value) || self.heap.is_function(new_value) {
            return Ok(false);
        }
        self.value_eq(old_value, new_value)
    }

    /// Lets the host make the outputs of a context. The result is the text with the paths of these.
    pub(crate) fn realise_by_host(&mut self, text: &[u8], context: CtxId) -> Result<Vec<u8>, Failed> {
        self.depth_to_ask()?;
        let contexts = self.context_texts(context);
        let key: Vec<Vec<u8>> = std::iter::once(text.to_vec()).chain(contexts.iter().cloned()).collect();
        // Nix asks for each use.
        let known = self.host.calls.realised.get(&key).filter(|_| self.asks_again()).cloned();
        let answer = match known {
            Some(answer) => answer,
            None => {
                let start = Instant::now();
                let answer = there(|| asking::realise(text, &contexts));
                self.par.started += start.elapsed();
                self.host.calls.realised.insert(key, answer.clone());
                answer
            }
        };
        answer.map_err(|number| {
            let error = there(|| HostError::new(number));
            self.fail_host(error)
        })
    }

    /// Whether the store itself has an object. `references` says yes for each object that this evaluation gave to the host, and
    /// `type` obeys the rules of a pure evaluation.
    pub(crate) fn host_has_object(&mut self, path: Sym) -> Result<bool, Failed> {
        if let Some(&is_there) = self.host.stored.get(&path) {
            return Ok(is_there);
        }
        self.depth_to_ask()?;
        let context = [self.encoded_elem(Elem { item: path, tag: tag::PATH })];
        let is_there = there(|| asking::realise(b"", &context)).is_ok();
        if host::was_stopped() {
            return Err(self.failed(Class::Interrupted, INTERRUPTED));
        }
        self.host.stored.insert(path, is_there);
        Ok(is_there)
    }

    /// Gives a message to the host. The caller has asked `may_print`.
    pub(crate) fn tell_host(&self, message: Message) {
        let (kind, text, at, doing) = match message {
            Message::Trace(text) => (MessageKind::Trace, text, None, None),
            Message::Evaluation(text) => (MessageKind::EvaluationWarning, text, None, None),
            Message::Warning(text, at) => (MessageKind::Warning, text, at, None),
            Message::Plain(text) => (MessageKind::Warning, text.as_bytes(), None, None),
            Message::WarningWhile(doing, text, at) => (MessageKind::Warning, text, at, Some(doing)),
        };
        let trace = |doing| Trace { text: Text::new(doing), pos: 0, always: 0, zero: 0 };
        let traces: Vec<Trace> = doing.into_iter().map(trace).collect();
        there(|| asking::message(kind, text, number_of_place(at), &traces));
    }
}
