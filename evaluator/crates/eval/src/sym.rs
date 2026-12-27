//! Symbols: each different name has one number.
//!
//! The first numbers are the fixed list of Nix, in its order, because Nix compares and forces sets in the order of its
//! symbol numbers.

use crate::par::{self, Shared};
use crate::table::{Slots, Table, free_place};
use crate::word::Sym;

macro_rules! fixed_symbols {
    ($($name:ident = $text:literal,)*) => {
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        #[repr(u32)]
        enum Fixed { $($name),* }
        $(pub const $name: Sym = Fixed::$name as Sym;)*
        const FIXED: &[&str] = &[$($text),*];
    };
}

// `StaticEvalSymbols` in N/include/nix/expr/eval.hh, up to BODY. Then the words that the lexer knows.
fixed_symbols! {
    WITH_SET = "<with>",
    OUT_PATH = "outPath",
    DRV_PATH = "drvPath",
    TYPE = "type",
    META = "meta",
    NAME = "name",
    VALUE = "value",
    SYSTEM = "system",
    OVERRIDES = "__overrides",
    OUTPUTS = "outputs",
    OUTPUT_NAME = "outputName",
    IGNORE_NULLS = "__ignoreNulls",
    FILE = "file",
    LINE = "line",
    COLUMN = "column",
    FUNCTOR = "__functor",
    TO_STRING = "__toString",
    RIGHT = "right",
    WRONG = "wrong",
    STRUCTURED_ATTRS = "__structuredAttrs",
    JSON = "__json",
    ALLOWED_REFERENCES = "allowedReferences",
    ALLOWED_REQUISITES = "allowedRequisites",
    DISALLOWED_REFERENCES = "disallowedReferences",
    DISALLOWED_REQUISITES = "disallowedRequisites",
    MAX_SIZE = "maxSize",
    MAX_CLOSURE_SIZE = "maxClosureSize",
    BUILDER = "builder",
    ARGS = "args",
    CONTENT_ADDRESSED = "__contentAddressed",
    IMPURE = "__impure",
    OUTPUT_HASH = "outputHash",
    OUTPUT_HASH_ALGO = "outputHashAlgo",
    OUTPUT_HASH_MODE = "outputHashMode",
    EXPORT_REFERENCES_GRAPH = "exportReferencesGraph",
    RECURSE_FOR_DERIVATIONS = "recurseForDerivations",
    DESCRIPTION = "description",
    SELF = "self",
    EPSILON = "",
    START_SET = "startSet",
    OPERATOR = "operator",
    KEY = "key",
    PATH = "path",
    PREFIX = "prefix",
    OUTPUT_SPECIFIED = "outputSpecified",
    REQUIRED_SYSTEM_FEATURES = "requiredSystemFeatures",
    SUB = "__sub",
    LESS_THAN = "__lessThan",
    MUL = "__mul",
    DIV = "__div",
    OR = "or",
    FIND_FILE = "__findFile",
    NIX_PATH = "__nixPath",
    BODY = "body",
    IF = "if",
    THEN = "then",
    ELSE = "else",
    ASSERT = "assert",
    WITH = "with",
    LET = "let",
    IN = "in",
    REC = "rec",
    INHERIT = "inherit",
    CUR_POS = "__curPos",
}

/// The keywords are the symbols from `IF` to `INHERIT`, in this order.
pub const FIRST_KEYWORD: Sym = IF;
pub const KEYWORDS: u32 = INHERIT - IF + 1;

const SPREAD: u64 = 0x9E37_79B9_7F4A_7C15;

#[inline(always)]
pub(crate) fn mix(state: u64, word: u64) -> u64 {
    let state = (state ^ word).wrapping_mul(SPREAD);
    state ^ state >> 29
}

#[inline(always)]
fn word_at(bytes: &[u8], at: usize) -> u64 {
    match bytes[at..].first_chunk::<8>() {
        Some(word) => u64::from_le_bytes(*word),
        None => 0,
    }
}

/// The last bytes that do not fill a word of 8, as one number.
#[inline(always)]
fn tail(bytes: &[u8], rest: &[u8]) -> u64 {
    if bytes.len() >= 8 {
        return word_at(bytes, bytes.len() - 8);
    }
    if let (Some(first), Some(last)) = (rest.first_chunk::<4>(), rest.last_chunk::<4>()) {
        return u32::from_le_bytes(*first) as u64 | (u32::from_le_bytes(*last) as u64) << 32;
    }
    rest[0] as u64 | (rest[rest.len() / 2] as u64) << 8 | (rest[rest.len() - 1] as u64) << 16
}

