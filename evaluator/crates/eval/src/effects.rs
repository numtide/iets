//! The logs and the spans of `early.rs`. Only one helper writes at the end of a log, and all threads read it without a lock.

use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use crate::builtins::messages::Kept;
use crate::maps::HashMap;
use crate::par::MAX_THREADS;
use crate::word::{BodyId, FileId, Sym};

const CHUNK: usize = 1 << 13;
/// The chunks of one log.
const LOG_CHUNKS: usize = 1 << 17;
/// The chunks with spans. A state has no room for more numbers.
const SPAN_CHUNKS: usize = 1 << 13;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Effect {
    /// The host keeps this object.
    Object(Sym),
    Span(u32),
    Name(Sym),
    File(FileId),
    /// The number of a `Rare`.
    Rare(u32),
    /// The main thread has used so many effects from here on, or nobody has to use them.
    Used(u32),
}

/// An effect that needs more room.
pub(crate) enum Rare {
    Message(Kept),
    /// `readDir` made these names.
    Folder(Box<[Sym]>),
    /// The last name of a function: see `dynamic_function.rs`.
    Function(BodyId, Sym),
    Walk(Walk),
}

/// A walk through some names in an order that the helper did not know.
pub(crate) struct Walk {
    pub steps: Vec<Step>,
    /// The end of the last one in the log.
    pub end: u32,
}

pub(crate) struct Step {
    pub name: Sym,
    pub start: u32,
    pub end: u32,
    /// Nix does not go on after this one.
    pub is_last: bool,
}

/// An entry of a log has the kind in the bits after the number.
const KIND: u32 = 29;
const MOST: u32 = (1 << KIND) - 1;

impl Effect {
    /// `None` if the number is too large.
    fn entry(self) -> Option<u32> {
        let (kind, number) = match self {
            Effect::Object(path) => (0, path),
            Effect::Span(number) => (1, number),
            Effect::Name(name) => (2, name),
            Effect::File(file) => (3, file),
            Effect::Rare(number) => (4, number),
            Effect::Used(count) => (5, count.min(MOST)),
        };
        (number <= MOST).then_some(kind << KIND | number)
    }

    fn of(entry: u32) -> Effect {
        let number = entry & MOST;
        match entry >> KIND {
            0 => Effect::Object(number),
            1 => Effect::Span(number),
            2 => Effect::Name(number),
            3 => Effect::File(number),
            4 => Effect::Rare(number),
            _ => Effect::Used(number),
        }
    }
}

type Chunks<T> = OnceLock<Box<[AtomicPtr<T>]>>;

#[derive(Default)]
struct Log {
    chunks: Chunks<[AtomicU32; CHUNK]>,
    /// The end when its last helper ended.
    size: AtomicU32,
    rare: Mutex<Vec<Option<Rare>>>,
}

/// A part of the log of a helper, and the height of the evaluation that had these effects.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub helper: u32,
    pub start: u32,
    pub end: u32,
    /// In units of `height.rs`.
    pub height: u32,
    /// Whether it has a message, perhaps in a span of another thunk.
    pub has_message: bool,
}

/// The spans of one helper.
struct SpanChunk {
    helper: u32,
    /// The start, and `packed`.
    spans: [[u32; 2]; CHUNK],
}

/// The bits of a height in `packed`. The next one is `has_message`, and the length of the span has the others.
const HEIGHT: u32 = 15;
const LENGTH_AT: u32 = HEIGHT + 1;
/// Such a span is in `Table::large`.
const LARGE: u32 = u32::MAX;

/// All but the start in one word. There are very many spans, and most are short and low.
fn packed(Span { start, end, height, has_message, .. }: Span) -> u32 {
    let length = end - start;
    let fits = length < 1 << (32 - LENGTH_AT) && height < 1 << HEIGHT;
    if fits { length << LENGTH_AT | (has_message as u32) << HEIGHT | height } else { LARGE }
}

pub(crate) struct Table {
    logs: Vec<Log>,
    spans: Box<[AtomicPtr<SpanChunk>]>,
    span_chunks: AtomicU32,
    large: Mutex<HashMap<u32, Span>>,
}

fn no_chunks<T>(count: usize) -> Box<[AtomicPtr<T>]> {
    // SAFETY: zero is the null pointer.
    unsafe { Box::new_zeroed_slice(count).assume_init() }
}

