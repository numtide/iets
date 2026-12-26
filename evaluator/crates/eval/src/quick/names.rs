//! The names of one text, and the scopes that define them.
//!
//! It is not the symbol table of the evaluator: a name costs one look at one place, and nothing stays after the text.

use std::collections::HashSet;

/// The words that are no names, and `or`, which is one only as an attribute.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Keyword {
    No,
    If,
    Then,
    Else,
    Assert,
    With,
    Let,
    In,
    Rec,
    Inherit,
    Or,
}

/// It gives each keyword a place of its own in `KEYWORDS`. `find` checks that.
const SPREAD: u64 = 0xCD34_7433_4C6A_4885;

const KEYWORDS: [(u64, Keyword); 16] = {
    let words: [(&[u8], Keyword); 10] = [
        (b"if", Keyword::If),
        (b"then", Keyword::Then),
        (b"else", Keyword::Else),
        (b"assert", Keyword::Assert),
        (b"with", Keyword::With),
        (b"let", Keyword::Let),
        (b"in", Keyword::In),
        (b"rec", Keyword::Rec),
        (b"inherit", Keyword::Inherit),
        (b"or", Keyword::Or),
    ];
    // No word has only zero bytes.
    let mut table = [(0, Keyword::No); 16];
    let mut i = 0;
    while i < words.len() {
        let (text, keyword) = words[i];
        let mut number = 0;
        let mut k = 0;
        while k < text.len() {
            number |= (text[k] as u64) << (8 * k);
            k += 1;
        }
        let place = (number.wrapping_mul(SPREAD) >> 60) as usize;
        assert!(table[place].0 == 0);
        table[place] = (number, keyword);
        i += 1;
    }
    table
};

/// The bytes of a name of 1 to 16 bytes, with zeros after them. A longer name has a hash and its size, with `LONG`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Key {
    first: u64,
    last: u64,
}

const SHORT: usize = 16;
/// No ASCII name has this bit.
const LONG: u64 = 1 << 63;
const NOT_ASCII: u64 = 0x8080_8080_8080_8080;

/// What to keep of 16 bytes, by the size of a name.
const MASKS: [(u64, u64); SHORT + 1] = {
    let mut masks = [(0, 0); SHORT + 1];
    let mut size = 1;
    while size <= SHORT {
        masks[size] =
            if size <= 8 { (u64::MAX >> (64 - 8 * size), 0) } else { (u64::MAX, u64::MAX >> (128 - 8 * size)) };
        size += 1;
    }
    masks
};

#[inline(always)]
fn two_words(text: &[u8], at: usize) -> (u64, u64) {
    let Some(bytes) = text.get(at..).and_then(|rest| rest.first_chunk::<SHORT>()) else {
        return two_words_at_end(text, at);
    };
    let (first, last) = (bytes.first_chunk::<8>().expect("8 bytes"), bytes.last_chunk::<8>().expect("8 bytes"));
    (u64::from_le_bytes(*first), u64::from_le_bytes(*last))
}

#[cold]
#[inline(never)]
fn two_words_at_end(text: &[u8], at: usize) -> (u64, u64) {
    let mut bytes = [0; SHORT];
    let rest = &text[at..];
    bytes[..rest.len()].copy_from_slice(rest);
    two_words(&bytes, 0)
}

impl Key {
    /// The name from a byte to another one.
    #[inline(always)]
    pub fn new(text: &[u8], at: usize, end: usize) -> Key {
        let size = end - at;
        if size.wrapping_sub(1) >= SHORT {
            return Key::long(&text[at..end]);
        }
        let ((first, last), (first_mask, last_mask)) = (two_words(text, at), MASKS[size]);
        Key { first: first & first_mask, last: last & last_mask }
    }

    /// It is for the empty name, too.
    #[inline(never)]
    fn long(name: &[u8]) -> Key {
        let mut hash = 0u64;
        let (words, rest) = name.as_chunks::<8>();
        for word in words {
            hash = (hash ^ u64::from_le_bytes(*word)).wrapping_mul(SPREAD);
            hash ^= hash >> 32;
        }
        for &byte in rest {
            hash = (hash ^ byte as u64).wrapping_mul(SPREAD);
        }
        Key { first: hash, last: LONG | name.len() as u64 }
    }

    #[inline(always)]
    pub fn is_ascii(self) -> bool {
        self.last & LONG != 0 || (self.first | self.last) & NOT_ASCII == 0
    }

    #[inline(always)]
    fn hash(self) -> u64 {
        (self.first ^ self.last.rotate_left(29)).wrapping_mul(SPREAD)
    }

