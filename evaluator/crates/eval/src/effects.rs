//! The logs and the spans of `early.rs`. Only one helper writes at the end of a log, and all threads read it without a lock.
//!
//! An evaluation of many systems makes some hundred million bytes of them, but it soon needs only a small part: what the main
//! thread has not used, and the heights. So each pause makes the rest short: see `Table::shorten`. Some collections also free what
//! no live thunk needs, and then the numbers of these spans come again: see `Needed`.

use std::marker::PhantomData;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use crate::builtins::messages::Kept;
use crate::maps::HashMap;
use crate::par::MAX_THREADS;
use crate::word::{BodyId, FileId, Sym};

pub(crate) const CHUNK: usize = 1 << 13;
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

impl<T, S> Place<T, S> {
    /// As `shorten`, for a chunk that is short already.
    unsafe fn replace(&self, short: S) {
        unsafe { self.free() };
        self.at.store(Box::into_raw(Box::new(short)).map_addr(|at| at | IS_SHORT).cast(), Ordering::Release);
    }

    /// Nobody else uses the table now.
    unsafe fn free(&self) {
        let at = self.at.swap(std::ptr::null_mut(), Ordering::AcqRel);
        // SAFETY: they come from `make`, `shorten` and `replace`.
        unsafe {
            if at.addr() & IS_SHORT != 0 {
                drop(Box::from_raw(at.map_addr(|at| at & !IS_SHORT).cast::<S>()));
            } else if !at.is_null() {
                drop(Box::from_raw(at));
            }
        }
    }
}

