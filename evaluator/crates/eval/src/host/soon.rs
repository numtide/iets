//! `soon`: what the host will ask for. These values are results as those of `par/results.rs`, but the main thread comes to the next
//! one when a question has its number.

use std::collections::VecDeque;

use native::host::layout::{Question, need};

use super::Vm;
use crate::par::How;
use crate::word::*;

/// A question can leave some of them out. It looks at so many.
const MOST_LEFT_OUT: usize = 64;

/// The words are roots. Without helpers, there is nothing.
#[derive(Default)]
pub(super) struct Soon {
    /// The cells for the helpers.
    list: Option<Word>,
    values: Vec<Word>,
    /// The next one that the main thread comes to.
    next: usize,
    /// Counts for the tests.
    pub count: u64,
}

impl Soon {
    pub fn is_open(&self) -> bool {
        self.list.is_some()
    }

    pub fn words(&mut self) -> impl Iterator<Item = &mut Word> {
        self.list.iter_mut().chain(&mut self.values)
    }
}

impl Vm {
    pub(super) fn begin_soon(&mut self, question: &Question) {
        self.end_soon();
        if !crate::par::is_on() {
            return;
        }
        let soon = question.soon();
        let (mut values, mut cells) = (Vec::with_capacity(soon.values.len()), Vec::with_capacity(soon.values.len()));
        for item in soon.values {
            // SAFETY: an argument stays until the end of the question.
            let names = item.names().iter().map(|name| self.syms.intern(unsafe { name.bytes() }));
            let mut names: VecDeque<Sym> = names.collect();
            let mut value = self.host.own.word(item.value);
            // The questions are about the last cell that is there.
            while let Some(&name) = names.front()
                && let Some(set) = self.heap.settled(value).filter(|&set| self.is_set(set))
                && let Some(cell) = self.get(set, name)
            {
                value = cell;
                names.pop_front();
            }
            values.push(value);
            let names: Vec<Word> = names.into_iter().map(sym_word).collect();
            cells.push(match names.is_empty() {
                true => value,
                false => {
                    let names = self.heap.list(&names);
                    self.thunk_ahead("aheadPart", &[names, value])
                }
            });
        }
        let list = self.heap.list(&cells);
        self.host.soon.list = Some(list);
        self.host.soon.values = values;
        self.host.soon.count += cells.len() as u64;
        self.set_calls_before(question.depth);
        self.offer_results(
            list,
            match soon.need {
                need::DERIVATION => How::Text,
                need::JSON => How::Json,
                _ => How::Value,
            },
        );
    }

    pub(super) fn end_soon(&mut self) {
        if self.host.soon.list.is_some() {
            self.close_results();
            (self.host.soon.list, self.host.soon.next) = (None, 0);
            self.host.soon.values.clear();
        }
    }

    /// Before a question about a value of the host. Nothing but the tables has words. False if it is none of these values.
    pub(super) fn pass_soon(&mut self, question: &Question) -> bool {
        let Some(list) = self.host.soon.list else { return false };
        let (value, next) = (self.host.own.word(question.id), self.host.soon.next);
        // A collection puts a value in the place of its cell.
        let value = self.heap.done(value).unwrap_or(value);
        let is_it = |&other: &Word| other == value || self.heap.done(other) == Some(value);
        let place = self.host.soon.values[next..].iter().take(MOST_LEFT_OUT).position(is_it);
        if let Some(place) = place {
            self.host.soon.next = next + place + 1;
            self.pass_result(list, (next + place) as u32);
        }
        place.is_some()
    }
}
