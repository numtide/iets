//! What the helpers did that Nix does in an order, before the evaluation needed it.
//!
//! Nix writes an object, prints a message and makes a symbol when it evaluates the expression for it. A helper can evaluate an
//! expression that Nix never evaluates, or evaluates later. So a helper only notes these effects. They happen when the main
//! thread uses a value whose evaluation had them. The main thread uses each value where Nix evaluates it first, so the effects
//! have the order of Nix.
//!
//! Each helper has a log of its effects, and of the values with effects that it used. The part of the log that belongs to one
//! thunk is a span. The state of the thunk has its number in place of the height: see `height.rs`.
//!
//! A helper does not know in which order Nix goes through a set. So it notes the names of such a walk with the effects of each
//! one, and the main thread puts them in order: see `Vm::walk_ahead`.

use std::sync::Arc;
use std::time::Instant;

use crate::ahead;
use crate::builtins::messages::Kept;
use crate::effects::{Effect, Needed, Rare, Span, Step, Table, Walk};
use crate::error::Failed;
use crate::vm::Vm;
use crate::word::{BodyId, FileId, Sym};

/// The places of `Early::known`.
const KNOWN: usize = 1 << 9;

/// The fields of `Vm` for this module.
pub(crate) struct Early {
    table: Arc<Table>,
    /// The length of the own log.
    pub(crate) size: u32,
    /// The length when the thunk that runs now started.
    pub(crate) start: u32,
    /// The effects before this place perhaps do not count for what runs now.
    last: u32,
    /// The last own span with its number.
    last_span: Option<(u32, Span)>,
    /// The number of the next own span, and the end of its chunk.
    next: u32,
    end: u32,
    /// Spans that this helper has used.
    known: Box<[Known; KNOWN]>,
    /// The end of the last own effect that has a message, perhaps in a span.
    said: u32,
    /// What the main thread still has to look at: a log, and a part of it.
    waiting: Vec<(u32, u32, u32)>,
    /// `Table::sweeps` when this thread looked last.
    sweeps: u32,
}

#[derive(Clone, Copy, Default)]
struct Known {
    /// The number and 1.
    span: u32,
    height: u32,
    /// Where the own log has it, or `u32::MAX` after the main thread has used it.
    place: u32,
}

impl Early {
    pub(crate) fn new() -> Early {
        Early::with(Arc::new(Table::new()))
    }

    /// For a helper thread. One with the same number can have been there before.
    pub(crate) fn again(&self, helper: u32) -> Early {
        let size = self.table.size(helper);
        Early { size, sweeps: self.table.sweeps(), ..Early::with(self.table.clone()) }
    }

    fn with(table: Arc<Table>) -> Early {
        Early {
            table,
            size: 0,
            start: 0,
            last: 0,
            last_span: None,
            next: 0,
            end: 0,
            known: Box::new([Known::default(); KNOWN]),
            said: 0,
            waiting: Vec::new(),
            sweeps: 0,
        }
    }

    pub(crate) fn table(&self) -> &Table {
        &self.table
    }

    /// For a collection that looks for what nobody needs: the numbers of the spans in the states of live thunks.
    pub(crate) fn sweep(&mut self, live: impl IntoIterator<Item = u32>) {
        debug_assert!(self.waiting.is_empty(), "no collection comes while the main thread uses a span");
        let mut needed = Needed::new(&self.table);
        live.into_iter().for_each(|number| needed.add(number));
        needed.sweep();
        self.forget_before_sweep();
    }

    /// The numbers of spans from before a sweep can be those of others now.
    pub(crate) fn forget_before_sweep(&mut self) {
        let sweeps = self.table.sweeps();
        if self.sweeps != sweeps {
            self.sweeps = sweeps;
            (self.next, self.end, self.last_span) = (0, 0, None);
            self.known.fill(Known::default());
        }
    }

