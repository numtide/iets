//! What the tables know about words.
//!
//! `move_tables` names each field of `Vm`, so a new one does not compile until somebody says here what it has. The collection, the
//! way back to an older heap and the check of a debug build all use this function.
//!
//! | Who has words                              | Who renews them or forgets them                                     |
//! |--------------------------------------------|---------------------------------------------------------------------|
//! | The stacks and the registers of `run`      | roots of `collect`; the same as before at the way back              |
//! | Native code                                | the fence; `safe_point`; `Vm::keeping` for an origin                |
//! | `files.cells`, `drvs.words`                | roots; `renew_cells` and `forget_derivations` at the way back       |
//! | The attributes of derivations              | the same, or `Drvs::move_attributes` if the text can be lost        |
//! | The attributes in `Drvs::first`            | always `Drvs::move_attributes`; `forget_derivations`                |
//! | `Collector::handles`                       | roots; `can_go_back` looks at them                                  |
//! | The numbers of a host, and what it said     | roots (`HostState::words`); with a host there is no way back        |
//! | `Collector::floor` and `Machine::starts`   | nothing before a fence moves; `can_go_back` looks at `floor`        |
//! | `Collector::copy`                          | `collect` drops it if it moves something that the copy has          |
//! | All others                                 | `move_tables`                                                       |
//! | A helper                                   | nothing runs in a pause; its `ByWord` goes away with its part of the heap; `forget_before_pause` |
//!
//! The numbers of shapes, origins and errors have the same rule: a collection frees those that nothing in the heap, in the code or in
//! the tables has. Native code can have those that are older than its `run` (`Births`). An error that waits is in `Errors::waiting`.
//!
//! | Who has them besides                       | Who renews them or forgets them                                     |
//! |--------------------------------------------|---------------------------------------------------------------------|
//! | Plans of `//`, removals, unions            | `Shapes::free_unused` forgets all of them                           |
//! | Plans of patterns                          | `SlowState::forget_plans`                                           |
//! | `Ranks`                                    | its shapes are roots                                                |
//! | `par.failed`, `par.caught_before`          | an entry goes away with its thunk; it is no root                    |
//! | A helper                                   | `forget_before_pause`: its own errors, and what it knows about plans |

use super::*;

impl Vm {
    /// `renew` gives the new word of what is live. It can be the same one.
    pub(super) fn move_tables(&mut self, renew: &dyn Fn(Word) -> Option<Word>) {
        let Vm {
            aliases,
            error,
            heap,
            origins,
            par,
            shapes,
            // See above.
            collector: _,
            drvs: _,
            files: _,
            machine: _,
            // Each collection has the comparisons that run as roots. The other words are not there while something is forced.
            ops: _,
            host,
            // The words in the code are for objects outside of the heap, or from before `floor`.
            code: _,
            generator: _,
            // They have no words. An origin or a shape keeps its number while something live has it.
            checks: _,
            ctxs: _,
            depth: _,
            drafts: _,
            early: _,
            flakes: _,
            heights: _,
            images: _,
            options: _,
            parser: _,
            printer: _,
            ranks: _,
            regexes: _,
            sets: _,
            slow: _,
            syms: _,
            texts: _,
        } = self;
        host.move_words(renew);
        heap.by_word.move_words(renew);
        shapes.forget_lists();
        origins.move_lists(renew);
        aliases.move_words(renew);
        par.team.move_words(renew);
        par.failed.retain_mut(|failure| renew(failure.thunk).map(|thunk| failure.thunk = thunk).is_some());
        par.caught_before.retain_mut(|(thunk, _)| renew(*thunk).map(|new| *thunk = new).is_some());
        error.move_words(renew);
    }

    /// All words of the tables.
    #[cfg(debug_assertions)]
    pub(super) fn words_of_tables(&mut self) -> Vec<Word> {
        let words = std::cell::RefCell::new(Vec::new());
        self.move_tables(&|word| {
            words.borrow_mut().push(word);
            Some(word)
        });
        let mut words = words.into_inner();
        let Vm { collector, drvs, files, ops, host, par, .. } = self;
        let kept =
            collector.handles.words().chain(&mut collector.kept).chain(host.words()).chain(par.team.kept_words());
        words.extend(files.cells().chain(kept).map(|word| *word));
        words.extend(drvs.all_words());
        words.extend(ops.words_before_fence());
        words
    }

    /// Calls `f`, which has a safe point of its own if a `Caller` goes to it. The place stays good until the end.
    #[inline(always)]
    pub(crate) fn keeping<T>(&mut self, place: Place, f: impl FnOnce(&mut Vm) -> T) -> T {
        self.collector.places.push(place);
        let result = f(self);
        self.collector.places.pop();
        result
    }
}
