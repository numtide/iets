//! `builtins.toJSON`, and `--json` of the command line

use std::ops::Range;

use native::copy::{Answer, Side};

use super::float_text;
use crate::error::{Class, Failed, Msg, Place};
use crate::ops::{Coerce, Peeled};
use crate::vm::Vm;
use crate::word::*;

struct Writer<'w> {
    out: &'w mut Vec<u8>,
    context: &'w mut CtxId,
    /// About the first string that is not UTF-8. Nix writes the text only after it has all values.
    problem: Option<String>,
    share: Share,
}

/// When copies of this process write parts of the text. See `write_in_copy`.
#[derive(Clone, Copy)]
struct Share {
    /// The heap is so large that the next part goes to a copy.
    limit: usize,
    /// How much the heap of a copy can grow before the copy ends.
    step: usize,
}

const NO_COPIES: Share = Share { limit: usize::MAX, step: 0 };

/// Writes one part of a set or a list.
type Part<'p> = &'p mut dyn FnMut(&mut Vm, usize, &mut Writer) -> Result<(), Failed>;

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

impl Writer<'_> {
    fn string(&mut self, text: &[u8]) {
        let is_ascii = write_string(text, self.out);
        if !is_ascii && self.problem.is_none() {
            self.problem = std::str::from_utf8(text).err().map(|error| utf8_problem(text, error));
        }
    }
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

impl Vm {
    /// Adds a value or cell as JSON to `out`, and its context to `c`. With `copy`, a path goes to the store.
    pub fn json(&mut self, v: Word, copy: bool, out: &mut Vec<u8>, c: &mut CtxId) -> Result<(), Failed> {
        self.shared_json(v, copy, NO_COPIES, out, c)
    }

    /// As `json`. If the heap is larger than the limit in the options, copies of this process evaluate the rest, and `c` is
    /// not complete.
    pub(crate) fn json_in_steps(&mut self, v: Word, out: &mut Vec<u8>, c: &mut CtxId) -> Result<(), Failed> {
        let step = self.options.heap_step;
        self.shared_json(v, true, Share { limit: step, step }, out, c)
    }

    fn shared_json(
        &mut self,
        v: Word,
        copy: bool,
        share: Share,
        out: &mut Vec<u8>,
        c: &mut CtxId,
    ) -> Result<(), Failed> {
        let mut writer = Writer { out, context: c, problem: None, share };
        self.write_json(v, copy, Place::Unknown, &mut writer)?;
        match writer.problem {
            None => Ok(()),
            Some(text) => {
                Err(self
                    .failed(Class::Eval, format!("JSON serialization error: [json.exception.type_error.316] {text}")))
            }
        }
    }

    /// `at` is the attribute that has the value.
    fn write_json(&mut self, v: Word, copy: bool, at: Place, to: &mut Writer) -> Result<(), Failed> {
        self.nested_at(at, |vm| vm.write_json_value(v, copy, at, to))
    }