    fn new_span(&mut self, span: Span) -> Option<u32> {
        if self.next == self.end {
            let numbers = self.table.new_spans(span.helper)?;
            (self.next, self.end) = (numbers.start, numbers.end);
        }
        let number = self.next;
        self.table.set_span(number, span);
        self.next += 1;
        Some(number)
    }

    /// A helper begins with another cell.
    pub(crate) fn start_task(&mut self) {
        (self.start, self.last) = (self.size, self.size);
    }
}

impl Vm {
    /// In a pause: see `Table::shorten`.
    pub(crate) fn shorten_logs(&mut self) {
        self.early.table.shorten();
    }

    /// The numbers of the spans and of the effects, for the tests.
    pub fn effects_of_helpers(&self) -> (usize, usize) {
        self.early.table.counts()
    }

    fn note_effect(&mut self, effect: Effect) {
        if self.early.table.write(self.par.me, self.early.size, effect) {
            self.early.size += 1;
            self.early.table.set_size(self.par.me, self.early.size);
        } else {
            self.stop();
        }
    }

    fn note_rare(&mut self, rare: Rare) {
        let number = self.early.table.add_rare(self.par.me, rare);
        self.note_effect(Effect::Rare(number));
    }

    /// This helper would print a message. Its text is work ahead, too.
    pub(crate) fn keep_message(&mut self, message: Kept) {
        ahead::note_made(message.bytes(), self.heap.root);
        self.note_rare(Rare::Message(message));
        self.early.said = self.early.size;
    }

    /// This helper made a name that the main thread does not know yet, or one that Nix makes again.
    pub(crate) fn note_name_ahead(&mut self, name: Sym) {
        self.note_effect(Effect::Name(name));
    }

    pub(crate) fn note_file_ahead(&mut self, file: FileId) {
        self.note_effect(Effect::File(file));
    }

    pub(crate) fn note_folder_ahead(&mut self, names: Box<[Sym]>) {
        self.note_rare(Rare::Folder(names));
    }

    pub(crate) fn note_function_ahead(&mut self, function: BodyId, name: Sym) {
        self.note_rare(Rare::Function(function, name));
    }

    /// The evaluation that runs now needs a store object that this evaluator made.
    pub(crate) fn use_object(&mut self, path: Sym) {
        if !self.is_kept_by_host(path) {
            return;
        }
        if self.is_helper() {
            self.note_effect(Effect::Object(path));
        } else {
            self.need_object(path);
        }
    }

    /// For an object that a value of this thread names. Its use is known already, but without it the store would get an object
    /// whose references are absent.
    pub(crate) fn expect_used(&mut self, path: Sym) {
        if !self.is_helper() && self.is_kept_by_host(path) {
            debug_assert!(
                false,
                "a value was used without `use_early`: {}",
                String::from_utf8_lossy(self.syms.text(path))
            );
            self.need_object(path);
        }
    }

    /// A helper goes through names in an order that is perhaps not that of Nix. The result of `step` is whether Nix goes on after
    /// this name.
    ///
    /// Nix does not come to the steps after its last one. So the result is that of Nix only if all last steps have the same one:
    /// no error, or errors that the same `tryEval` catches. Else this helper gives up.
    pub(crate) fn walk_ahead(
        &mut self,
        names: &[Sym],
        step: impl FnMut(&mut Vm, usize) -> Result<bool, Failed>,
    ) -> Result<(), Failed> {
        let first = self.early.size;
        // The place for the walk.
        self.note_effect(Effect::Used(1));
        let mut steps = Vec::new();
        let result = self.guess(|vm| vm.do_steps(names, step, &mut steps));
        if self.par.stopped {
            return Err(Failed);
        }
        let end = self.early.size;
        if end == first + 1 {
            self.early.size = first;
            self.early.table.set_size(self.par.me, first);
        } else {
            let number = self.early.table.add_rare(self.par.me, Rare::Walk(Walk { steps, end }));
            self.early.table.replace(self.par.me, first, Effect::Rare(number));
        }
        self.early.last = self.early.size;
        result
    }

