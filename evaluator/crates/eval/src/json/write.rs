//! `builtins.toJSON`, and `--json` of the command line

use std::ops::Range;

use native::copy::{Answer, Side};

use super::float_text;
use crate::ahead::{Pace, SMALL};
use crate::collect::{Caller, Results};
use crate::ctx::Union;
use crate::error::{Class, Failed, Msg, Place};
use crate::escape::{write_integer, write_json_string};
use crate::heap::Pending;
use crate::host::is_asker;
use crate::offer::Size;
use crate::ops::Peeled;
use crate::par::{self, How};
use crate::vm::Vm;
use crate::word::*;

struct Writer<'w> {
    out: &'w mut Vec<u8>,
    contexts: &'w mut Union,
    problem: Option<Problem>,
    /// Without it, a value that is not evaluated is an error.
    strict: bool,
    share: Share,
    /// The next set or list is the outermost one of the result.
    is_outer: bool,
    /// The helpers get the results of this set or list when they are known to be small.
    later: Option<Size>,
    caller: Caller,
    /// If the caller is known: the sets and lists that have a part that is not written, from the outermost one.
    open: Vec<Word>,
    results: Results,
    pace: Pace,
    /// The size of `out` at the last step of `pace`.
    asked: usize,
}

/// The first string that is not UTF-8. Nix writes the text only after it has all values.
struct Problem {
    /// What the JSON library of Nix says about it.
    message: String,
    /// How much of `out` the library writes before it sees that.
    end: usize,
    text: Vec<u8>,
}

/// When copies of this process write parts of the text. See `write_in_copy`.
#[derive(Clone, Copy)]
struct Share {
    /// The heap is so large that the next part goes to a copy.
    limit: usize,
    /// How much the heap of a copy can grow before the copy ends.
    step: usize,
}

/// So many results are enough work for more threads.
const MANY_RESULTS: usize = 8;

const NO_COPIES: Share = Share { limit: usize::MAX, step: 0 };

/// Writes one part of a set or a list.
type Part<'p> = &'p mut dyn FnMut(&mut Vm, Word, usize, &mut Writer) -> Result<(), Failed>;

/// The work of a copy.
struct Done {
    /// The first part that is missing.
    next: usize,
    /// The next part fails, or gives a message.
    is_stuck: bool,
    text: Vec<u8>,
}

impl Done {
    fn into_bytes(mut self) -> Vec<u8> {
        self.text.extend_from_slice(&self.next.to_le_bytes());
        self.text.push(self.is_stuck as u8);
        self.text
    }

    fn from_bytes(mut text: Vec<u8>) -> Option<Done> {
        let is_stuck = text.pop()? != 0;
        let next = usize::from_le_bytes(*text.last_chunk::<8>()?);
        text.truncate(text.len() - 8);
        Some(Done { next, is_stuck, text })
    }
}

impl<'w> Writer<'w> {
    fn new(caller: Caller, out: &'w mut Vec<u8>, contexts: &'w mut Union) -> Writer<'w> {
        Writer {
            out,
            contexts,
            problem: None,
            strict: true,
            share: NO_COPIES,
            is_outer: false,
            later: None,
            caller,
            open: Vec::new(),
            results: Results::default(),
            pace: Pace::default(),
            asked: 0,
        }
    }

    #[inline(always)]
    fn string(&mut self, text: &[u8]) {
        let start = self.out.len() + 1;
        let is_ascii = write_json_string(text, self.out);
        if !is_ascii {
            self.check_utf8(text, start);
        }
    }

    /// `start` is the place of the text in `out`.
    #[inline(never)]
    fn check_utf8(&mut self, text: &[u8], start: usize) {
        if self.problem.is_none() {
            self.problem = std::str::from_utf8(text).err().map(|error| {
                let message = format!("[json.exception.type_error.316] {}", utf8_problem(text, error));
                Problem { message, end: start + len_before_problem(text, error), text: text.to_vec() }
            });
        }
    }
}

fn first_known(at: Place, other: Place) -> Place {
    if at == Place::Unknown { other } else { at }
}