    #[inline(always)]
    pub fn keyword(self) -> Keyword {
        let (text, keyword) = KEYWORDS[(self.first.wrapping_mul(SPREAD) >> 60) as usize];
        if text == self.first { keyword } else { Keyword::No }
    }
}

/// The place of a name in the table.
pub type Name = u32;

#[derive(Clone, Copy)]
struct Entry {
    key: Key,
    /// How many scopes around this place define the name. One of them is for the names that each file has.
    defined: u32,
    /// The number of the last list of names that had it.
    seen_in: u32,
    /// Where the text has the name. Both are 0 if it has the name with escapes.
    at: u32,
    end: u32,
}

const UNUSED: Entry = Entry { key: Key { first: 0, last: 0 }, defined: 0, seen_in: 0, at: 0, end: 0 };

pub struct Names {
    entries: Vec<Entry>,
    /// The number of places for this text, minus 1.
    mask: usize,
    count: usize,
    is_full: bool,
    lists: u32,
    /// The names that each file has.
    globals: HashSet<Vec<u8>>,
    /// The short ones again, by their hash.
    short_globals: Vec<Key>,
    /// The names of `scopedImport`, for this text.
    extra: Vec<Vec<u8>>,
}

const GLOBAL_PLACES: usize = 1024;
const LEAST_ROOM: usize = 64;
const MOST_ROOM: usize = 1 << 14;

impl Names {
    pub fn new<'n>(globals: impl Iterator<Item = &'n [u8]>) -> Names {
        let mut names = Names {
            entries: vec![UNUSED; LEAST_ROOM],
            mask: LEAST_ROOM - 1,
            count: 0,
            is_full: false,
            lists: 0,
            globals: HashSet::new(),
            short_globals: vec![UNUSED.key; GLOBAL_PLACES],
            extra: Vec::new(),
        };
        globals.for_each(|name| names.add_global(name));
        names
    }

    fn add_global(&mut self, name: &[u8]) {
        if !self.globals.insert(name.to_vec()) {
            return;
        }
        assert!(self.globals.len() < GLOBAL_PLACES / 2);
        let key = Key::new(name, 0, name.len());
        let mut place = key.hash() as usize >> 40;
        while self.short_globals[place % GLOBAL_PLACES] != UNUSED.key {
            place += 1;
        }
        self.short_globals[place % GLOBAL_PLACES] = key;
    }

    #[inline(always)]
    fn is_global(&self, key: Key, text: &[u8]) -> bool {
        let mut place = key.hash() as usize >> 40;
        loop {
            let global = self.short_globals[place % GLOBAL_PLACES];
            if global == key {
                return key.last & LONG == 0 || self.globals.contains(text);
            }
            if global == UNUSED.key {
                return false;
            }
            place += 1;
        }
    }

    /// The room that a text of this size needs, if its names are not too many.
    pub fn room_for(size: usize) -> usize {
        (size / 16).next_power_of_two().clamp(LEAST_ROOM, MOST_ROOM)
    }

    /// Forgets all names and scopes. `room` is a power of two.
    pub fn begin(&mut self, room: usize, extra: &[Vec<u8>]) {
        self.extra.clear();
        self.extra.extend_from_slice(extra);
        if self.entries.len() < room {
            self.entries = vec![UNUSED; room];
        } else {
            self.entries[..room].fill(UNUSED);
        }
        (self.mask, self.count, self.lists) = (room - 1, 0, 0);
        self.is_full = false;
    }

    #[inline(always)]
    pub fn is_full(&self) -> bool {
        self.is_full
    }

    /// The place of a name. If the table is full after that, all numbers are wrong.
    #[inline(always)]
    pub fn number(&mut self, text: &[u8], at: usize, end: usize, key: Key) -> Name {
        let mut place = (key.hash() >> 32) as usize & self.mask;
        loop {
            let entry = &self.entries[place];
            if entry.key == key && (key.last & LONG == 0 || is_same(text, entry, at, end)) {
                return place as Name;
            }
            if entry.key == UNUSED.key {
                return self.add(place, text, at, end, key);
            }
            place = (place + 1) & self.mask;
        }
    }

    /// The place of a name with escapes. `None` means "not sure".
    pub fn number_of_escaped(&mut self, name: &[u8]) -> Option<Name> {
        let key = Key::new(name, 0, name.len());
        key.is_ascii().then(|| self.number(&[], 0, 0, key))
    }

    /// Whether no other name can have the same number. A long name with escapes has only its hash.
    #[inline(always)]
    pub fn is_sure(&self, name: Name) -> bool {
        let entry = &self.entries[name as usize];
        entry.end != 0 || entry.key.last & LONG == 0
    }

    #[inline(never)]
    fn add(&mut self, place: usize, text: &[u8], at: usize, end: usize, key: Key) -> Name {
        if self.count * 4 > self.mask * 3 {
            // Without places that are free, a search takes too long.
            self.entries[..=self.mask].fill(UNUSED);
            (self.count, self.is_full) = (0, true);
        }
        self.count += 1;
        let name = &text[at..end];
        let is_known = self.is_global(key, name) || self.extra.iter().any(|extra| extra == name);
        self.entries[place] = Entry { key, defined: is_known as u32, seen_in: 0, at: at as u32, end: end as u32 };
        place as Name
    }

    #[inline(always)]
    pub fn is_defined(&self, name: Name) -> bool {
        self.entries[name as usize].defined != 0
    }

    #[inline(always)]
    pub fn define(&mut self, name: Name) {
        self.entries[name as usize].defined += 1;
    }

    #[inline(always)]
    pub fn undefine(&mut self, name: Name) {
        let defined = &mut self.entries[name as usize].defined;
        *defined = defined.wrapping_sub(1);
    }

    #[inline(always)]
    pub fn new_list(&mut self) {
        self.lists += 1;
    }

    /// Whether the current list has the name already.
    #[inline(always)]
    pub fn is_double(&mut self, name: Name) -> bool {
        std::mem::replace(&mut self.entries[name as usize].seen_in, self.lists) == self.lists
    }
}