    fn do_steps(
        &mut self,
        names: &[Sym],
        mut step: impl FnMut(&mut Vm, usize) -> Result<bool, Failed>,
        steps: &mut Vec<Step>,
    ) -> Result<(), Failed> {
        let (mut has_end, mut error) = (false, None);
        let (begin, known) = (Instant::now(), self.par.team.useless());
        let mut first_end = None;
        for (i, &name) in names.iter().enumerate() {
            let start = self.early.size;
            // A value that two steps use counts in both.
            self.early.last = start;
            let result = step(self, i);
            let is_last = match result {
                Ok(goes_on) => !goes_on,
                Err(Failed) if self.par.stopped || !self.is_caught() => return Err(Failed),
                Err(Failed) => true,
            };
            has_end |= result == Ok(false);
            if is_last && first_end.is_none() {
                first_end = Some(Instant::now());
            }
            if result.is_err() && error.is_none() {
                error = Some(self.error.set_aside());
            }
            let end = self.early.size;
            if is_last || start != end {
                steps.push(Step { name, start, end, is_last });
            }
        }
        if let Some(first_end) = first_end {
            // The order here is mostly that of Nix.
            self.par.team.note_useless(known, (first_end - begin) / 4 + first_end.elapsed());
        }
        match error {
            None => Ok(()),
            Some(waiting) => {
                self.error.resume(waiting);
                if has_end {
                    self.stop();
                }
                Err(Failed)
            }
        }
    }

    /// This helper has looked at values that Nix perhaps does not use here. So these uses since `start` do not count. The result is
    /// whether there were any.
    pub(crate) fn forget_effects(&mut self, start: u32) -> bool {
        let end = self.early.size;
        if start == end {
            return false;
        }
        self.early.table.replace(self.par.me, start, Effect::Used(end - start));
        self.early.last = end;
        true
    }

    /// The first effect of this part of a log that the main thread perhaps has not done. Without one, it is not before `end`.
    fn first_open(&self, helper: u32, mut start: u32, end: u32) -> u32 {
        let table = &self.early.table;
        while start < end {
            start += match table.effect(helper, start) {
                Effect::Used(count) => count,
                Effect::Span(number) if table.is_used(table.span(number)) => 1,
                Effect::Name(name) if self.ranks.has_in_log(name) => 1,
                Effect::File(file) if self.is_file_noted(file) => 1,
                _ => break,
            };
        }
        start
    }

    /// A helper ends a thunk that has effects, perhaps only some that do not count. The result is the number of its span, if it needs
    /// one.
    pub(crate) fn end_span(&mut self, mut start: u32, height: u32) -> Result<Option<u32>, Failed> {
        let (helper, end) = (self.par.me, self.early.size);
        let has_message = self.early.said > start;
        // To look if the main thread has done the others costs more than it helps: that is so for one span of 100,000.
        while start < end
            && let Effect::Used(count) = self.early.table.effect(helper, start)
        {
            start += count;
        }
        if start >= end {
            return Ok(None);
        }
        let span = Span { helper, start, end, height, has_message };
        if let Some((number, last)) = self.early.last_span
            && last == span
        {
            return Ok(Some(number));
        }
        let Some(number) = self.early.new_span(span) else {
            // What the helpers do would be lost. After a sweep, they go on.
            self.par.team.need_no_help();
            self.stop();
            return Err(Failed);
        };
        self.early.last_span = Some((number, span));
        Ok(Some(number))
    }

    /// A thunk of this helper failed. If there was a message, no `tryEval` may catch the error: the thunk runs again if somebody
    /// needs it. Then it gives the message again, or makes the value again that gives it.
    pub(crate) fn lose_span(&mut self, start: u32) {
        self.par.has_skipped |= self.early.said > start;
    }

