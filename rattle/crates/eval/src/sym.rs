//! Symbols: each different name has one number.
//!
//! The first numbers are the fixed list of Nix, in its order, because Nix compares and forces sets in the order of its
//! symbol numbers.

use crate::table::{Table, filled, give_back};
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
struct Short {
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
        (state >> 32) as u32
    }
}

#[derive(Clone, Copy)]
struct Span {
    start: u32,
    end: u32,
}

/// The number of short names that `Syms` can find without its large table. It is a power of two.
const RECENT: usize = 4096;

pub struct Syms {
    /// The last short names, by their hash.
    recent: Vec<(Short, Sym)>,
    /// `hash << 32 | symbol + 1`, or 0.
    slots: Vec<u64>,
    spans: Table<Span>,
    text: Table<u8>,
}

impl Syms {
    pub fn new() -> Syms {
        Syms::with_slots(1 << 17)
    }

    /// For a part of the names.
    pub fn small() -> Syms {
        Syms::with_slots(1 << 13)
    }

    fn with_slots(slots: usize) -> Syms {
        let mut syms = Syms::empty(slots);
        for (number, text) in FIXED.iter().enumerate() {
            assert_eq!(syms.intern(text.as_bytes()), number as Sym);
        }
        syms
    }

    /// Without the fixed list, so only `intern` gives the numbers. `slots` is a power of two.
    pub(crate) fn empty(slots: usize) -> Syms {
        // No text has this size.
        let unused = (Short { first: 0, last: 0, size: u32::MAX }, 0);
        Syms {
            recent: vec![unused; RECENT],
            slots: filled(slots, 0),
            spans: Table::growing(slots / 2),
            text: Table::growing(slots * 8),
        }
    }

    pub fn len(&self) -> usize {
        self.spans.len() as usize
    }

    pub fn bytes(&self) -> usize {
        self.slots.len() * size_of::<u64>() + self.spans.bytes() + self.text.bytes()
    }

    #[inline]
    pub fn text(&self, s: Sym) -> &[u8] {
        let span = self.spans.get(s);
        &self.text.all()[span.start as usize..span.end as usize]
    }

    /// The text for a message.
    pub fn show(&self, s: Sym) -> String {
        String::from_utf8_lossy(self.text(s)).into_owned()
    }

    #[inline]
    pub fn intern(&mut self, bytes: &[u8]) -> Sym {
        if bytes.len() > SHORT {
            return self.intern_hashed(bytes, hash(bytes));
        }
        let short = Short::new(bytes);
        let hash = short.hash();
        let place = hash as usize % RECENT;
        let (known, symbol) = self.recent[place];
        if known == short {
            return symbol;
        }
        let symbol = self.intern_hashed(bytes, hash);
        self.recent[place] = (short, symbol);
        symbol
    }

    #[inline(never)]
    fn intern_hashed(&mut self, bytes: &[u8], hash: u32) -> Sym {
        let mask = self.slots.len() - 1;
        let mut at = hash as usize;
        loop {
            let slot = self.slots[at & mask];
            if slot == 0 {
                return self.add(bytes, hash, at & mask);
            }
            if (slot >> 32) as u32 == hash && self.text(slot as u32 - 1) == bytes {
                return slot as u32 - 1;
            }
            at += 1;
        }
    }

    /// The number of a text that has one.
    pub fn find(&self, bytes: &[u8]) -> Option<Sym> {
        let hash = if bytes.len() > SHORT { hash(bytes) } else { Short::new(bytes).hash() };
        let mask = self.slots.len() - 1;
        let mut at = hash as usize;
        loop {
            let slot = self.slots[at & mask];
            if slot == 0 {
                return None;
            }
            if (slot >> 32) as u32 == hash && self.text(slot as u32 - 1) == bytes {
                return Some(slot as u32 - 1);
            }
            at += 1;
        }
    }

    #[cold]
    #[inline(never)]
    fn add(&mut self, bytes: &[u8], hash: u32, slot: usize) -> Sym {
        let symbol = self.spans.len();
        if symbol >> 28 != 0 || self.text.all().len() + bytes.len() > u32::MAX as usize {
            crate::sys::exit_full("symbol table");
        }
        let start = self.text.extend(bytes);
        self.spans.push(Span { start, end: self.text.len() });
        self.slots[slot] = (hash as u64) << 32 | (symbol + 1) as u64;
        if self.len() * 4 > self.slots.len() * 3 {
            self.grow();
        }
        symbol
    }

    fn grow(&mut self) {
        let doubled = filled(self.slots.len() * 2, 0);
        let old = std::mem::replace(&mut self.slots, doubled);
        let mask = self.slots.len() - 1;
        for &slot in &old {
            if slot != 0 {
                let mut at = (slot >> 32) as usize;
                while self.slots[at & mask] != 0 {
                    at += 1;
                }
                self.slots[at & mask] = slot;
            }
        }
        give_back(old);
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