impl<T, S> Drop for Place<T, S> {
    fn drop(&mut self) {
        // SAFETY: nobody else has the table now.
        unsafe { self.free() };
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
    fn of<'a>(all: impl Iterator<Item = (usize, &'a AtomicU32)>) -> Option<ShortLog> {
        let (mut places, mut entries, mut end) = (Vec::new(), Vec::new(), 0);
        for (at, entry) in all {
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

    fn all(&self) -> impl Iterator<Item = (usize, &AtomicU32)> {
        self.places.iter().map(|&place| place as usize).zip(&self.entries)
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
    rare: Mutex<Rares>,
}

/// One entry of the log has each number. When it is used, another one can get it.
#[derive(Default)]
struct Rares {
    all: Vec<Option<Rare>>,
    free: Vec<u32>,
}

impl Rares {
    fn add(&mut self, rare: Rare) -> u32 {
        if let Some(number) = self.free.pop() {
            self.all[number as usize] = Some(rare);
            return number;
        }
        self.all.push(Some(rare));
        self.all.len() as u32 - 1
    }

    fn take(&mut self, number: u32) -> Option<Rare> {
        let rare = self.all[number as usize].take();
        if rare.is_some() {
            self.free.push(number);
        }
        rare
    }
}

impl Rare {
    /// The bytes of a text.
    fn bytes(&self) -> usize {
        if let Rare::Message(message) = self { message.bytes() } else { 0 }
    }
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
    /// After a sweep, no helper writes here. A span without a length is one that nobody needs.
    is_closed: bool,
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
    /// The chunks before this number have had spans.
    span_chunks: AtomicU32,
    /// Those of them that are free, and how often a helper took a chunk.
    free: Mutex<Vec<u32>>,
    taken: AtomicU32,
    large: Mutex<HashMap<u32, Span>>,
    /// The bytes of all messages.
    texts: AtomicUsize,
    /// How often there was a sweep. After one, no helper goes on in its chunk of spans.
    sweeps: AtomicU32,
    swept: Mutex<Swept>,
}

/// After the last sweep.
#[derive(Default, Clone, Copy)]
struct Swept {
    /// `Table::taken`, and how many chunks and bytes of texts stayed.
    taken: u32,
    chunks: u32,
    texts: usize,
}

fn locked<T>(table: &Mutex<T>) -> MutexGuard<'_, T> {
    table.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Table {
    pub(crate) fn new() -> Table {
        Table {
            logs: (0..MAX_THREADS).map(|_| Log::default()).collect(),
            spans: no_chunks(SPAN_CHUNKS),
            span_chunks: AtomicU32::new(0),
            free: Mutex::default(),
            taken: AtomicU32::new(0),
            large: Mutex::default(),
            texts: AtomicUsize::new(0),
            sweeps: AtomicU32::new(0),
            swept: Mutex::default(),
        }
    }

    /// The number of a new one in the log of this helper.
    pub(crate) fn add_rare(&self, helper: u32, rare: Rare) -> u32 {
        self.texts.fetch_add(rare.bytes(), Ordering::Relaxed);
        locked(&self.logs[helper as usize].rare).add(rare)
    }

    /// The entry of the log that had this number is used now.
    pub(crate) fn take_rare(&self, helper: u32, number: u32) -> Option<Rare> {
        let rare = locked(&self.logs[helper as usize].rare).take(number)?;
        self.texts.fetch_sub(rare.bytes(), Ordering::Relaxed);
        Some(rare)
    }

    pub(crate) fn bytes_of_texts(&self) -> usize {
        self.texts.load(Ordering::Relaxed)
    }

    pub(crate) fn sweeps(&self) -> u32 {
        self.sweeps.load(Ordering::Relaxed)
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
                    && let Some(short) = ShortLog::of(unsafe { &*chunk }.iter().enumerate())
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
            if start == end && !chunk.is_closed {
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
        let mut all = locked(&self.large);
        large.iter().for_each(|number| _ = all.remove(number));
        Some(short)
    }

    /// The first of so many numbers for new spans of a helper.
    pub(crate) fn new_spans(&self, helper: u32) -> Option<std::ops::Range<u32>> {
        let free = locked(&self.free).pop();
        let chunk = free.or_else(|| {
            let add = |count| (count < SPAN_CHUNKS as u32).then_some(count + 1);
            self.span_chunks.try_update(Ordering::Relaxed, Ordering::Relaxed, add).ok()
        })?;
        self.taken.fetch_add(1, Ordering::Relaxed);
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
            locked(&self.large).insert(number, span);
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
        locked(&self.large)[&number]
    }

    /// Whether the main thread has used a part of a log.
    #[inline(always)]
    pub(crate) fn is_used(&self, Span { helper, start, end, .. }: Span) -> bool {
        start == end || matches!(self.effect(helper, start), Effect::Used(count) if count >= end - start)
    }

    /// The numbers of the spans and of the effects.
    pub(crate) fn counts(&self) -> (usize, usize) {
        let effects = (0..MAX_THREADS as u32).map(|helper| self.size(helper) as usize).sum();
        (self.taken.load(Ordering::Relaxed) as usize * CHUNK, effects)
    }

    fn chunks_in_use(&self) -> u32 {
        self.span_chunks.load(Ordering::Relaxed) - locked(&self.free).len() as u32
    }

    /// Whether no helper gets new numbers.
    pub(crate) fn is_full(&self) -> bool {
        self.chunks_in_use() == SPAN_CHUNKS as u32
    }

    /// Whether the next collection has to look for what nobody needs. `of_all`: whether it has to be one of the whole heap.
    pub(crate) fn needs_sweep(&self, of_all: bool) -> bool {
        /// A system needs less. A sweep looks at each live thunk, so it comes only after many new spans.
        const NEW: u32 = SPAN_CHUNKS as u32 / 16;
        const TEXTS: usize = 64 << 20;
        let last = *locked(&self.swept);
        let new = self.taken.load(Ordering::Relaxed) - last.taken;
        let has_many = self.bytes_of_texts() >= TEXTS.max(2 * last.texts);
        match of_all {
            true => has_many || new >= NEW && self.chunks_in_use() >= SPAN_CHUNKS as u32 / 4 * 3,
            false => has_many || new >= NEW.max(last.chunks / 2),
        }
    }
}

/// What live thunks still need of the logs. It starts with the numbers in their states, and `sweep` frees the rest.
///
/// No other thread uses the table while it is there, and no helper evaluates anything.
pub(crate) struct Needed<'t> {
    table: &'t Table,
    /// A bit for each span, and for each entry of each log.
    spans: Vec<u64>,
    entries: Vec<Vec<u64>>,
    waiting: Vec<(u32, u32, u32)>,
}

const WORD: usize = u64::BITS as usize;

fn has_bit(bits: &[u64], at: usize) -> bool {
    bits[at / WORD] >> (at % WORD) & 1 != 0
}

impl<'t> Needed<'t> {
    pub(crate) fn new(table: &'t Table) -> Needed<'t> {
        let bits = |count: usize| vec![0; count.div_ceil(WORD)];
        Needed {
            table,
            spans: bits(table.span_chunks.load(Ordering::Relaxed) as usize * CHUNK),
            entries: (0..MAX_THREADS as u32).map(|helper| bits(table.size(helper) as usize)).collect(),
            waiting: Vec::new(),
        }
    }

    /// The state of a live thunk has this number, or something else looks like such a state.
    pub(crate) fn add(&mut self, number: u32) {
        let at = number as usize;
        let is_there =
            self.table.spans.get(at / CHUNK).is_some_and(|place| !place.at.load(Ordering::Relaxed).is_null());
        if !is_there || has_bit(&self.spans, at) {
            return;
        }
        self.add_span(number);
        while let Some((helper, mut at, end)) = self.waiting.pop() {
            while at < end {
                let bits = &mut self.entries[helper as usize][at as usize / WORD];
                let known = (*bits >> (at as usize % WORD)).trailing_ones();
                if known != 0 {
                    at += known;
                    continue;
                }
                *bits |= 1 << (at as usize % WORD);
                at += match self.table.effect(helper, at) {
                    Effect::Used(count) => count,
                    Effect::Span(number) => {
                        if !has_bit(&self.spans, number as usize) {
                            self.add_span(number);
                        }
                        1
                    }
                    _ => 1,
                };
            }
        }
    }

    fn add_span(&mut self, number: u32) {
        self.spans[number as usize / WORD] |= 1 << (number as usize % WORD);
        let span = self.table.span(number);
        if !self.table.is_used(span) {
            self.waiting.push((span.helper, span.start, span.end));
        }
    }

    /// Frees all that nobody needs. After this, a helper has to take a new chunk before it makes a span.
    pub(crate) fn sweep(self) {
        let table = self.table;
        for (helper, live) in (0..).zip(&self.entries) {
            self.sweep_log(helper, live);
        }
        locked(&table.large).retain(|&number, _| has_bit(&self.spans, number as usize));
        let mut free = locked(&table.free);
        for (chunk, live) in (0..).zip(self.spans.chunks(CHUNK / WORD)) {
            let place = &table.spans[chunk as usize];
            if place.at.load(Ordering::Relaxed).is_null() {
                continue;
            }
            if live.iter().all(|&bits| bits == 0) {
                // SAFETY: nobody has a number of this chunk.
                unsafe { place.free() };
                free.push(chunk);
                continue;
            }
            // SAFETY: nobody else uses the table now.
            unsafe { place.sweep(live) };
        }
        drop(free);
        table.sweeps.fetch_add(1, Ordering::Relaxed);
        table.shorten();
        let (taken, texts) = (table.taken.load(Ordering::Relaxed), table.bytes_of_texts());
        *locked(&table.swept) = Swept { taken, chunks: table.chunks_in_use(), texts };
    }

    fn sweep_log(&self, helper: u32, live: &[u64]) {
        let Some(chunks) = self.table.logs[helper as usize].chunks.get() else { return };
        let size = self.table.size(helper) as usize;
        let drop_entry = |entry: &AtomicU32, count: usize| {
            if let Effect::Rare(number) = Effect::of(entry.load(Ordering::Relaxed)) {
                self.table.take_rare(helper, number);
            }
            entry.store(Effect::Used(count as u32).entry().expect("a small number"), Ordering::Relaxed);
        };
        for (place, first) in chunks[..size.div_ceil(CHUNK)].iter().zip((0..).step_by(CHUNK)) {
            let mut end = CHUNK.min(size - first);
            // SAFETY: the log has entries there.
            match unsafe { place.form() } {
                Form::Long(chunk) => {
                    for at in (0..end).rev() {
                        if has_bit(live, first + at) {
                            end = at;
                        } else {
                            // SAFETY: nobody else uses it now.
                            drop_entry(unsafe { &(*chunk)[at] }, end - at);
                        }
                    }
                }
                Form::Short(chunk) => {
                    for (at, entry) in chunk.all().collect::<Vec<_>>().into_iter().rev() {
                        match Effect::of(entry.load(Ordering::Relaxed)) {
                            _ if has_bit(live, first + at) => end = at,
                            // This entry also stands for the next ones, and one of them can be live.
                            Effect::Used(count) => end = at + count as usize,
                            _ => drop_entry(entry, end - at),
                        }
                    }
                    let shorter = ShortLog::of(chunk.all()).expect("it has less entries than before");
                    // SAFETY: as here.
                    unsafe { place.replace(shorter) };
                }
            }
        }
    }
}

impl Place<SpanChunk, ShortSpans> {
    /// Forgets the spans of a chunk without a bit. Nobody else uses the table now.
    unsafe fn sweep(&self, live: &[u64]) {
        let dead = (0..CHUNK).filter(|&at| !has_bit(live, at));
        // SAFETY: the chunk is there, as the caller says.
        unsafe {
            match self.form() {
                Form::Long(chunk) => {
                    (*chunk).is_closed = true;
                    dead.for_each(|at| (&raw mut (*chunk).spans[at]).write([0, 0]));
                }
                Form::Short(chunk) => {
                    let mut short =
                        ShortSpans { helper: chunk.helper, heights: chunk.heights, open: chunk.open.clone() };
                    dead.for_each(|at| short.heights[at] = 0);
                    short.open.retain(|open| has_bit(live, open.0 as usize));
                    self.replace(short);
                }
            }
        }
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

    /// The whole log of a helper: names, and a message, a walk or a span of another helper here and there.
    fn table_to_sweep(is_short: bool) -> (Table, Vec<Span>) {
        let (table, spans) = table_with_parts(2 * CHUNK);
        let other = table.new_spans(2).expect("a chunk").start;
        for at in 0..30 {
            let number = table.add_rare(2, Rare::Message(Kept::Trace(vec![b'x'; 10])));
            assert!(table.write(2, at, Effect::Rare(number)));
        }
        table.set_size(2, 30);
        table.set_span(other, Span { helper: 2, start: 10, end: 20, height: 7, has_message: true });
        table.replace(1, 505, Effect::Span(other));
        if is_short {
            spans.iter().enumerate().filter(|&(i, _)| i % 11 != 6).for_each(|(_, &span)| use_part(&table, span));
            table.shorten();
            assert!(table.spans[0].long().is_none() && table.spans[1].long().is_none());
        }
        (table, spans)
    }

    #[test]
    fn a_sweep_keeps_what_live_thunks_need() {
        for is_short in [false, true] {
            // The spans 50 and 61 have the number 6 in `i % 11`, and 50 needs one of another helper.
            let (table, spans) = table_to_sweep(is_short);
            let effects = |span: Span| (span.start..span.end).map(|at| table.effect(1, at)).collect::<Vec<_>>();
            let before = [50, 61].map(|i| effects(spans[i]));
            let mut needed = Needed::new(&table);
            needed.add(50);
            needed.add(61);
            // Something that only looks like a number.
            needed.add(table.counts().0 as u32 + 1000);
            needed.sweep();
            assert_eq!([50, 61].map(|i| effects(spans[i])), before);
            assert_eq!([50, 61].map(|number| table.span(number)), [spans[50], spans[61]]);
            let Effect::Span(other) = table.effect(1, 505) else { panic!("the span of the other helper") };
            assert_eq!(table.span(other).height, 7);
            assert!((0..30).all(|at| matches!(table.effect(2, at), Effect::Rare(_)) == (10..20).contains(&at)));
            assert_eq!((table.bytes_of_texts(), locked(&table.logs[2].rare).free.len()), (100, 20));
            let open: Vec<_> = (0..CHUNK).filter(|&i| !table.is_used(table.span(i as u32))).collect();
            assert_eq!(open, [50, 61]);
            // Nobody needs the second chunk, so its numbers come again, and those of the chunk with the span of the other helper do not.
            let again = table.new_spans(3).expect("a chunk");
            assert_eq!((again.start, table.counts().0), (CHUNK as u32, 4 * CHUNK));
            table.set_span(again.start, Span { helper: 3, start: 1, end: 2, ..Span::default() });
            assert_eq!(table.span(again.start).helper, 3);
            assert_eq!(table.new_spans(3).expect("a chunk").start, 3 * CHUNK as u32);
            let rare = table.add_rare(2, Rare::Folder(Box::default()));
            assert!(rare < 30 && !(10..20).contains(&rare), "{rare}");
        }
    }

    #[test]
    fn a_full_table_has_room_after_a_sweep() {
        let table = Table::new();
        let numbers: Vec<_> = (0..SPAN_CHUNKS).map(|_| table.new_spans(1).expect("a chunk").start).collect();
        assert!(table.new_spans(1).is_none() && table.is_full() && table.needs_sweep(true));
        table.set_size(1, 1);
        assert!(table.write(1, 0, Effect::Name(1)));
        table.set_span(numbers[5] + 3, Span { helper: 1, start: 0, end: 1, ..Span::default() });
        let mut needed = Needed::new(&table);
        needed.add(numbers[5] + 3);
        needed.sweep();
        assert!(!table.is_full() && !table.needs_sweep(false));
        assert_eq!((1..SPAN_CHUNKS).filter(|_| table.new_spans(1).is_none()).count(), 0);
        assert!(table.new_spans(1).is_none());
    }
}