    fn write_json_value(&mut self, cell: Word, copy: bool, at: Place, to: &mut Writer) -> Result<(), Failed> {
        let v = self.forced(cell).inspect_err(|_| self.place_call_at(at))?;
        if let Some((text, context)) = self.heap.str(&self.syms, v) {
            to.string(text);
            *to.context = self.ctxs.join(*to.context, context);
            return Ok(());
        }
        if self.is_set(v) {
            return self.peeled(v, at, &mut |vm, peeled| vm.write_json_peeled(peeled, copy, to));
        }
        if self.heap.is_list(v) {
            return self.write_json_list(v, copy, at, to);
        }
        if self.heap.as_path(v).is_some() {
            let mut path = Vec::new();
            self.coerce(v, if copy { Coerce::COPY } else { Coerce::PLAIN }, &mut path, to.context)?;
            to.string(&path);
            return Ok(());
        }
        let text = match v {
            NULL => "null".to_string(),
            TRUE => "true".to_string(),
            FALSE => "false".to_string(),
            _ => match (self.heap.as_int(v), self.heap.as_float(v)) {
                (Some(i), _) => i.to_string(),
                (_, Some(f)) => float_text(f),
                _ => {
                    let msg = Msg::new("cannot convert ").bytes(&self.type_text(v)).text(" to JSON");
                    let own = self.place_of_function(v);
                    return Err(self.failed_at(msg, if own == Place::Unknown { at } else { own }));
                }
            },
        };
        to.out.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn write_json_list(&mut self, list: Word, copy: bool, at: Place, to: &mut Writer) -> Result<(), Failed> {
        to.out.push(b'[');
        let length = self.length(list);
        self.write_parts(length, to, |vm, i, to| {
            if vm.write_json(vm.heap.item(list, i), copy, at, to).is_err() {
                vm.trace_at(format!("while evaluating list element at index {i}"), at);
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
        count: usize,
        to: &mut Writer,
        mut write: impl FnMut(&mut Vm, usize, &mut Writer) -> Result<(), Failed>,
    ) -> Result<(), Failed> {
        let mut i = 0;
        while i < count {
            if self.heap.bytes() >= to.share.limit {
                let next = self.write_in_copy(i..count, to, &mut write)?;
                if next > i {
                    i = next;
                    continue;
                }
            }
            if i > 0 {
                to.out.push(b',');
            }
            write(self, i, to)?;
            i += 1;
        }
        Ok(())
    }

    /// Lets a copy of this process write the first of these parts, and all others until its heap is too large. The result is
    /// the number of the next part. The end of the copy frees all that these parts needed.
    ///
    /// A copy cannot fail or give a message: then this process does the same part again. So a message comes once, even if
    /// it belongs to a value of several parts.
    #[cold]
    #[inline(never)]
    fn write_in_copy(&mut self, parts: Range<usize>, to: &mut Writer, write: Part) -> Result<usize, Failed> {
        // No helper may run while the process is copied. An error of a file wins over all later errors.
        self.finish_checks()?;
        let first = parts.start;
        let side = if self.has_wrong_code() { None } else { native::copy::start().ok() };
        let answer = match side {
            Some(Side::Copy(answer)) => {
                let text = self.parts_of_copy(parts, to.share.step, &answer, write).into_bytes();
                answer.send(&text)
            }
            Some(Side::Original(copy)) => copy.answer(),
            None => None,
        };
        let done = answer.and_then(Done::from_bytes).unwrap_or(Done { next: first, is_stuck: true, text: Vec::new() });
        to.out.extend_from_slice(&done.text);
        if done.is_stuck {
            // The next part comes here. If it is small, a new copy would take more time than it saves memory.
            to.share.limit = self.heap.bytes() + to.share.step / 8;
        }
        Ok(done.next)
    }

    fn parts_of_copy(&mut self, parts: Range<usize>, step: usize, answer: &Answer, write: Part) -> Done {
        self.checks.forget_helpers();
        let limit = self.heap.bytes() + step;
        let first = parts.start;
        let mut done = Done { next: first, is_stuck: false, text: Vec::new() };
        for i in parts {
            let end = done.text.len();
            if i > 0 {
                done.text.push(b',');
            }
            let mut to = Writer { out: &mut done.text, context: &mut 0, problem: None, share: NO_COPIES };
            let is_written = write(self, i, &mut to).is_ok() && to.problem.is_none();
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

    fn write_json_peeled(&mut self, peeled: Peeled, copy: bool, to: &mut Writer) -> Result<(), Failed> {
        let Peeled { value: v, called, at } = peeled;
        if called && !self.heap.is_string(v) && self.heap.as_path(v).is_none() {
            let start = if self.is_set(v) { "`__toString` must" } else { "`__toString` should" };
            let msg = Msg::new(start).text(" return a string, but got ").bytes(&self.describe(v));
            return Err(self.failed_at(msg, at));
        }
        if !self.is_set(v) {
            // Nix keeps the raw path if it comes from `__toString`.
            return self.write_json(v, copy && !called, at, to);
        }
        let shape = self.shape_of(v);
        let size = self.set_size(v) as usize;
        to.out.push(b'{');
        self.write_parts(size, to, |vm, k, to| {
            let (name, cell) = vm.nth_by_name(v, shape, k as u32);
            to.string(vm.syms.text(name));
            to.out.push(b':');
            let at = Place::Attribute(vm.origin_of(v), name);
            if vm.write_json(cell, copy, at, to).is_err() {
                let msg = Msg::new("while evaluating attribute '").bytes(vm.syms.text(name)).text("'");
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

const ONES: u64 = u64::MAX / 255;
const HIGH_BITS: u64 = ONES * 0x80;

/// A high bit for a byte that needs an escape. Only the first one is right.
#[inline(always)]
fn special_bytes(eight: u64) -> u64 {
    let quote = (eight ^ (ONES * b'"' as u64)).wrapping_sub(ONES);
    let backslash = (eight ^ (ONES * b'\\' as u64)).wrapping_sub(ONES);
    let control = eight.wrapping_sub(ONES * b' ' as u64);
    (quote | backslash | control) & !eight & HIGH_BITS
}

/// Adds a JSON string. It copies the runs between special characters. True if all bytes are ASCII.
pub fn write_string(text: &[u8], out: &mut Vec<u8>) -> bool {
    out.reserve(text.len() + 2);
    out.push(b'"');
    let (mut start, mut at, mut all) = (0, 0, 0u64);
    while let Some(bytes) = text.get(at..).and_then(<[u8]>::first_chunk::<8>) {
        let eight = u64::from_le_bytes(*bytes);
        all |= eight;
        let special = special_bytes(eight);
        if special == 0 {
            at += 8;
            continue;
        }
        at += (special.trailing_zeros() / 8) as usize;
        out.extend_from_slice(&text[start..at]);
        write_escape(text[at], out);
        at += 1;
        start = at;
    }
    for (i, &c) in text.iter().enumerate().skip(at) {
        all |= c as u64;
        if c < b' ' || c == b'"' || c == b'\\' {
            out.extend_from_slice(&text[start..i]);
            write_escape(c, out);
            start = i + 1;
        }
    }
    out.extend_from_slice(&text[start..]);
    out.push(b'"');
    all & HIGH_BITS == 0
}

fn write_escape(c: u8, out: &mut Vec<u8>) {
    match c {
        b'"' | b'\\' => out.extend_from_slice(&[b'\\', c]),
        b'\n' => out.extend_from_slice(b"\\n"),
        b'\r' => out.extend_from_slice(b"\\r"),
        b'\t' => out.extend_from_slice(b"\\t"),
        8 => out.extend_from_slice(b"\\b"),
        12 => out.extend_from_slice(b"\\f"),
        _ => out.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

    fn plain(text: &[u8]) -> Vec<u8> {
        let mut out = vec![b'"'];
        for &c in text {
            if c < b' ' || c == b'"' || c == b'\\' { write_escape(c, &mut out) } else { out.push(c) }
        }
        out.push(b'"');
        out
    }

    #[test]
    fn strings_with_escapes_at_each_place() {
        let mut random = Random::new(1);
        let letters = b"abcdefghijklmnop !#[]\x7f\"\\\n\x01\xc3";
        for _ in 0..5000 {
            let len = random.below(40);
            let rare = random.below(3) == 0;
            let end = if rare { letters.len() } else { 20 };
            let text: Vec<u8> = (0..len).map(|_| letters[random.below(end as u32) as usize]).collect();
            let mut out = Vec::new();
            assert_eq!(write_string(&text, &mut out), text.is_ascii());
            assert_eq!(out, plain(&text));
        }
    }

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