fn utf8_problem(text: &[u8], error: std::str::Utf8Error) -> String {
    let start = error.valid_up_to();
    let Some(len) = error.error_len() else {
        return format!("incomplete UTF-8 string; last byte: 0x{:02X}", text[text.len() - 1]);
    };
    let is_start = matches!(text[start], 0xC2..=0xF4);
    let i = if is_start { start + len } else { start };
    format!("invalid UTF-8 byte at index {i}: 0x{:02X}", text[i])
}

/// How many bytes of the string the library writes before an error: whole buffers.
fn len_before_problem(text: &[u8], error: std::str::Utf8Error) -> usize {
    const FULL: usize = 500;
    let (mut written, mut waiting) = (0, 0);
    let mut escape = Vec::new();
    for chunk in text[..error.valid_up_to()].utf8_chunks() {
        for c in chunk.valid().chars() {
            escape.clear();
            write_json_string(c.encode_utf8(&mut [0; 4]).as_bytes(), &mut escape);
            waiting += escape.len() - 2;
            if waiting >= FULL {
                (written, waiting) = (written + waiting, 0);
            }
        }
    }
    written
}

impl Vm {
    /// Adds a value or cell as JSON to `out`, and its context to `c`. With `copy`, a path goes to the store.
    pub fn json(
        &mut self,
        caller: Caller,
        v: Word,
        copy: bool,
        out: &mut Vec<u8>,
        c: &mut Union,
    ) -> Result<(), Failed> {
        self.json_with(v, copy, Place::Unknown, Writer::new(caller, out, c))
    }

    /// The same for `--json` of the program. `at` is the place of the value. After an error, `out` has the text that Nix writes
    /// before it.
    pub fn print_json(
        &mut self,
        v: Word,
        at: Place,
        strict: bool,
        out: &mut Vec<u8>,
        c: &mut Union,
    ) -> Result<(), Failed> {
        let share = self.share_of_options();
        self.json_with(v, true, at, Writer { strict, share, is_outer: true, ..Writer::new(Caller::Program, out, c) })
    }

    /// The same for `nix eval --json`: a path stays as it is, there is no part of the text before an error, and the error of the
    /// JSON library has no more words.
    pub fn eval_json(&mut self, v: Word, out: &mut Vec<u8>, c: &mut Union) -> Result<(), Failed> {
        let start = out.len();
        let mut writer =
            Writer { share: self.share_of_options(), is_outer: true, ..Writer::new(Caller::Program, out, c) };
        let written = self.write_json(v, false, Place::Unknown, &mut writer);
        self.end_results(&mut writer.results);
        let result = match writer.problem.take() {
            Some(problem) if written.is_ok() => Err(self.failed(Class::Library, problem.message)),
            _ => written,
        };
        result.inspect_err(|_| out.truncate(start))
    }

    /// The same for a host, which makes the error for the result: the first text that is not UTF-8.
    pub(crate) fn json_for_host(
        &mut self,
        v: Word,
        copy: bool,
        at: Place,
        out: &mut Vec<u8>,
        c: &mut Union,
    ) -> Result<Vec<u8>, Failed> {
        // Below another question, native code has words that nobody else knows.
        let is_outer = !self.is_nested_question();
        let caller = if is_outer { Caller::Program } else { Caller::Any };
        let mut writer = Writer { is_outer, ..Writer::new(caller, out, c) };
        let written = self.write_json(v, copy, at, &mut writer);
        self.end_results(&mut writer.results);
        written?;
        let Some(problem) = writer.problem else { return Ok(Vec::new()) };
        out.truncate(problem.end);
        Ok(problem.text)
    }

    /// Adds an attribute of a derivation, as `json` with a copy. `problem` gets what the JSON library says about the first text
    /// that is not UTF-8. Nix writes the texts only after it has the whole derivation.
    pub(crate) fn json_attribute(
        &mut self,
        name: Sym,
        value: Word,
        out: &mut Vec<u8>,
        c: &mut Union,
        problem: &mut Option<String>,
    ) -> Result<(), Failed> {
        let mut writer = Writer::new(Caller::Any, out, c);
        writer.string(self.syms.text(name));
        writer.out.push(b':');
        self.write_json(value, true, Place::Unknown, &mut writer)?;
        if problem.is_none() {
            *problem = writer.problem.map(|problem| problem.message);
        }
        Ok(())
    }

