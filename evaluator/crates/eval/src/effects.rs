//! The logs and the spans of `early.rs`. Only one helper writes at the end of a log, and all threads read it without a lock.
//!
//! An evaluation of many systems makes some hundred million bytes of them, but it soon needs only a small part: what the main
//! thread has not used, and the heights. So each pause makes the rest short: see `Table::shorten`.

use std::marker::PhantomData;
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

/// The place of a chunk. When the main thread has used most of it, a pause leaves only a short form there.
struct Place<T, S> {
    /// With `IS_SHORT`, it is the address of an `S`.
    at: AtomicPtr<T>,
    short: PhantomData<*mut S>,
}

const IS_SHORT: usize = 1;

enum Form<'a, T, S> {
    Long(*mut T),
    Short(&'a S),
}

// SAFETY: a chunk has only numbers. `Table` says who writes them.
unsafe impl<T, S> Sync for Place<T, S> {}
unsafe impl<T, S> Send for Place<T, S> {}

impl<T, S> Place<T, S> {
    /// Somebody has made the chunk.
    #[inline(always)]
    unsafe fn form(&self) -> Form<'_, T, S> {
        let at = self.at.load(Ordering::Acquire);
        if at.addr() & IS_SHORT == 0 {
            return Form::Long(at);
        }
        // SAFETY: `shorten` wrote it, and it stays until the end.
        Form::Short(unsafe { &*at.map_addr(|at| at & !IS_SHORT).cast() })
    }

    /// The chunk if it is there as a whole.
    fn long(&self) -> Option<*mut T> {
        let at = self.at.load(Ordering::Acquire);
        (!at.is_null() && at.addr() & IS_SHORT == 0).then_some(at)
    }

    fn make(&self) -> *mut T {
        // SAFETY: the types here are numbers only, so zeros are values of them.
        let chunk = Box::into_raw(unsafe { Box::<T>::new_zeroed().assume_init() });
        self.at.store(chunk, Ordering::Release);
        chunk
    }

    /// The chunk is there as a whole, and no other thread uses the table now.
    unsafe fn shorten(&self, short: S) {
        let short = Box::into_raw(Box::new(short)).map_addr(|at| at | IS_SHORT);
        let long = self.at.swap(short.cast(), Ordering::AcqRel);
        // SAFETY: it comes from `make`.
        drop(unsafe { Box::from_raw(long) });
    }
}

impl<T, S> Drop for Place<T, S> {
    fn drop(&mut self) {
        let at = *self.at.get_mut();
        // SAFETY: they come from `make` and `shorten`, and nobody else has the table now.
        unsafe {
            if at.addr() & IS_SHORT != 0 {
                drop(Box::from_raw(at.map_addr(|at| at & !IS_SHORT).cast::<S>()));
            } else if !at.is_null() {
                drop(Box::from_raw(at));
            }
        }
    }
}

fn no_chunks<T, S>(count: usize) -> Box<[Place<T, S>]> {
    // SAFETY: zero is the null pointer.
    unsafe { Box::new_zeroed_slice(count).assume_init() }
}

/// A chunk gets a short form if it has at most so many entries that are not used.
const MOST_OPEN: usize = CHUNK / 8;

type LogChunk = [AtomicU32; CHUNK];

/// The entries of a log that are not `Used` up to the same end as the one before them.
struct ShortLog {
    places: Vec<u16>,
    entries: Vec<AtomicU32>,
}

impl ShortLog {
    /// `None` if it would not be short.
    fn of(chunk: &LogChunk) -> Option<ShortLog> {
        let (mut places, mut entries, mut end) = (Vec::new(), Vec::new(), 0);
        for (at, entry) in chunk.iter().enumerate() {
            let entry = entry.load(Ordering::Relaxed);
            let own_end = match Effect::of(entry) {
                Effect::Used(count) => at + count as usize,
                _ => 0,
            };
            if own_end == 0 || own_end != end {
                if places.len() == MOST_OPEN {
                    return None;
                }
                places.push(at as u16);
                entries.push(AtomicU32::new(entry));
            }
            end = own_end;
        }
        Some(ShortLog { places, entries })
    }

