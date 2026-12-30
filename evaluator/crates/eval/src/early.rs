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

use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::builtins::messages::Kept;
use crate::error::Failed;
use crate::par::MAX_THREADS;
use crate::vm::Vm;
use crate::word::{BodyId, FileId, Sym};

/// The spans of one helper are in chunks, so that the others can read them without a lock.
const CHUNK: usize = 1 << 13;
const MOST_CHUNKS: usize = 1 << 12;
/// The places of `Early::known`.
const KNOWN: usize = 1 << 8;

#[derive(Clone, Copy)]
enum Effect {
    /// The host keeps this object.
    Object(Sym),
    Span(u32),
    /// The end of the span with this number, which began in the same log.
    End(u32),
    Name(Sym),
    File(FileId),
    /// The number of a `Rare`.
    Rare(u32),
    /// The main thread has used everything from here to this place.
    Used(u32),
}

/// An effect that needs more room.
pub(crate) enum Rare {
    Message(Kept),
    /// `readDir` made these names, in the order of their bytes.
    Folder(Box<[Sym]>),
    /// The last name of a function: see `dynamic_function.rs`.
    Function(BodyId, Sym),
    Walk(Walk),
}

/// A walk through some names in an order that the helper did not know.
pub(crate) struct Walk {
    steps: Vec<Step>,
    /// The end of the last one in the log.
    end: u32,
}

struct Step {
    name: Sym,
    start: u32,
    end: u32,
    /// Nix does not go on after this one.
    is_last: bool,
}

#[derive(Default)]
struct Log {
    effects: Vec<Effect>,
    rare: Vec<Option<Rare>>,
}

#[derive(Clone, Copy, Default)]
struct Span {
    helper: u32,
    start: u32,
    end: u32,
    height: u32,
}

/// The height of a span has this bit if the main thread has used all of it. Then nobody has to note another use.
const IS_USED: u32 = 1;

struct Table {
    logs: Vec<Mutex<Log>>,
    chunks: Vec<AtomicPtr<Span>>,
    chunk_count: AtomicU32,
    /// The memory of the chunks.
    memory: Mutex<Vec<Vec<Span>>>,
}

// SAFETY: a span is written before anybody gets its number. After this, only `IS_USED` changes.
unsafe impl Send for Table {}
unsafe impl Sync for Table {}

impl Table {
    fn log(&self, helper: u32) -> MutexGuard<'_, Log> {
        self.logs[helper as usize].lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn span(&self, number: u32) -> Span {
        let (chunk, place) = (number as usize / CHUNK, number as usize % CHUNK);
        // SAFETY: the number is that of a span, so its chunk is there.
        unsafe {
            let span = self.chunks[chunk].load(Ordering::Acquire).add(place);
            let height = AtomicU32::from_ptr(&raw mut (*span).height).load(Ordering::Relaxed);
            Span { helper: (*span).helper, start: (*span).start, end: (*span).end, height }
        }
    }

    fn note_used(&self, number: u32) {
        let (chunk, place) = (number as usize / CHUNK, number as usize % CHUNK);
        // SAFETY: as in `span`.
        unsafe {
            let span = self.chunks[chunk].load(Ordering::Acquire).add(place);
            AtomicU32::from_ptr(&raw mut (*span).height).fetch_or(IS_USED, Ordering::Relaxed);
        }
    }
}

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
    /// Spans, and where the own log has them.
    known: Vec<(u32, u32)>,
    /// The places of the messages in the own log whose thunk still runs.
    messages: Vec<u32>,
    /// What the main thread still has to look at: a log, and a part of it.
    waiting: Vec<(u32, u32, u32)>,
}

impl Early {
    pub(crate) fn new() -> Early {
        Early::with(Arc::new(Table {
            logs: (0..MAX_THREADS).map(|_| Mutex::default()).collect(),
            chunks: (0..MOST_CHUNKS).map(|_| AtomicPtr::default()).collect(),
            chunk_count: AtomicU32::new(0),
            memory: Mutex::default(),
        }))
    }

    /// For a helper thread. One with the same number can have been there before.
    pub(crate) fn again(&self, helper: u32) -> Early {
        let size = self.table.log(helper).effects.len() as u32;
        Early { size, ..Early::with(self.table.clone()) }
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
            known: vec![(0, 0); KNOWN],
            messages: Vec::new(),
            waiting: Vec::new(),
        }
    }

    fn new_span(&mut self, span: Span) -> Option<u32> {
        if self.next == self.end {
            let chunk = self.table.chunk_count.fetch_add(1, Ordering::Relaxed);
            let place = self.table.chunks.get(chunk as usize)?;
            let mut spans = vec![Span::default(); CHUNK];
            place.store(spans.as_mut_ptr(), Ordering::Release);
            self.table.memory.lock().unwrap_or_else(PoisonError::into_inner).push(spans);
            self.next = chunk * CHUNK as u32;
            self.end = self.next + CHUNK as u32;
        }
        let number = self.next;
        let chunk = self.table.chunks[number as usize / CHUNK].load(Ordering::Relaxed);
        // SAFETY: a place in a chunk of this thread that nobody else knows.
        unsafe { chunk.add(number as usize % CHUNK).write(span) };
        self.next += 1;
        Some(number)
    }

    /// A helper begins with another cell.
    pub(crate) fn start_task(&mut self) {
        self.messages.clear();
        (self.start, self.last) = (self.size, self.size);
    }

    fn drop_messages(&mut self, start: u32) -> bool {
        let before = self.messages.len();
        while self.messages.last().is_some_and(|&at| at >= start) {
            self.messages.pop();
        }
        self.messages.len() != before
    }

    /// The numbers of the spans and of the effects, for a log.
    fn counts(&self) -> (u32, usize) {
        let effects = (0..MAX_THREADS as u32).map(|helper| self.table.log(helper).effects.len()).sum();
        (self.table.chunk_count.load(Ordering::Relaxed) * CHUNK as u32, effects)
    }
}

