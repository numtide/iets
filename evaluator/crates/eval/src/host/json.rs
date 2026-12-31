//! `json`: a value as the text of `printValueAsJSON`.

use native::host::layout::{self, Json, Question};

use super::Vm;
use crate::ahead::SMALL;
use crate::ctx::Union;
use crate::error::{Class, Failed, INTERRUPTED, Place};
use crate::escape::{write_integer, write_json_string};
use crate::json::float_text;
use crate::sym;
use crate::word::*;

/// The values in a text that the asking thread makes itself. Another thread needs more time to answer than for so many.
const MOST_QUICK: u32 = 64;

#[derive(Default)]
pub(super) struct JsonState {
    /// Whether the innermost question is one of these.
    pub is_asked: bool,
    /// It ends with `EC_NOT_MINE`.
    pub is_for_host: bool,
    /// Counts for the tests.
    pub count: u64,
    pub refused: u64,
}

impl Vm {
    pub(super) fn json_of(&mut self, question: &Question, asker: Place) -> Result<Word, Failed> {
        self.host.json.count += 1;
        self.host.json.is_for_host = false;
        let cell = self.host.own.word(question.id);
        if question.json().flags & layout::json::META != 0 {
            let mut text = Vec::new();
            let is_written = self.write_meta(cell, &mut text);
            self.host.json.is_for_host = !matches!(is_written, Ok(true));
            is_written?;
            self.answer_json(question, text, &Union::default(), Vec::new());
            return Ok(NULL);
        }
        let copy = question.json().flags & layout::json::COPY != 0;
        let (mut text, mut contexts) = (Vec::new(), Union::default());
        let wrong = self.json_for_host(cell, copy, asker, &mut text, &mut contexts).inspect_err(|_| {
            self.host.json.is_for_host |= self.error.library_text().is_some();
        })?;
        self.answer_json(question, text, &contexts, wrong);
        Ok(NULL)
    }

    pub(crate) fn is_nested_question(&self) -> bool {
        self.host.nested != 0
    }

    /// The host has said what it needs, so the outermost results are not in this question.
    pub(crate) fn has_soon(&self) -> bool {
        self.host.soon.is_open()
    }

    fn answer_json(&mut self, question: &Question, text: Vec<u8>, contexts: &Union, wrong: Vec<u8>) {
        let context = self.ctxs.union(contexts);
        let contexts = self.context_texts(context);
        question.answer_json(Json { text, contexts, wrong });
    }

    /// For the asking thread: answers if the value is small and needs no evaluation.
    pub(super) fn settled_json(&mut self, question: &Question) -> bool {
        let is_meta = question.json().flags & layout::json::META != 0;
        if is_meta || question.depth + MOST_QUICK > self.options.max_call_depth {
            return false;
        }
        let (mut text, mut contexts, mut left) = (Vec::new(), Union::default(), MOST_QUICK);
        let cell = self.host.own.word(question.id);
        if !self.write_settled(cell, &mut text, &mut contexts, &mut left) {
            return false;
        }
        self.host.json.count += 1;
        self.answer_json(question, text, &contexts, Vec::new());
        true
    }

    /// False if `json_for_host` must do it.
    fn write_settled(&mut self, cell: Word, out: &mut Vec<u8>, contexts: &mut Union, left: &mut u32) -> bool {
        let Some(v) = self.heap.settled(cell).filter(|_| *left > 0) else { return false };
        *left -= 1;
        if let Some((text, context)) = self.heap.str(&self.syms, v) {
            contexts.add(context);
            return text.len() < SMALL && (write_json_string(text, out) || std::str::from_utf8(text).is_ok());
        }
        if self.heap.is_list(v) {
            let count = self.length(v);
            out.push(b'[');
            for i in 0..count {
                if i > 0 {
                    out.push(b',');
                }
                if !self.write_settled(self.heap.item(v, i), out, contexts, left) {
                    return false;
                }
            }
            out.push(b']');
            return true;
        }
        if self.is_set(v) {
            return self.write_settled_set(v, out, contexts, left);
        }
        match v {
            NULL => out.extend_from_slice(b"null"),
            TRUE => out.extend_from_slice(b"true"),
            FALSE => out.extend_from_slice(b"false"),
            _ => match (self.heap.as_int(v), self.heap.as_float(v)) {
                (Some(i), _) => write_integer(i, out),
                (_, Some(f)) => out.extend_from_slice(float_text(f).as_bytes()),
                _ => return false,
            },
        }
        true
    }

    fn write_settled_set(&mut self, set: Word, out: &mut Vec<u8>, contexts: &mut Union, left: &mut u32) -> bool {
        let count = self.set_size(set);
        let has_text = [sym::TO_STRING, sym::OUT_PATH].iter().any(|&name| self.get_known(set, name).is_some());
        if has_text || count > *left {
            return false;
        }
        let shape = self.shape_of(set);
        out.push(b'{');
        for k in 0..count {
            let (name, cell) = self.nth_by_name(set, shape, k);
            if k > 0 {
                out.push(b',');
            }
            let name = self.syms.text(name);
            if !write_json_string(name, out) && std::str::from_utf8(name).is_err() {
                return false;
            }
            out.push(b':');
            if !self.write_settled(cell, out, contexts, left) {
                return false;
            }
        }
        out.push(b'}');
        true
    }

    /// If only the host can show a value in a JSON text, it makes the text. Nobody catches this error.
    pub(super) fn leave_json_to_host(&mut self) -> Option<Failed> {
        if !self.host.json.is_asked {
            return None;
        }
        self.host.json.is_for_host = true;
        Some(self.failed(Class::Interrupted, INTERRUPTED))
    }
}