    /// The entry that says what is at `at`, and how far it is before that.
    fn find(&self, at: usize) -> (&AtomicU32, u32) {
        let next = self.places.partition_point(|&place| place as usize <= at);
        (&self.entries[next - 1], (at - self.places[next - 1] as usize) as u32)
    }

    fn effect(&self, at: usize) -> Effect {
        let (entry, before) = self.find(at);
        match Effect::of(entry.load(Ordering::Relaxed)) {
            Effect::Used(count) => Effect::Used(count - before),
            effect => effect,
        }
    }
}

#[derive(Default)]
struct Log {
    chunks: OnceLock<Box<[Place<LogChunk, ShortLog>]>>,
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

/// The height of each span that the main thread has used, or `OPEN`.
struct ShortSpans {
    helper: u32,
    heights: [u16; CHUNK],
    /// The other ones, with their places.
    open: Vec<(u16, [u32; 2])>,
}

const OPEN: u16 = u16::MAX;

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
    spans: Box<[Place<SpanChunk, ShortSpans>]>,
    span_chunks: AtomicU32,
    large: Mutex<HashMap<u32, Span>>,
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

    fn chunks(&self, helper: u32) -> &[Place<LogChunk, ShortLog>] {
        self.logs[helper as usize].chunks.get_or_init(|| no_chunks(LOG_CHUNKS))
    }

