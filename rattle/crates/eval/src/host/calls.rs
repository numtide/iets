//! Questions to the host: its values, its functions, its builtins, builds and messages.

use std::collections::HashMap;

use native::host::asking::{self, Answer};
use native::host::layout::{MessageKind, Text, Trace, state};
use native::host::{self, there};

use super::errors::HostError;
use super::{Vm, number_of_place};
use crate::builtins::messages::Message;
use crate::code::Code;
use crate::ctx::{Elem, tag};
use crate::error::{Class, Failed, INTERRUPTED};
use crate::run::{IN_BUILTIN, Record, record};
use crate::word::*;

/// What the host did in the first pass of a question. The second pass must not do it again: a build that failed, a download,
/// a message.
#[derive(Default)]
pub(super) struct Log {
    calls: Vec<Call>,
    realised: HashMap<Vec<Vec<u8>>, Result<Vec<u8>, u64>>,
}

struct Call {
    /// Empty for a function of Nix, which is the first argument.
    name: String,
    arguments: Vec<Word>,
    /// The value, or the number of the error.
    answer: Result<Word, u64>,
}

impl Log {
    pub(super) fn clear(&mut self) {
        self.calls.clear();
        self.realised.clear();
    }
}

/// Builtins that only give a value, or a derivation that nobody needs.
const HARMLESS: [&str; 6] =
    ["derivationStrict", "flakeRefToString", "getContext", "getEnv", "outputOf", "parseFlakeRef"];

/// So many parts of two arguments are compared. After this, they are not the same.
const MOST_PARTS: u32 = 100_000;

/// The address of the code that waits for a record, if it has one.
fn place_of_record(of: &Record) -> Option<u32> {
    let has_code = is_thunk(of.kind) || matches!(of.kind & 0xFF, record::RETURN | record::BUILTIN | record::NATIVE);
    Some(of.pc).filter(|&pc| has_code && pc & !IN_BUILTIN != Code::RETURN)
}

impl Vm {
    /// Asks on the asking thread, and copies the answer there.
    fn ask_host(&mut self, depth: u32, ask: impl FnOnce(u64, u32) -> Answer) -> Result<Word, HostError> {
        let pos = self.place_that_asks();
        let before = std::mem::replace(&mut self.host.depth, depth);
        let answer = there(|| match ask(pos, depth) {
            Ok(value) => Ok(self.value_of_host(&value)),
            Err(number) => Err(HostError::new(number)),
        });
        self.host.depth = before;
        answer.map(|value| self.value_or_strange(value).unwrap_or(ERR))
    }

    /// The place of the operation that needs the host. If the question itself does, this is the place that came with it.
    fn place_that_asks(&mut self) -> u64 {
        let mut pc = self.native_place();
        let is_call = pc & IN_BUILTIN != 0;
        if !is_call {
            pc = self.records().iter().rev().find_map(place_of_record).unwrap_or(0);
        }
        let operation = match pc & !IN_BUILTIN {
            0 => return self.host.asker,
            call if is_call => Some(call),
            waiting => crate::details::operation_before(&self.code, waiting),
        };
        number_of_place(operation.and_then(|pc| self.code_pos(pc)))
    }

    /// The depth for a question to the host, if this thread can ask one now.
    fn depth_to_ask(&mut self, has_effects: bool) -> Result<u32, Failed> {
        self.need_main_for_host(has_effects)?;
        let depth = self.depth_now();
        // After `stop`, the depth can be wrong.
        if host::was_stopped() { Err(self.failed(Class::Interrupted, INTERRUPTED)) } else { Ok(depth) }
    }

    pub(crate) fn force_host(&mut self, value: u64) -> Result<Word, Failed> {
        let has_value = !self.is_helper() && there(|| asking::look(value)) == state::DONE;
        let was_in_doubt = self.par.is_in_doubt;
        self.par.is_in_doubt &= !has_value;
        let depth = self.depth_to_ask(true);
        self.par.is_in_doubt = was_in_doubt;
        // The call of `hostValue` is none for Nix.
        let answer = self.ask_host(depth?.saturating_sub(1), |pos, depth| asking::force(value, pos, depth));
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
        let number = self.heap.int(function as i64);
        self.ask_one_time("", &[number, argument])
    }