fn chunks<T>(of: &Chunks<T>, count: usize) -> &[AtomicPtr<T>] {
    of.get_or_init(|| no_chunks(count))
}

/// Memory with zeros, which nobody gives back before the end of the evaluation.
fn zeroed<T>() -> *mut T {
    // SAFETY: the types here are numbers only, so zeros are values of them.
    Box::into_raw(unsafe { Box::<T>::new_zeroed().assume_init() })
}

fn free<T>(chunks: &mut [AtomicPtr<T>]) {
    for chunk in chunks {
        let chunk = *chunk.get_mut();
        if !chunk.is_null() {
            // SAFETY: it comes from `zeroed`, and nobody else has the table now.
            drop(unsafe { Box::from_raw(chunk) });
        }
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        self.logs.iter_mut().filter_map(|log| log.chunks.get_mut()).for_each(|chunks| free(chunks));
        free(&mut self.spans);
    }
}

impl Table {
    pub(crate) fn new() -> Table {
        Table {
            logs: (0..MAX_THREADS).map(|_| Log::default()).collect(),
            spans: no_chunks(SPAN_CHUNKS),
            span_chunks: AtomicU32::new(0),
            large: Mutex::default(),
        }
    }

    pub(crate) fn rare(&self, helper: u32) -> MutexGuard<'_, Vec<Option<Rare>>> {
        self.logs[helper as usize].rare.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn size(&self, helper: u32) -> u32 {
        self.logs[helper as usize].size.load(Ordering::Relaxed)
    }

    pub(crate) fn set_size(&self, helper: u32, size: u32) {
        self.logs[helper as usize].size.store(size, Ordering::Relaxed);
    }

    #[inline(always)]
    fn entry(&self, helper: u32, at: u32) -> &AtomicU32 {
        let chunks = chunks(&self.logs[helper as usize].chunks, LOG_CHUNKS);
        let chunk = chunks[at as usize / CHUNK].load(Ordering::Acquire);
        // SAFETY: somebody has written there, so the chunk is there.
        unsafe { &(*chunk)[at as usize % CHUNK] }
    }

    pub(crate) fn effect(&self, helper: u32, at: u32) -> Effect {
        Effect::of(self.entry(helper, at).load(Ordering::Relaxed))
    }

    /// The main thread uses this effect, and so many from here on.
    #[inline(always)]
    pub(crate) fn take(&self, helper: u32, at: u32, count: u32) -> Effect {
        let entry = self.entry(helper, at);
        let effect = Effect::of(entry.load(Ordering::Relaxed));
        if !matches!(effect, Effect::Used(more) if more >= count) {
            entry.store(Effect::Used(count).entry().expect("a small number"), Ordering::Relaxed);
        }
        effect
    }

    /// Only the main thread calls this, or the helper itself for its own log. The number is not too large.
    pub(crate) fn replace(&self, helper: u32, at: u32, effect: Effect) {
        self.entry(helper, at).store(effect.entry().expect("a small number"), Ordering::Relaxed);
    }

    /// Writes at the end of the own log. False: there is no room.
    pub(crate) fn write(&self, helper: u32, at: u32, effect: Effect) -> bool {
        let chunks = chunks(&self.logs[helper as usize].chunks, LOG_CHUNKS);
        let (Some(entry), Some(chunk)) = (effect.entry(), chunks.get(at as usize / CHUNK)) else { return false };
        if chunk.load(Ordering::Relaxed).is_null() {
            chunk.store(zeroed(), Ordering::Release);
        }
        self.entry(helper, at).store(entry, Ordering::Relaxed);
        true
    }

