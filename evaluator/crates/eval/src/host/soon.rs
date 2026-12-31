//! `soon`: what the host will ask for. These values are results as those of `par/results.rs`, but the main thread comes to the next
//! one when a question has its number.
//!
//! With `EC_NEED_SMALL`, they are an ordinary task that comes before all others, and the main thread does not look at the results: it
//! finds the cells done, or evaluates them itself.

use std::collections::VecDeque;

use native::host::layout::{Question, SoonFor, Text, need};

use super::Vm;
use crate::ahead;
use crate::error::Failed;
use crate::par::{self, How, Task};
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
    /// Helpers perhaps have some of `EC_NEED_SMALL`.
    has_small: bool,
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
        let soon = question.soon();
        self.set_calls_before(question.depth);
        if soon.need == need::SMALL {
            return self.begin_small(soon);
        }
        self.end_soon();
        if !par::is_on() {
            return;
        }
        let (mut values, mut cells) = (Vec::with_capacity(soon.values.len()), Vec::with_capacity(soon.values.len()));
        for item in soon.values {
            let mut names: VecDeque<Sym> =
                item.paths().first().map_or_else(VecDeque::new, |path| self.names_of(path).into());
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
        self.offer_results(
            list,
            match soon.need {
                need::DERIVATION => How::Text,
                need::JSON => How::Json,
                _ => How::Value,
            },
        );
    }

    fn names_of(&mut self, path: &Text) -> Vec<Sym> {
        // SAFETY: an argument stays until the end of the question.
        let path = unsafe { path.bytes() };
        path.split(|&c| c == 0).map(|name| self.syms.intern(name)).collect()
    }

    fn begin_small(&mut self, soon: &SoonFor) {
        if !par::is_on() {
            return;
        }
        let mut cells = Vec::with_capacity(soon.values.len());
        // Nearly always, all values have the same paths.
        let mut known: Option<(*const Text, Word)> = None;
        for item in soon.values {
            let cell = self.host.own.word(item.value);
            let is_needed = match self.heap.settled(cell) {
                None => true,
                Some(value) => item.path_count > 0 && self.is_set(value),
            };
            if !is_needed {
                continue;
            }
            let paths = match known {
                Some((place, paths)) if place == item.paths && self.length(paths) == item.path_count => paths,
                _ => {
                    let paths: Vec<Word> = item.paths().iter().map(|path| self.list_of_names(path)).collect();
                    self.heap.list(&paths)
                }
            };
            known = Some((item.paths, paths));
            cells.push(self.thunk_ahead("aheadParts", &[cell, paths]));
        }
        self.host.soon.count += cells.len() as u64;
        let list = self.heap.list(&cells);
        self.offer_first(Task { is_kept: true, ..Task::new(How::Value, list, 0..cells.len() as u32) });
        self.host.soon.has_small = true;
    }

    fn list_of_names(&mut self, path: &Text) -> Word {
        let names: Vec<Word> = self.names_of(path).into_iter().map(sym_word).collect();
        self.heap.list(&names)
    }

    /// Before a question: if the helpers have ended what they had of `EC_NEED_SMALL`, what they are ahead does not count any more.
    pub(super) fn look_at_small(&mut self) {
        self.host.soon.has_small = self.host.soon.has_small && !self.par.team.is_idle();
        if !self.host.soon.has_small {
            ahead::use_all();
        }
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

/// Evaluates a cell and some attributes of its value, as the host does it. The first error ends this.
pub(crate) fn parts_ahead(vm: &mut Vm, cell: Word, paths: Word) -> Result<(), Failed> {
    let whole = vm.forced(cell)?;
    for i in 0..vm.length(paths) {
        let path = vm.heap.item(paths, i);
        let mut value = whole;
        for k in 0..vm.length(path) {
            if !vm.is_set(value) {
                break;
            }
            let Some(part) = vm.get(value, word_sym(vm.heap.item(path, k))) else { break };
            value = vm.forced(part)?;
            vm.par.asked_part = part;
        }
    }
    Ok(())
}