    /// Runs a builtin of Nix. `name` has no `__`.
    pub(crate) fn host_builtin(&mut self, name: &str, arguments: &[Word]) -> Result<Word, Failed> {
        self.ask_one_time(name, arguments)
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
        let name = self.heap.done(argument).filter(|&name| self.heap.is_string(name) && self.heap.context(name) == 0);
        let Some(name) = name else { return self.host_builtin("getEnv", &[argument]) };
        let symbol = self.syms.intern(&self.text_of(name).to_vec());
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

    fn ask_one_time(&mut self, name: &str, arguments: &[Word]) -> Result<Word, Failed> {
        let depth = self.depth_to_ask(!HARMLESS.contains(&name))?;
        if self.is_second_pass()
            && let Some(answer) = self.known_answer(name, arguments)?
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
            "" => {
                let function = self.heap.as_int(arguments[0]).expect("a number") as u64;
                // Nix counts the call itself.
                self.ask_host(depth.saturating_sub(1), |pos, depth| asking::call(function, refs[1], pos, depth))
            }
            _ => self.ask_host(depth, |pos, depth| asking::builtin(name, &refs, pos, depth)),
        };
        let known = match &answer {
            Ok(ERR) => None,
            Ok(value) => Some(Ok(*value)),
            Err(error) => error.number_if_of_host().map(Err),
        };
        // One thread has no second pass.
        if let Some(answer) = known.filter(|_| crate::par::is_on()) {
            self.host.calls.calls.push(Call { name: name.to_string(), arguments: arguments.to_vec(), answer });
        }
        self.answer_or_fail(answer)
    }

    /// The answer from the first pass.
    fn known_answer(&mut self, name: &str, arguments: &[Word]) -> Result<Option<Result<Word, u64>>, Failed> {
        for i in 0..self.host.calls.calls.len() {
            let call = &self.host.calls.calls[i];
            if call.name != name || call.arguments.len() != arguments.len() {
                continue;
            }
            let (old, answer) = (call.arguments.clone(), call.answer);
            let mut parts = MOST_PARTS;
            let mut is_same = true;
            for (old, &new) in old.into_iter().zip(arguments) {
                is_same = is_same && self.is_same(old, new, &mut parts)?;
            }
            if is_same {
                return Ok(Some(answer));
            }
        }
        Ok(None)
    }

    /// Whether `new` is what `old` was in the first pass. What nobody needed then has no meaning.
    fn is_same(&mut self, old: Word, new: Word, parts: &mut u32) -> Result<bool, Failed> {
        let Some(old_value) = self.heap.done(old) else { return Ok(true) };
        if old == new {
            return Ok(true);
        }
        let new_value = self.forced(new)?;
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
                if !self.is_same(self.heap.item(old_value, i), self.heap.item(new_value, i), parts)? {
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
                if old_name != new_name || !self.is_same(old, new, parts)? {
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
        self.depth_to_ask(true)?;
        let contexts = self.context_texts(context);
        let key: Vec<Vec<u8>> = std::iter::once(text.to_vec()).chain(contexts.iter().cloned()).collect();
        // Nix asks for each use. Only the second pass must not.
        let known = self.host.calls.realised.get(&key).filter(|_| self.is_second_pass()).cloned();
        let answer = match known {
            Some(answer) => answer,
            None => {
                let answer = there(|| asking::realise(text, &contexts));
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
        self.depth_to_ask(false)?;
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
            Message::WarningWhile(doing, text, at) => (MessageKind::Warning, text, at, Some(doing)),
        };
        let trace = |doing| Trace { text: Text::new(doing), pos: 0, always: 0, zero: 0 };
        let traces: Vec<Trace> = doing.into_iter().map(trace).collect();
        there(|| asking::message(kind, text, number_of_place(at), &traces));
    }
}