#[inline(always)]
pub fn hash(bytes: &[u8]) -> u32 {
    let mut state = (bytes.len() as u64).wrapping_mul(SPREAD);
    let (words, rest) = bytes.as_chunks::<8>();
    for word in words {
        state = mix(state, u64::from_le_bytes(*word));
    }
    if !rest.is_empty() {
        state = mix(state, tail(bytes, rest));
    }
    (state >> 16) as u32
}

/// A text of at most `SHORT` bytes: its length and two words that hold all its bytes, some of them twice.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Short {
    first: u64,
    last: u64,
    size: u32,
}

const SHORT: usize = 16;

impl Short {
    #[inline(always)]
    fn new(bytes: &[u8]) -> Short {
        let size = bytes.len() as u32;
        if let (Some(first), Some(last)) = (bytes.first_chunk::<8>(), bytes.last_chunk::<8>()) {
            return Short { first: u64::from_le_bytes(*first), last: u64::from_le_bytes(*last), size };
        }
        Short { first: if bytes.is_empty() { 0 } else { tail(bytes, bytes) }, last: 0, size }
    }

    #[inline(always)]
    fn hash(self) -> u32 {
        let state = (self.first ^ self.last.rotate_left(29)).wrapping_add(self.size as u64).wrapping_mul(SPREAD);
        // Without the second part, names such as `key-1`, `key-2`, .. get places side by side.
        (state >> 32 ^ state >> 47) as u32
    }
}

#[derive(Clone, Copy)]
struct Span {
    start: u32,
    end: u32,
}

/// The number of short names that `Syms` can find without its large table. It is a power of two.
const RECENT: usize = 2048;

const SLOTS: usize = 1 << 17;
/// A symbol has 28 bits in a word.
pub(crate) const MOST: usize = 1 << 28;
/// No text has this size.
const NOTHING: (Short, Sym) = (Short { first: 0, last: 0, size: u32::MAX }, 0);

pub(crate) type Recent = Vec<(Short, Sym)>;

pub(crate) fn nothing_recent() -> Recent {
    vec![NOTHING; RECENT]
}

pub struct Syms {
    /// The last short names of this thread, by their hash. See `team::Caches`.
    pub(crate) recent: Recent,
    /// How many symbols `intern_part` made in this thread.
    parts: usize,
    all: Shared<Names>,
}

/// How much an image has.
#[derive(Clone, Copy)]
pub(crate) struct NameSizes {
    pub count: u32,
    pub bytes: u32,
}

/// The size of the table in an image. It has room for new names.
pub(crate) fn slots_for(names: usize) -> usize {
    (2 * names).next_power_of_two()
}

/// The table for these names, which have the numbers from 0 on.
pub(crate) fn slots_of<'t>(names: impl ExactSizeIterator<Item = &'t [u8]>) -> Vec<u64> {
    let mut slots = vec![0; slots_for(names.len())];
    let mask = slots.len() - 1;
    for (number, name) in names.enumerate() {
        let hash = hash_of_name(name);
        let mut at = hash as usize & mask;
        while slots[at] != 0 {
            at = (at + 1) & mask;
        }
        slots[at] = slot_of(hash, number as Sym);
    }
    slots
}

/// The hash of a name in `Names`.
#[inline(always)]
fn hash_of_name(bytes: &[u8]) -> u32 {
    if bytes.len() > SHORT { hash(bytes) } else { Short::new(bytes).hash() }
}

/// Whether each search in the table ends, at one of the first `count` names or at a free place.
fn is_table(slots: &[u64], count: u32) -> bool {
    let (mut used, mut most) = (0, 0);
    for &slot in slots {
        used += (slot as u32 != 0) as u32;
        most = most.max(slot as u32);
    }
    most <= count && used as usize <= slots.len() / 4 * 3
}

#[inline(always)]
fn slot_of(hash: u32, symbol: Sym) -> u64 {
    (hash as u64) << 32 | (symbol + 1) as u64
}

struct Names {
    /// `hash << 32 | symbol + 1`, or 0.
    slots: Slots<u64>,
    spans: Table<Span>,
    text: Table<u8>,
}

impl Syms {
    /// For one thread.
    pub fn new() -> Syms {
        Syms::empty(SLOTS).with_fixed()
    }

    /// For one thread and one text.
    pub fn for_text(text: &[u8]) -> Syms {
        Syms::empty((text.len() / 4).next_power_of_two().clamp(1 << 10, SLOTS)).with_fixed()
    }