impl Vm {
    pub fn effects_of_helpers(&self) -> (u32, usize) {
        self.early.counts()
    }

    fn note_effect(&mut self, effect: Effect) {
        self.early.table.log(self.par.me).effects.push(effect);
        self.early.size += 1;
    }

    fn note_rare(&mut self, rare: Rare) {
        let mut log = self.early.table.log(self.par.me);
        let number = log.rare.len() as u32;
        log.rare.push(Some(rare));
        log.effects.push(Effect::Rare(number));
        self.early.size += 1;
    }

    /// This helper would print a message.
    pub(crate) fn keep_message(&mut self, message: Kept) {
        self.early.messages.push(self.early.size);
        self.note_rare(Rare::Message(message));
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
        self.note_effect(Effect::Used(first + 1));
        let mut steps = Vec::new();
        let result = self.guess(|vm| vm.do_steps(names, step, &mut steps));
        if self.par.stopped {
            return Err(Failed);
        }
        let end = self.early.size;
        let mut log = self.early.table.log(self.par.me);
        if end == first + 1 {
            log.effects.pop();
            self.early.size = first;
        } else {
            let number = log.rare.len() as u32;
            log.rare.push(Some(Rare::Walk(Walk { steps, end })));
            log.effects[first as usize] = Effect::Rare(number);
        }
        drop(log);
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
            if result.is_err() && error.is_none() {
                error = Some(self.error.set_aside());
            }
            let end = self.early.size;
            if is_last || start != end {
                steps.push(Step { name, start, end, is_last });
            }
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
        self.early.table.log(self.par.me).effects[start as usize] = Effect::Used(end);
        self.early.last = end;
        true
    }

    /// A helper ends a thunk that has effects. The result is the number of its span, or `None` if there is no room.
    pub(crate) fn end_span(&mut self, start: u32, height: u32) -> Option<u32> {
        self.early.drop_messages(start);
        let end = self.early.size;
        if let Some((number, last)) = self.early.last_span
            && (last.start, last.end) == (start, end)
            && last.height >= height
        {
            return Some(number);
        }
        if end == start + 1 {
            let only = self.early.table.log(self.par.me).effects[start as usize];
            if let Effect::Span(number) = only
                && self.early.table.span(number).height >= height
            {
                return Some(number);
            }
        }
        let number = self.early.new_span(Span { helper: self.par.me, start, end, height })?;
        self.note_effect(Effect::End(number));
        self.early.last_span = Some((number, Span { helper: self.par.me, start, end: end + 1, height }));
        Some(number)
    }

    /// A thunk of this helper failed. If it gave a message, no `tryEval` may catch the error: the thunk runs again if somebody
    /// needs it, and gives the message again.
    pub(crate) fn lose_span(&mut self, start: u32) {
        self.par.has_skipped |= self.early.drop_messages(start);
    }

    /// The use of a value whose evaluation had this span. The result is the height.
    pub(crate) fn use_span(&mut self, number: u32) -> u32 {
        let span = self.early.table.span(number);
        let height = span.height & !IS_USED;
        if span.height != height {
            return height;
        }
        if !self.is_helper() {
            self.need_span(span);
            self.early.table.note_used(number);
            return height;
        }
        let known = &mut self.early.known[number as usize % KNOWN];
        if known.0 != number + 1 || known.1 < self.early.last.max(self.early.start) {
            *known = (number + 1, self.early.size);
            self.note_effect(Effect::Span(number));
        }
        height
    }

    fn need_span(&mut self, Span { helper, start, end, .. }: Span) {
        self.early.waiting.push((helper, start, end));
        while let Some((helper, start, end)) = self.early.waiting.pop() {
            if start >= end {
                continue;
            }
            let (effect, rare) = {
                let mut log = self.early.table.log(helper);
                let effect = std::mem::replace(&mut log.effects[start as usize], Effect::Used(end));
                let rare = if let Effect::Rare(number) = effect { log.rare[number as usize].take() } else { None };
                (effect, rare)
            };
            let next = match (effect, &rare) {
                (Effect::Used(until), _) => until,
                (_, Some(Rare::Walk(walk))) => walk.end,
                _ => start + 1,
            };
            self.early.waiting.push((helper, next, end));
            match effect {
                Effect::Object(path) => self.need_object(path),
                Effect::Name(name) => _ = self.note_name(name),
                Effect::File(file) => self.note_file(file),
                Effect::Span(number) => {
                    let Span { helper, start, end, height } = self.early.table.span(number);
                    if height & IS_USED == 0 {
                        // With its end.
                        self.early.waiting.push((helper, start, end + 1));
                    }
                }
                Effect::End(number) => self.early.table.note_used(number),
                Effect::Rare(_) | Effect::Used(_) => {}
            }
            match rare {
                None => {}
                Some(Rare::Message(message)) => self.say_kept(&message),
                Some(Rare::Folder(names)) => self.note_folder(names),
                Some(Rare::Function(function, name)) => self.name_function(function, name),
                Some(Rare::Walk(Walk { mut steps, .. })) => {
                    self.put_in_order(&mut steps, |step| step.name);
                    let last = steps.iter().position(|step| step.is_last).map_or(steps.len(), |last| last + 1);
                    self.early.waiting.extend(steps[..last].iter().rev().map(|step| (helper, step.start, step.end)));
                }
            }
        }
    }
}