    /// The first of so many numbers for new spans of a helper.
    pub(crate) fn new_spans(&self, helper: u32) -> Option<std::ops::Range<u32>> {
        let chunk = self.span_chunks.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < SPAN_CHUNKS as u32).then_some(count + 1)
        });
        let chunk = chunk.ok()?;
        let spans: *mut SpanChunk = zeroed();
        // SAFETY: nobody else has it yet.
        unsafe { (*spans).helper = helper };
        self.spans[chunk as usize].store(spans, Ordering::Release);
        let first = chunk * CHUNK as u32;
        Some(first..first + CHUNK as u32)
    }

    fn span_chunk(&self, number: u32) -> *mut SpanChunk {
        self.spans[number as usize / CHUNK].load(Ordering::Acquire)
    }

    /// Before anybody else gets the number.
    pub(crate) fn set_span(&self, number: u32, span: Span) {
        let packed = packed(span);
        if packed == LARGE {
            self.large.lock().unwrap_or_else(PoisonError::into_inner).insert(number, span);
        }
        // SAFETY: a place in a chunk of this thread that nobody else knows.
        unsafe { (&raw mut (*self.span_chunk(number)).spans[number as usize % CHUNK]).write([span.start, packed]) };
    }

    #[inline(always)]
    pub(crate) fn span(&self, number: u32) -> Span {
        let chunk = self.span_chunk(number);
        // SAFETY: the number is that of a span, so its chunk is there, and nobody writes to it.
        let (helper, [start, packed]) = unsafe { ((*chunk).helper, (*chunk).spans[number as usize % CHUNK]) };
        if packed == LARGE {
            return self.large_span(number);
        }
        let has_message = packed & 1 << HEIGHT != 0;
        Span { helper, start, end: start + (packed >> LENGTH_AT), height: packed % (1 << HEIGHT), has_message }
    }

    #[cold]
    #[inline(never)]
    fn large_span(&self, number: u32) -> Span {
        self.large.lock().unwrap_or_else(PoisonError::into_inner)[&number]
    }

    /// Whether the main thread has used a part of a log.
    #[inline(always)]
    pub(crate) fn is_used(&self, Span { helper, start, end, .. }: Span) -> bool {
        matches!(self.effect(helper, start), Effect::Used(count) if count >= end - start)
    }

    /// The numbers of the spans and of the effects.
    pub(crate) fn counts(&self) -> (usize, usize) {
        let effects = (0..MAX_THREADS as u32).map(|helper| self.size(helper) as usize).sum();
        (self.span_chunks.load(Ordering::Relaxed) as usize * CHUNK, effects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_has_its_effect() {
        for effect in [
            Effect::Object(7),
            Effect::Span(MOST),
            Effect::Name(0),
            Effect::File(1),
            Effect::Rare(MOST - 1),
            Effect::Used(3),
        ] {
            assert_eq!(effect.entry().map(Effect::of), Some(effect));
        }
        assert_eq!(Effect::Name(MOST + 1).entry(), None);
        assert_eq!(Effect::Used(u32::MAX).entry().map(Effect::of), Some(Effect::Used(MOST)));
    }

    #[test]
    fn a_part_is_used_only_as_a_whole() {
        let table = Table::new();
        for at in 0..4 {
            assert!(table.write(2, at, Effect::Name(at)));
        }
        let span = |start, end| Span { helper: 2, start, end, ..Span::default() };
        table.replace(2, 1, Effect::Used(2));
        assert_eq!(
            [span(1, 2), span(1, 3), span(1, 4), span(0, 1)].map(|span| table.is_used(span)),
            [true, true, false, false]
        );
    }

    #[test]
    fn the_last_number_of_a_log_and_of_a_span() {
        let table = Table::new();
        assert!(!table.write(1, (LOG_CHUNKS * CHUNK) as u32, Effect::Name(1)));
        table.span_chunks.store(SPAN_CHUNKS as u32 - 1, Ordering::Relaxed);
        let last = table.new_spans(1).expect("one more chunk").end - 1;
        let span = Span { helper: 1, start: 2, end: 3, height: 4, has_message: true };
        table.set_span(last, span);
        assert_eq!((table.span(last), table.new_spans(1)), (span, None));
    }

    #[test]
    fn a_span_can_be_long_or_high() {
        let table = Table::new();
        let numbers = table.new_spans(1).expect("a chunk");
        let sizes = [(0xFFFF, 0x7FFF), (0xFFFF, 0x7FF0), (0x10000, 0), (1, 0x8000), (MOST, u32::MAX)];
        let spans = sizes.iter().flat_map(|&size| [false, true].map(|has_message| (size, has_message)));
        for (number, ((length, height), has_message)) in numbers.zip(spans) {
            let span = Span { helper: 1, start: 5, end: 5 + length, height, has_message };
            table.set_span(number, span);
            assert_eq!(table.span(number), span);
        }
    }
}