    /// For all threads of an evaluation.
    pub(crate) fn shared() -> Syms {
        let spans = Table::shared("symbol table", MOST, SLOTS / 2);
        let text = Table::shared("symbol table", u32::MAX as usize, SLOTS * 8);
        Syms::with(Names { slots: Slots::small(SLOTS, 0), spans, text }).with_fixed()
    }

    /// For one thread, without the fixed list. So only `intern` gives the numbers. `slots` is a power of two.
    pub(crate) fn empty(slots: usize) -> Syms {
        let (spans, text) = (Table::growing(slots / 2), Table::growing(slots * 8));
        Syms::with(Names { slots: Slots::new(slots, 0), spans, text })
    }

    fn with(names: Names) -> Syms {
        Syms { recent: nothing_recent(), parts: 0, all: Shared::new(names) }
    }

    fn with_fixed(mut self) -> Syms {
        for (number, text) in FIXED.iter().enumerate() {
            assert_eq!(self.intern(text.as_bytes()), number as Sym);
        }
        self
    }

    /// The same symbols for a helper thread.
    pub fn again(&self, helper: u32) -> Syms {
        Syms { recent: Vec::new(), parts: 0, all: self.all.again(helper) }
    }

    pub fn len(&self) -> usize {
        let _lock = self.all.lock();
        self.all.spans.len() as usize
    }

    pub fn bytes(&self) -> usize {
        let _lock = self.all.lock();
        self.all.slots.bytes() + self.all.spans.bytes() + self.all.text.bytes()
    }

    #[inline]
    pub fn text(&self, s: Sym) -> &[u8] {
        let span = self.all.spans.get(s);
        self.all.text.part(span.start, span.end - span.start)
    }

    /// The text for a message.
    pub fn show(&self, s: Sym) -> String {
        String::from_utf8_lossy(self.text(s)).into_owned()
    }

    pub fn intern(&mut self, bytes: &[u8]) -> Sym {
        self.intern_here(bytes)
    }

    /// As `intern`, for the few places that call it most.
    #[inline(always)]
    pub fn intern_here(&mut self, bytes: &[u8]) -> Sym {
        self.intern_by(bytes, |names, hash| Some(names.intern_hashed(bytes, hash))).expect("a symbol")
    }

    /// For a text that perhaps no name has. Nothing frees a symbol, so there are not many new ones for such texts.
    #[inline]
    pub(crate) fn intern_part(&mut self, bytes: &[u8]) -> Option<Sym> {
        const MOST_PARTS: usize = 1 << 17;
        self.intern_by(bytes, |names, hash| names.intern_new(bytes, hash, MOST_PARTS))
    }

    #[inline(always)]
    fn intern_by(&mut self, bytes: &[u8], make: impl FnOnce(&mut Syms, u32) -> Option<Sym>) -> Option<Sym> {
        if bytes.len() > SHORT {
            return make(self, hash(bytes));
        }
        let short = Short::new(bytes);
        let hash = short.hash();
        let place = hash as usize % RECENT;
        let (known, symbol) = self.recent[place];
        if known == short {
            return Some(symbol);
        }
        let symbol = make(self, hash)?;
        self.recent[place] = (short, symbol);
        Some(symbol)
    }

    #[inline(never)]
    fn intern_new(&mut self, bytes: &[u8], hash: u32, most: usize) -> Option<Sym> {
        match self.look(bytes, hash) {
            Ok(symbol) => Some(symbol),
            Err(_) if self.parts == most => None,
            Err(place) => {
                self.parts += 1;
                Some(self.add(bytes, hash, place))
            }
        }
    }

    #[inline(never)]
    fn intern_hashed(&mut self, bytes: &[u8], hash: u32) -> Sym {
        match self.look(bytes, hash) {
            Ok(symbol) => symbol,
            Err(place) => self.add(bytes, hash, place),
        }
    }