    /// Between two results of the outermost set or list, when no thunk runs. Only here can the program copy itself.
    pub(crate) fn border(&mut self, done: usize, all: usize) {
        if done == 1 && all >= MANY_RESULTS {
            self.par.team.widen();
        }
    }

    /// The same for results of `offer_later`. The first one is not done yet if `done` is 0.
    #[cold]
    #[inline(never)]
    fn border_before_offer(&mut self, whole: Word, done: usize, later: &mut Option<Size>) {
        if done > 0 && later.as_mut().is_some_and(|size| self.are_small_results(size)) {
            *later = None;
            match self.is_set(whole) {
                true => self.offer_slots(whole, How::Json),
                false => self.offer_items(whole, How::Json),
            }
        }
    }

    /// If the heap is larger than the limit in the options, copies of this process evaluate the rest. Then the context is not
    /// complete. The second pass of several threads evaluates only a little. One thread goes back to an older heap instead, see
    /// `collect::Results`, if the limit is not lower than for that.
    fn share_of_options(&self) -> Share {
        let can_go_back = !self.collector.is_off && self.options.heap_step >= crate::collect::FIRST_GOAL;
        if par::is_on() || self.is_second_pass() || can_go_back {
            return NO_COPIES;
        }
        Share { limit: self.options.heap_step, step: self.options.heap_step }
    }

    fn json_with(&mut self, v: Word, copy: bool, at: Place, mut writer: Writer) -> Result<(), Failed> {
        let start = writer.out.len();
        let written = self.write_json(v, copy, at, &mut writer);
        self.end_results(&mut writer.results);
        if written.is_err() {
            writer.out.truncate(start);
            // Nix catches each exception of the library here, also one from a derivation.
            let Some(text) = self.error.library_text() else { return written };
            return Err(self.fail_json_library(&text));
        }
        let Some(problem) = writer.problem else { return Ok(()) };
        writer.out.truncate(problem.end);
        Err(self.failed(Class::Eval, Msg::new("JSON serialization error: ").shown(problem.message)))
    }

    pub(crate) fn fail_json_library(&mut self, text: &[u8]) -> Failed {
        self.failed(Class::Eval, Msg::new("JSON serialization error: ").bytes(text))
    }

    /// `at` is the attribute that has the value.
    #[inline(always)]
    fn write_json(&mut self, cell: Word, copy: bool, at: Place, to: &mut Writer) -> Result<(), Failed> {
        if let Some(v) = self.heap.settled(cell)
            && let Some((text, context)) = self.heap.str(&self.syms, v)
            && text.len() < SMALL
            && self.has_room_for_call()
        {
            to.string(text);
            to.contexts.add(context);
            return Ok(());
        }
        self.write_json_nested(cell, copy, at, to)
    }

    #[inline(never)]
    fn write_json_nested(&mut self, cell: Word, copy: bool, at: Place, to: &mut Writer) -> Result<(), Failed> {
        self.nested_at(at, |vm| vm.write_json_value(cell, copy, at, to))
    }