#[inline(never)]
fn is_same(text: &[u8], entry: &Entry, at: usize, end: usize) -> bool {
    entry.end == 0 || end == 0 || text[entry.at as usize..entry.end as usize] == text[at..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(names: &mut Names, text: &str, name: &str) -> Name {
        let at = text.find(name).unwrap();
        names.number(text.as_bytes(), at, at + name.len(), Key::new(text.as_bytes(), at, at + name.len()))
    }

    #[test]
    fn a_name_has_one_number() {
        let text =
            "a ab b aaaaaaaa aaaaaaab aaaaaaaaaaaaaaaa aaaaaaaaaaaaaaab a-very-long-name-1 a-very-long-name-2 true x";
        let mut names = Names::new([&b"true"[..], b"a-very-long-name-2"].into_iter());
        names.begin(64, &[b"x".to_vec()]);
        let words: Vec<&str> = text.split(' ').collect();
        let numbers: Vec<Name> = words.iter().map(|word| number(&mut names, &format!("{word} {text}"), word)).collect();
        for (i, a) in numbers.iter().enumerate() {
            assert!(numbers[..i].iter().all(|b| a != b), "{}", words[i]);
            assert_eq!(names.is_defined(*a), matches!(words[i], "true" | "x" | "a-very-long-name-2"), "{}", words[i]);
        }
    }

    #[test]
    fn a_name_with_escapes_is_the_same_name() {
        let text = "short a-very-long-name-1";
        let mut names = Names::new(std::iter::empty());
        names.begin(64, &[]);
        let short = number(&mut names, text, "short");
        assert_eq!(names.number_of_escaped(b"short"), Some(short));
        assert_eq!(names.number_of_escaped("\u{e9}".as_bytes()), None);
        let escaped = names.number_of_escaped(b"a-very-long-name-1").unwrap();
        assert!(names.is_sure(short) && !names.is_sure(escaped));
        assert_eq!(number(&mut names, text, "a-very-long-name-1"), escaped);
    }

    #[test]
    fn each_keyword_is_found() {
        let words = ["if", "then", "else", "assert", "with", "let", "in", "rec", "inherit", "or"];
        let found = words.map(|word| Key::new(word.as_bytes(), 0, word.len()).keyword());
        assert!(found.iter().enumerate().all(|(i, &word)| word != Keyword::No && !found[..i].contains(&word)));
        for word in ["i", "iff", "inherits", "inherit-inherit-inherit", "In", "orr", ""] {
            assert_eq!(Key::new(word.as_bytes(), 0, word.len()).keyword(), Keyword::No, "{word}");
        }
    }

    #[test]
    fn a_full_table_says_so() {
        let mut names = Names::new(std::iter::empty());
        names.begin(64, &[]);
        let texts: Vec<String> = (0..100).map(|i| format!("n{i}")).collect();
        for name in &texts {
            number(&mut names, name, name);
            // Else each search looks at all places.
            assert!(names.entries.iter().filter(|entry| entry.key == UNUSED.key).count() >= 15, "{name}");
        }
        assert!(names.is_full());
        names.begin(256, &[]);
        texts.iter().for_each(|name| _ = number(&mut names, name, name));
        assert!(!names.is_full());
    }
}