    /// Gives the names of an image the next numbers, all at once: an image can have a hundred thousand. `read` fills the ends of
    /// the names, their bytes, and the table for all names of this evaluator. If it says that this is wrong, or if a number is,
    /// nothing changes. Before other threads start.
    pub(crate) fn add_stored(
        &mut self,
        sizes: NameSizes,
        read: impl FnOnce(&mut [u32], &mut [u8], &mut [u64]) -> bool,
    ) -> bool {
        let _lock = self.all.lock();
        let names = &mut *self.all;
        let (first, start) = (names.spans.len(), names.text.len());
        let (count, bytes) = (sizes.count as usize, sizes.bytes as usize);
        if first as usize + count > MOST || start as usize + bytes > u32::MAX as usize {
            return false;
        }
        let mut ends = vec![0; count];
        names.text.fill_up(start as usize + bytes, 0);
        let mut slots = Slots::new(slots_for(first as usize + count), 0);
        let is_good = read(&mut ends, &mut names.text.all_mut()[start as usize..], slots.all_mut())
            && ends.is_sorted()
            && ends.last().is_none_or(|&end| end <= sizes.bytes)
            && is_table(slots.all_mut(), first + sizes.count);
        if !is_good {
            names.text.truncate(start);
            return false;
        }
        let spans = names.spans.len() as usize;
        names.spans.fill_up(spans + count, Span { start, end: start });
        let mut last = start;
        for (span, end) in names.spans.all_mut()[spans..].iter_mut().zip(ends) {
            *span = Span { start: last, end: start + end };
            last = start + end;
        }
        names.slots = slots;
        true
    }

    /// The number of a text that has one.
    pub fn find(&self, bytes: &[u8]) -> Option<Sym> {
        self.look(bytes, hash_of_name(bytes)).ok()
    }

    /// The number of a text, or the free place for it.
    #[inline(always)]
    fn look(&self, bytes: &[u8], hash: u32) -> Result<Sym, *mut u64> {
        let slots = self.all.slots.view();
        let mut at = hash as usize;
        loop {
            // SAFETY: a place of the table.
            let slot = unsafe { par::read_both(slots.place(at) as *const u32) };
            if slot == 0 {
                return Err(slots.place(at));
            }
            if (slot >> 32) as u32 == hash && self.text(slot as u32 - 1) == bytes {
                return Ok(slot as u32 - 1);
            }
            at += 1;
        }
    }

    #[cold]
    #[inline(never)]
    fn add(&mut self, bytes: &[u8], hash: u32, place: *mut u64) -> Sym {
        let _lock = self.all.lock();
        match par::look_again(place, || self.look(bytes, hash)) {
            Ok(symbol) => symbol,
            Err(place) => self.all.add(bytes, hash, place),
        }
    }
}

impl Names {
    fn add(&mut self, bytes: &[u8], hash: u32, place: *mut u64) -> Sym {
        let symbol = self.spans.len();
        if symbol as usize == MOST || self.text.len() as usize + bytes.len() > u32::MAX as usize {
            crate::sys::exit_full("symbol table");
        }
        let start = self.text.extend(bytes);
        self.spans.push(Span { start, end: self.text.len() });
        // SAFETY: a free place. A reader that sees the symbol finds its text.
        unsafe { par::publish_both(place as *mut u32, slot_of(hash, symbol)) };
        if self.spans.len() as usize * 4 > self.slots.len() * 3 {
            self.slots.grow(0, |old, new| {
                for at in 0..=old.mask {
                    // SAFETY: places of both tables.
                    unsafe {
                        let slot = *old.place(at);
                        if slot != 0 {
                            *free_place(new, (slot >> 32) as u32) = slot;
                        }
                    }
                }
            });
        }
        symbol
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_number_for_each_text() {
        let mut syms = Syms::new();
        let names: Vec<String> = (0..if cfg!(miri) { 200 } else { 200_000 }).map(|i| format!("name-{i}")).collect();
        let numbers: Vec<Sym> = names.iter().map(|name| syms.intern(name.as_bytes())).collect();
        for (name, &number) in names.iter().zip(&numbers) {
            assert_eq!(syms.intern(name.as_bytes()), number);
            assert_eq!(syms.find(name.as_bytes()), Some(number));
            assert_eq!(syms.text(number), name.as_bytes());
        }
        assert_eq!(syms.intern(b"outPath"), OUT_PATH);
        assert_eq!(syms.text(EPSILON), b"");
        assert_eq!(syms.text(INHERIT), b"inherit");
    }

    #[test]
    fn short_texts_with_the_same_bytes() {
        let mut syms = Syms::new();
        let texts: Vec<Vec<u8>> = (0..20).flat_map(|n| [vec![0; n], vec![b'a'; n], (0..n as u8).collect()]).collect();
        let numbers: Vec<Sym> = texts.iter().map(|text| syms.intern(text)).collect();
        for (text, &number) in texts.iter().zip(&numbers) {
            assert_eq!(syms.text(number), text);
            assert_eq!(syms.intern(text), number);
        }
    }

    #[test]
    fn hash_sees_every_byte() {
        for size in 1..40usize {
            let zero = vec![0u8; size];
            for at in 0..size {
                let mut one = zero.clone();
                one[at] = 1;
                assert_ne!(hash(&zero), hash(&one), "{size} {at}");
            }
        }
    }
}