    /// Somebody has written there.
    #[inline(always)]
    fn chunk(&self, helper: u32, at: u32) -> Form<'_, LogChunk, ShortLog> {
        // SAFETY: so the chunk is there.
        unsafe { self.chunks(helper)[at as usize / CHUNK].form() }
    }

    #[inline(always)]
    pub(crate) fn effect(&self, helper: u32, at: u32) -> Effect {
        match self.chunk(helper, at) {
            // SAFETY: as in `chunk`.
            Form::Long(chunk) => Effect::of(unsafe { &(*chunk)[at as usize % CHUNK] }.load(Ordering::Relaxed)),
            Form::Short(chunk) => chunk.effect(at as usize % CHUNK),
        }
    }

    /// The main thread uses this effect, and so many from here on.
    #[inline(always)]
    pub(crate) fn take(&self, helper: u32, at: u32, count: u32) -> Effect {
        let entry = match self.chunk(helper, at) {
            // SAFETY: as in `chunk`.
            Form::Long(chunk) => unsafe { &(*chunk)[at as usize % CHUNK] },
            Form::Short(chunk) => match chunk.find(at as usize % CHUNK) {
                (entry, 0) => entry,
                // It has no place for a larger number. So a span from here on looks as if nobody has used it, and the main
                // thread finds nothing new in it.
                _ => return chunk.effect(at as usize % CHUNK),
            },
        };
        let effect = Effect::of(entry.load(Ordering::Relaxed));
        if !matches!(effect, Effect::Used(more) if more >= count) {
            entry.store(Effect::Used(count).entry().expect("a small number"), Ordering::Relaxed);
        }
        effect
    }

    /// For the end of the own log. The number is not too large.
    pub(crate) fn replace(&self, helper: u32, at: u32, effect: Effect) {
        let entry = effect.entry().expect("a small number");
        let Form::Long(chunk) = self.chunk(helper, at) else {
            panic!("a helper has a part of a log from before a pause")
        };
        // SAFETY: as in `chunk`.
        unsafe { &(*chunk)[at as usize % CHUNK] }.store(entry, Ordering::Relaxed);
    }

    /// Writes at the end of the own log. False: there is no room.
    pub(crate) fn write(&self, helper: u32, at: u32, effect: Effect) -> bool {
        let (Some(entry), Some(place)) = (effect.entry(), self.chunks(helper).get(at as usize / CHUNK)) else {
            return false;
        };
        let chunk = place.long().unwrap_or_else(|| place.make());
        // SAFETY: only this helper makes the chunks of its log.
        unsafe { &(*chunk)[at as usize % CHUNK] }.store(entry, Ordering::Relaxed);
        true
    }

    /// Frees most of what the main thread has used. No other thread uses the table now, and no helper evaluates anything.
    pub(crate) fn shorten(&self) {
        for number in 0..self.span_chunks.load(Ordering::Relaxed) as usize {
            let place = &self.spans[number];
            // SAFETY: nobody writes now.
            if let Some(chunk) = place.long()
                && let Some(short) = self.short_spans((number * CHUNK) as u32, unsafe { &*chunk })
            {
                unsafe { place.shorten(short) };
            }
        }
        for (log, helper) in self.logs.iter().zip(0..) {
            let Some(chunks) = log.chunks.get() else { continue };
            for place in &chunks[..self.size(helper) as usize / CHUNK] {
                // SAFETY: as here. The helper goes on behind this chunk.
                if let Some(chunk) = place.long()
                    && let Some(short) = ShortLog::of(unsafe { &*chunk })
                {
                    unsafe { place.shorten(short) };
                }
            }
        }
    }

    /// `None` if it would not be short, or a helper has not used all numbers of this chunk.
    fn short_spans(&self, first: u32, chunk: &SpanChunk) -> Option<ShortSpans> {
        let mut short = ShortSpans { helper: chunk.helper, heights: [OPEN; CHUNK], open: Vec::new() };
        let mut large = Vec::new();
        for (at, &span) in chunk.spans.iter().enumerate() {
            let number = first + at as u32;
            let Span { start, end, height, .. } = self.unpacked(chunk.helper, number, span);
            if start == end {
                return None;
            }
            if height < OPEN as u32 && self.is_used(Span { helper: chunk.helper, start, end, ..Span::default() }) {
                short.heights[at] = height as u16;
                if span[1] == LARGE {
                    large.push(number);
                }
            } else if short.open.len() < MOST_OPEN {
                short.open.push((at as u16, span));
            } else {
                return None;
            }
        }
        let mut all = self.large.lock().unwrap_or_else(PoisonError::into_inner);
        large.iter().for_each(|number| _ = all.remove(number));
        Some(short)
    }

    /// The first of so many numbers for new spans of a helper.
    pub(crate) fn new_spans(&self, helper: u32) -> Option<std::ops::Range<u32>> {
        let chunk = self.span_chunks.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < SPAN_CHUNKS as u32).then_some(count + 1)
        });
        let chunk = chunk.ok()?;
        let spans = self.spans[chunk as usize].make();
        // SAFETY: nobody else has it yet.
        unsafe { (*spans).helper = helper };
        let first = chunk * CHUNK as u32;
        Some(first..first + CHUNK as u32)
    }

    /// Before anybody else gets the number.
    pub(crate) fn set_span(&self, number: u32, span: Span) {
        let packed = packed(span);
        if packed == LARGE {
            self.large.lock().unwrap_or_else(PoisonError::into_inner).insert(number, span);
        }
        let chunk = self.spans[number as usize / CHUNK].long().expect("a chunk with room is there as a whole");
        // SAFETY: a place in a chunk of this thread that nobody else knows.
        unsafe { (&raw mut (*chunk).spans[number as usize % CHUNK]).write([span.start, packed]) };
    }

    /// After the main thread has used it, the span can be empty. The height stays.
    #[inline(always)]
    pub(crate) fn span(&self, number: u32) -> Span {
        let at = number as usize % CHUNK;
        // SAFETY: the number is that of a span, so its chunk is there, and nobody writes to it.
        let (helper, span) = match unsafe { self.spans[number as usize / CHUNK].form() } {
            Form::Long(chunk) => unsafe { ((*chunk).helper, (*chunk).spans[at]) },
            Form::Short(chunk) => match chunk.heights[at] {
                OPEN => (chunk.helper, chunk.open[chunk.open.partition_point(|open| (open.0 as usize) < at)].1),
                height => return Span { height: height as u32, ..Span::default() },
            },
        };
        self.unpacked(helper, number, span)
    }

    #[inline(always)]
    fn unpacked(&self, helper: u32, number: u32, [start, packed]: [u32; 2]) -> Span {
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
        start == end || matches!(self.effect(helper, start), Effect::Used(count) if count >= end - start)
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

    /// Each part of ten effects is a span.
    fn table_with_parts(count: usize) -> (Table, Vec<Span>) {
        let table = Table::new();
        (0..count as u32 * 10).for_each(|at| assert!(table.write(1, at, Effect::Name(at))));
        table.set_size(1, count as u32 * 10);
        let spans: Vec<Span> = (0..count as u32)
            .map(|i| Span { helper: 1, start: i * 10, end: i * 10 + 10, height: i % 0x9000, has_message: false })
            .collect();
        for of_chunk in spans.chunks(CHUNK) {
            table.new_spans(1).expect("a chunk").zip(of_chunk).for_each(|(number, &span)| table.set_span(number, span));
        }
        (table, spans)
    }

    fn use_part(table: &Table, Span { helper, start, end, .. }: Span) {
        (start..end).for_each(|at| _ = table.take(helper, at, end - at));
    }

    #[test]
    fn a_pause_keeps_what_nobody_has_used() {
        let count = CHUNK * 2 + 5;
        let (table, spans) = table_with_parts(count);
        let is_open = |i: usize| i % 11 == 3 || i == 7;
        spans.iter().enumerate().filter(|&(i, _)| !is_open(i)).for_each(|(_, &span)| use_part(&table, span));
        // An inner part of an open span, which starts in the middle.
        use_part(&table, Span { start: 73, end: 76, ..spans[7] });
        let effects = |table: &Table| (0..count as u32 * 10).map(|at| table.effect(1, at)).collect::<Vec<_>>();
        let before = effects(&table);
        table.shorten();
        assert!(before == effects(&table));
        let is_short = |number: usize| table.spans[number].long().is_none();
        assert_eq!([0, 1, 2].map(is_short), [true, true, false], "the last chunk has room");
        assert!(table.logs[1].chunks.get().is_some_and(|chunks| chunks[0].long().is_some()), "many effects are open");
        for (i, &span) in spans.iter().enumerate() {
            let found = table.span(i as u32);
            assert_eq!((found.height, table.is_used(found)), (span.height, !is_open(i)));
            assert!(!is_open(i) || found == span);
        }
        assert!(
            table.large.lock().is_ok_and(|large| large
                .keys()
                .all(|&number| is_open(number as usize) || number as usize >= 2 * CHUNK))
        );
    }

    #[test]
    fn the_main_thread_uses_effects_of_a_short_log() {
        let (table, spans) = table_with_parts(CHUNK);
        let is_open = |i: usize| i.is_multiple_of(100);
        spans.iter().enumerate().filter(|&(i, _)| !is_open(i)).for_each(|(_, &span)| use_part(&table, span));
        use_part(&table, Span { start: 2, end: 5, ..spans[0] });
        table.shorten();
        assert!(
            table.logs[1].chunks.get().is_some_and(|chunks| chunks[..10].iter().all(|chunk| chunk.long().is_none()))
        );
        let open: Vec<Span> = spans.iter().copied().step_by(100).collect();
        let taken: Vec<Effect> =
            open.iter().flat_map(|span| (span.start..span.end).map(|at| table.effect(1, at))).collect();
        let used = [3, 2, 1].map(Effect::Used);
        assert_eq!(taken[..6], [&[Effect::Name(0), Effect::Name(1)], &used[..], &[Effect::Name(5)]].concat());
        open.iter().for_each(|&span| use_part(&table, span));
        assert!(spans.iter().all(|&span| table.is_used(span)));
        // A longer part from the middle of a used one has no place for that.
        assert!(!table.is_used(Span { start: 4, end: 11, ..spans[0] }));
    }
}