    /// The use of a value whose evaluation had this span. The result is the height.
    pub(crate) fn use_span(&mut self, number: u32) -> u32 {
        let at = number as usize % KNOWN;
        let known = self.early.known[at];
        if known.span == number + 1 && known.place >= self.early.last.max(self.early.start) {
            return known.height;
        }
        let span = self.early.table.span(number);
        let is_used = self.early.table.is_used(span);
        if !is_used && !self.is_helper() {
            self.need_span(span);
        }
        let place = if is_used || !self.is_helper() { u32::MAX } else { self.early.size };
        self.early.known[at] = Known { span: number + 1, height: span.height, place };
        if place != u32::MAX {
            self.note_effect(Effect::Span(number));
            if span.has_message {
                self.early.said = self.early.size;
            }
        }
        span.height
    }

    #[inline(never)]
    fn need_span(&mut self, Span { helper, start, end, .. }: Span) {
        self.early.waiting.push((helper, start, end));
        while let Some((mut helper, mut start, mut end)) = self.early.waiting.pop() {
            while start < end {
                let effect = self.early.table.take(helper, start, end - start);
                start += 1;
                match effect {
                    Effect::Used(count) => start += count - 1,
                    Effect::Name(name) => _ = self.note_name(name),
                    Effect::Span(number) => {
                        let span = self.early.table.span(number);
                        if !self.early.table.is_used(span) {
                            self.early.waiting.push((helper, start, end));
                            (helper, start, end) = (span.helper, span.start, span.end);
                        }
                    }
                    // These can need more effects.
                    Effect::Object(path) => {
                        self.early.waiting.push((helper, start, end));
                        self.need_object(path);
                        break;
                    }
                    Effect::File(file) => {
                        self.early.waiting.push((helper, start, end));
                        self.note_file(file);
                        break;
                    }
                    Effect::Rare(number) => {
                        self.need_rare((helper, start, end), number);
                        break;
                    }
                }
            }
        }
    }

    /// `rest` is what comes after it in the log.
    fn need_rare(&mut self, rest: (u32, u32, u32), number: u32) {
        let (helper, _, end) = rest;
        let rare = self.early.table.take_rare(helper, number);
        let Some(Rare::Walk(Walk { mut steps, end: end_of_walk })) = rare else {
            self.early.waiting.push(rest);
            return match rare {
                Some(Rare::Message(message)) => self.say_kept(&message),
                Some(Rare::Folder(names)) => self.note_folder(names),
                Some(Rare::Function(function, name)) => self.name_function(function, name),
                Some(Rare::Walk(_)) | None => {}
            };
        };
        self.early.waiting.push((helper, end_of_walk, end));
        // The search for the order can read all files, and most walks have nothing new.
        let mut is_any_open = false;
        steps.retain(|step| {
            let is_open = self.first_open(helper, step.start, step.end) < step.end;
            is_any_open |= is_open;
            if !is_open
                && !self.early.table.is_used(Span { helper, start: step.start, end: step.end, ..Span::default() })
            {
                self.early.waiting.push((helper, step.start, step.end));
            }
            is_open || step.is_last
        });
        if !is_any_open {
            return;
        }
        self.put_in_order(&mut steps, |step| step.name);
        let last = steps.iter().position(|step| step.is_last).map_or(steps.len(), |last| last + 1);
        self.early.waiting.extend(steps[..last].iter().rev().map(|step| (helper, step.start, step.end)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effects::CHUNK;
    use crate::testing::{many, vm_with};
    use crate::vm::Options;

    /// The walk gives its place in the log back. A pause before the next effect may not take that place for the end of a part.
    #[test]
    fn a_pause_after_a_walk_without_effects() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let mut helper = vm.for_helper(1).expect("a helper");
        let last = CHUNK as u32 - 1;
        (0..last).for_each(|name| helper.note_effect(Effect::Name(name)));
        (10..last).for_each(|at| _ = vm.early.table.take(1, at, last - at));
        assert_eq!(helper.walk_ahead(&[1, 2], |_, _| Ok(true)), Ok(()));
        vm.shorten_logs();
        helper.note_effect(Effect::Name(last));
        let found = [0, 9, last].map(|at| vm.early.table.effect(1, at));
        assert_eq!(found, [0, 9, last].map(Effect::Name));
    }
}