    #[inline(always)]
    fn write_json_value(&mut self, cell: Word, copy: bool, at: Place, to: &mut Writer) -> Result<(), Failed> {
        let v = if to.strict {
            self.forced(cell).inspect_err(|_| self.place_call_at(at))?
        } else {
            self.evaluated_for_json(cell, at)?
        };
        if let Some((text, context)) = self.heap.str(&self.syms, v) {
            if text.len() >= SMALL {
                return self.write_large_text(v, to);
            }
            to.string(text);
            to.contexts.add(context);
            return Ok(());
        }
        if self.is_set(v) {
            return self.peeled(v, at, &mut |vm, peeled| vm.write_json_peeled(peeled, copy, at, to));
        }
        if self.heap.is_list(v) {
            return self.write_json_list(v, copy, at, to);
        }
        if self.heap.as_path(v).is_some() {
            let mut path = Vec::new();
            self.path_text(v, copy, &mut path, to.contexts)?;
            to.string(&path);
            return Ok(());
        }
        match v {
            NULL => to.out.extend_from_slice(b"null"),
            TRUE => to.out.extend_from_slice(b"true"),
            FALSE => to.out.extend_from_slice(b"false"),
            _ => match (self.heap.as_int(v), self.heap.as_float(v)) {
                (Some(i), _) => write_integer(i, to.out),
                (_, Some(f)) => to.out.extend_from_slice(float_text(f).as_bytes()),
                _ => {
                    let msg = Msg::new("cannot convert ").bytes(&self.type_text(v)).text(" to JSON");
                    let own = self.place_of_value(v);
                    return Err(self.failed_at(msg, first_known(own, at)));
                }
            },
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn write_large_text(&mut self, string: Word, to: &mut Writer) -> Result<(), Failed> {
        self.ask_room(to.out.len() + self.text_of(string).len())?;
        to.string(self.text_of(string));
        to.contexts.add(self.heap.context(string));
        Ok(())
    }

    fn evaluated_for_json(&mut self, cell: Word, at: Place) -> Result<Word, Failed> {
        let cell = self.shared_cell(cell);
        if let Some(v) = self.known_value(cell) {
            return Ok(v);
        }
        let what = match self.heap.pending(cell) {
            Pending::Failed => "an error",
            Pending::Application => "a function application",
            Pending::Busy | Pending::Code => "a thunk",
        };
        let msg = Msg::new("cannot convert ").shown(what).text(" to JSON");
        let own = self.place_of_call(cell);
        Err(self.failed_at(msg, first_known(own, at)))
    }

    fn write_json_list(&mut self, list: Word, copy: bool, at: Place, to: &mut Writer) -> Result<(), Failed> {
        to.out.push(b'[');
        to.later = if to.is_outer { self.offer_later(list, How::Json) } else { None };
        if to.later.is_none() {
            self.offer_items(list, How::Json);
        }
        let length = self.length(list);
        self.write_parts(list, length, to, |vm, list, i, to| {
            if vm.write_json(vm.heap.item(list, i), copy, at, to).is_err() {
                let of_list = if is_asker(at) { Place::Unknown } else { at };
                vm.trace_at(Msg::new("while evaluating list element at index ").shown(i), of_list);
                return Err(Failed);
            }
            Ok(())
        })?;
        to.out.push(b']');
        Ok(())
    }

    /// Writes the parts of a set or a list, with commas.
    #[inline(always)]
    fn write_parts(
        &mut self,
        mut whole: Word,
        count: usize,
        to: &mut Writer,
        mut write: impl FnMut(&mut Vm, Word, usize, &mut Writer) -> Result<(), Failed>,
    ) -> Result<(), Failed> {
        let is_outer = std::mem::take(&mut to.is_outer);
        if to.caller.is_known() {
            to.open.push(whole);
        }
        let mut later = to.later.take();
        let mut i = 0;
        while i < count {
            if is_outer {
                self.border(i, count);
            }
            if to.caller.is_known() {
                self.between_results(to.caller, &mut to.results, &mut to.open);
                whole = *to.open.last().expect("the whole");
            }
            // A collection can have moved the whole, so this needs its new word.
            if later.is_some() {
                self.border_before_offer(whole, i, &mut later);
            }
            if self.heap.bytes() >= to.share.limit {
                let next = self.write_in_copy(whole, i..count, to, &mut write)?;
                if next > i {
                    i = next;
                    continue;
                }
            }
            if i > 0 {
                to.out.push(b',');
            }
            write(self, whole, i, to)?;
            if self.is_helper() {
                let size = to.out.len();
                self.go_at(&mut to.pace, 20 + (size - to.asked), size)?;
                to.asked = size;
            }
            i += 1;
        }
        to.open.pop();
        Ok(())
    }

    /// Lets a copy of this process write the first of these parts, and all others until its heap is too large. The result is
    /// the number of the next part. The end of the copy frees all that these parts needed.
    ///
    /// A copy cannot fail or give a message: then this process does the same part again. So a message comes once, even if
    /// it belongs to a value of several parts.
    #[cold]
    #[inline(never)]
    fn write_in_copy(
        &mut self,
        whole: Word,
        parts: Range<usize>,
        to: &mut Writer,
        write: Part,
    ) -> Result<usize, Failed> {
        // No helper may run while the process is copied. An error of a file wins over all later errors.
        self.finish_checks()?;
        let first = parts.start;
        let side = if self.has_wrong_code() { None } else { native::copy::start().ok() };
        let answer = match side {
            Some(Side::Copy(answer)) => {
                let text = self.parts_of_copy(whole, parts, to, &answer, write).into_bytes();
                answer.send(&text)
            }
            Some(Side::Original(copy)) => copy.answer(),
            None => None,
        };
        let done = answer.and_then(Done::from_bytes).unwrap_or(Done { next: first, is_stuck: true, text: Vec::new() });
        to.out.extend_from_slice(&done.text);
        self.par.has_forgotten |= done.next > first;
        if done.is_stuck {
            // The next part comes here. If it is small, a new copy would take more time than it saves memory.
            to.share.limit = self.heap.bytes() + to.share.step / 8;
        }
        Ok(done.next)
    }

    fn parts_of_copy(
        &mut self,
        whole: Word,
        parts: Range<usize>,
        outer: &Writer,
        answer: &Answer,
        write: Part,
    ) -> Done {
        self.checks.forget_helpers();
        let limit = self.heap.bytes() + outer.share.step;
        let first = parts.start;
        let mut done = Done { next: first, is_stuck: false, text: Vec::new() };
        for i in parts {
            let end = done.text.len();
            if i > 0 {
                done.text.push(b',');
            }
            let mut contexts = Union::default();
            let open = outer.open.clone();
            let mut to =
                Writer { strict: outer.strict, open, ..Writer::new(Caller::Any, &mut done.text, &mut contexts) };
            let is_written = write(self, whole, i, &mut to).is_ok() && to.problem.is_none();
            if !is_written || answer.has_messages() {
                done.text.truncate(end);
                done.is_stuck = true;
                break;
            }
            done.next = i + 1;
            if self.heap.bytes() >= limit {
                break;
            }
        }
        if self.finish_checks().is_err() || self.has_wrong_code() {
            return Done { next: first, is_stuck: true, text: Vec::new() };
        }
        done
    }

    /// `at` is the place of the outer set.
    fn write_json_peeled(&mut self, peeled: Peeled, copy: bool, at: Place, to: &mut Writer) -> Result<(), Failed> {
        let Peeled { value: v, called, at: own } = peeled;
        if called && !self.heap.is_string(v) && self.heap.as_path(v).is_none() {
            let start = if self.is_set(v) { "`__toString` must" } else { "`__toString` should" };
            let msg = self.describe(Msg::new(start).text(" return a string, but got "), v);
            return Err(self.failed_at(msg, own));
        }
        if !self.is_set(v) {
            // Nix keeps the raw path if it comes from `__toString`.
            return self.write_json(v, copy && !called, at, to);
        }
        self.ask_names_of(v)?;
        let shape = self.shape_of(v);
        let size = self.set_size(v) as usize;
        to.later = if to.is_outer { self.offer_later(v, How::Json) } else { None };
        if to.later.is_none() {
            self.offer_slots(v, How::Json);
        }
        to.out.push(b'{');
        self.write_parts(v, size, to, |vm, set, k, to| {
            let (name, cell) = vm.nth_by_name(set, shape, k as u32);
            to.string(vm.syms.text(name));
            to.out.push(b':');
            let at = Place::Attribute(vm.origin_of(set), name);
            if vm.write_json(cell, copy, at, to).is_err() {
                let msg = Msg::new("while evaluating attribute '").bytes(&vm.quoted_name(name)).text("'");
                vm.trace_at(msg, at);
                return Err(Failed);
            }
            Ok(())
        })?;
        to.out.push(b'}');
        Ok(())
    }

    #[cold]
    fn failed_at(&mut self, msg: Msg, at: Place) -> Failed {
        self.failed(Class::Type, msg);
        self.error.current.at = at;
        Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problems() {
        for (text, expected) in [
            (&b"a\xc3"[..], "incomplete UTF-8 string; last byte: 0xC3"),
            (b"a\xc3(", "invalid UTF-8 byte at index 2: 0x28"),
            (b"a\xc0\x80", "invalid UTF-8 byte at index 1: 0xC0"),
            (b"\xe2\x82(", "invalid UTF-8 byte at index 2: 0x28"),
            (b"\xed\xa0\x80", "invalid UTF-8 byte at index 1: 0xA0"),
            (b"\xff", "invalid UTF-8 byte at index 0: 0xFF"),
        ] {
            let error = std::str::from_utf8(text).expect_err("not UTF-8");
            assert_eq!(utf8_problem(text, error), expected);
        }
    }
}
