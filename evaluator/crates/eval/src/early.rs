//! What the helpers made for the store before the evaluation needed it.
//!
//! Nix writes an object when it evaluates the expression that makes it. A helper can evaluate an expression that Nix never
//! evaluates, perhaps with the copy of a private file. So the host only keeps an object of a helper. It gets the word that the
//! object is necessary when the main thread uses a value whose evaluation made the object.
//!
//! Each helper has a log of the objects that it made, and of the values with objects that it used. The part of the log that
//! belongs to one thunk is a span. The state of the thunk has its number in place of the height: see `height.rs`.

use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::par::MAX_THREADS;
use crate::vm::Vm;
use crate::word::Sym;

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
    /// The main thread has used everything from here to this place.
    Used(u32),
}

#[derive(Clone, Copy, Default)]
struct Span {
    helper: u32,
    start: u32,
    end: u32,
    height: u32,
}

struct Table {
    logs: Vec<Mutex<Vec<Effect>>>,
    chunks: Vec<AtomicPtr<Span>>,
    chunk_count: AtomicU32,
    /// The memory of the chunks.
    memory: Mutex<Vec<Vec<Span>>>,
}

// SAFETY: a span is written before anybody gets its number, and it never changes.
unsafe impl Send for Table {}
unsafe impl Sync for Table {}

impl Table {
    fn log(&self, helper: u32) -> MutexGuard<'_, Vec<Effect>> {
        self.logs[helper as usize].lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn span(&self, number: u32) -> Span {
        let (chunk, place) = (number as usize / CHUNK, number as usize % CHUNK);
        // SAFETY: the number is that of a span, so its chunk is there.
        unsafe { *self.chunks[chunk].load(Ordering::Acquire).add(place) }
    }
}

/// The fields of `Vm` for this module.
pub(crate) struct Early {
    table: Arc<Table>,
    /// The length of the own log.
    pub(crate) size: u32,
    /// The length at the last start or end of a thunk.
    pub(crate) last: u32,
    /// The number of the next own span, and the end of its chunk.
    next: u32,
    end: u32,
    /// Spans, and where the own log has them.
    known: Vec<(u32, u32)>,
    /// What the main thread still has to look at: a log, and a part of it.
    waiting: Vec<(u32, u32, u32)>,
}

impl Early {
    pub(crate) fn new() -> Early {
        // Without a host, nobody writes to the store.
        let chunks = if native::host::is_there() { MOST_CHUNKS } else { 0 };
        Early::with(Arc::new(Table {
            logs: (0..MAX_THREADS).map(|_| Mutex::default()).collect(),
            chunks: (0..chunks).map(|_| AtomicPtr::default()).collect(),
            chunk_count: AtomicU32::new(0),
            memory: Mutex::default(),
        }))
    }

    /// For a helper thread. One with the same number can have been there before.
    pub(crate) fn again(&self, helper: u32) -> Early {
        let size = self.table.log(helper).len() as u32;
        Early { size, ..Early::with(self.table.clone()) }
    }

    fn with(table: Arc<Table>) -> Early {
        Early { table, size: 0, last: 0, next: 0, end: 0, known: vec![(0, 0); KNOWN], waiting: Vec::new() }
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
}

impl Vm {
    fn note_effect(&mut self, effect: Effect) {
        self.early.table.log(self.par.me).push(effect);
        self.early.size += 1;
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

    /// A helper ends a thunk that has effects. The result is the number of its span, or `None` if there is no room.
    pub(crate) fn end_span(&mut self, start: u32, height: u32) -> Option<u32> {
        self.early.new_span(Span { helper: self.par.me, start, end: self.early.size, height })
    }

    /// The height of a span that nobody uses now.
    pub(crate) fn early_height(&self, number: u32) -> u32 {
        self.early.table.span(number).height
    }

    /// The use of a value whose evaluation had this span. The result is the height.
    pub(crate) fn use_span(&mut self, number: u32) -> u32 {
        let span = self.early.table.span(number);
        if !self.is_helper() {
            self.need_span(span);
            return span.height;
        }
        let known = &mut self.early.known[number as usize % KNOWN];
        if known.0 != number + 1 || known.1 < self.early.last {
            *known = (number + 1, self.early.size);
            self.note_effect(Effect::Span(number));
        }
        span.height
    }

    fn need_span(&mut self, Span { helper, start, end, .. }: Span) {
        self.early.waiting.push((helper, start, end));
        while let Some((helper, start, end)) = self.early.waiting.pop() {
            if start >= end {
                continue;
            }
            let effect = std::mem::replace(&mut self.early.table.log(helper)[start as usize], Effect::Used(end));
            let next = if let Effect::Used(until) = effect { until } else { start + 1 };
            self.early.waiting.push((helper, next, end));
            match effect {
                Effect::Object(path) => self.need_object(path),
                Effect::Span(number) => {
                    let Span { helper, start, end, .. } = self.early.table.span(number);
                    self.early.waiting.push((helper, start, end));
                }
                Effect::Used(_) => {}
            }
        }
    }
}
