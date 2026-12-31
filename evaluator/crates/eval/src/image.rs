//! Compiled code that a later process can use.
//!
//! An image has the code of files, a *tape* for each one, and the names of files (`names.rs`). A tape is no copy of the tables: `load.rs` goes through it one time
//! and adds its entries to the tables of this process, as `gen.rs` does. So all other modules see code as if it was compiled now,
//! and code from an image can lie beside new code. Nothing in a tape is an address or a number of this process:
//!
//! - A body, a set or a late value has its number in the file.
//! - A symbol has its number in the image. This process gives the same numbers to the symbols of the image when it starts, before
//!   it reads the first file. The order of these numbers decides about the slots of names, so an image never changes the order.
//! - An object that `define_builtins` made, such as `builtins`, has the name of its global. All other objects are texts and
//!   numbers of the file. Code with another word of the heap does not go into an image: only `scopedImport` makes it.
//!
//! What an image can say:
//!
//! - It has a file by its path *and* its text. The evaluator reads the text first, after the rules for access.
//! - Its place has a hash of all that decides about code: the source of the evaluator, the settings, the builtins. The image has
//!   this hash, too, so it is good only at its place.
//! - It has no file that only its owner can read. After 14 days the next run writes a new image that has only what this run used,
//!   so nothing of a file that is gone stays for ever.
//! - Each tape has a hash, for damage. A hash does not help against somebody who writes an image, so `load.rs` checks each number,
//!   and `verify.rs` checks the code. A wrong image can then give wrong values, but no wrong address.
//!
//! Each failure means that the file is compiled. An image that somebody made with care can still end the evaluator. A host then
//! has to delete it.

mod load;
mod names;
mod save;
#[cfg(test)]
mod tests;

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

use native::cache::{self, Key};
use native::sha256::Sha256;

use crate::check::CheckMode;
use crate::sym::{NameSizes, slots_for};
use crate::vm::{Options, Vm};
use crate::word::*;

/// The first words of an image. The last one has the version of the form.
const START: [u32; 2] = [0x6378_696E, 4];
/// See `Head`.
const HEAD_WORDS: usize = 28;
/// An image that began so many days ago gets a new start.
const MOST_DAYS: u32 = 14;
/// The words of an `Entry`.
const ENTRY_WORDS: usize = 10;
/// No image is larger. `save.rs` leaves old files out then.
const MOST_BYTES: usize = 64 << 20;

/// 128 bits.
pub(crate) type Hash = [u64; 2];

/// Random numbers of an image, so nobody can make two texts with one hash.
#[derive(Clone, Copy)]
struct Keys([u64; 4]);

/// The tape of a file, or the names of one.
#[derive(Clone, Copy)]
struct Entry {
    /// `Keys::of_code` or `Keys::of_names`.
    file: Hash,
    /// The hash of the tape.
    hash: Hash,
    /// Where it starts in the image, and its size, in words.
    at: u32,
    size: u32,
}

struct Image {
    place: Key,
    /// When it began: days since 1970.
    day: u32,
    /// The words of its names.
    name_words: usize,
    keys: Keys,
    /// The number of the first symbol of the image, and of the first one that is not in it.
    symbols: (Sym, Sym),
    /// Sorted by `file`.
    entries: Vec<Entry>,
}

/// The fields of `Vm` for this module.
#[derive(Default)]
pub(crate) struct Images {
    /// `None` if there is no place for images.
    image: Option<Arc<Image>>,
    tape: Vec<u32>,
    counts: Arc<Counts>,
}

/// What happened to the files that an image has.
#[derive(Default)]
struct Counts {
    loaded: AtomicU32,
    /// Damaged, or not as this evaluator writes it.
    refused: AtomicU32,
}

/// A file whose code can go into an image.
#[derive(Clone, Copy)]
pub(crate) struct Kept {
    pub file: FileId,
    pub body: BodyId,
    pub hash: Hash,
}

impl Images {
    pub fn again(&self) -> Images {
        Images { image: self.image.clone(), tape: Vec::new(), counts: Arc::clone(&self.counts) }
    }
}

impl Keys {
    fn new() -> Keys {
        Keys([(); 4].map(|()| RandomState::new().hash_one(0)))
    }

    /// The lowest bit of a key says whether the entry has code or names.
    fn of_code(self, path: &[u8], text: &[u8]) -> Hash {
        let [first, second] = self.hash(&[path, text]);
        [first & !1, second]
    }

    fn of_names(self, text: &[u8]) -> Hash {
        let [first, second] = self.hash(&[text]);
        [first | 1, second]
    }

    fn hash(self, parts: &[&[u8]]) -> Hash {
        let Keys(keys) = self;
        let mut sums = [keys[2], keys[3]];
        for part in parts {
            sums[0] ^= part.len() as u64;
            let mut add = |part: &[u8; 32]| {
                let words = part.as_chunks::<8>().0;
                let word = |i: usize| u64::from_le_bytes(words[i]);
                let (a, b) = (mixed(word(0) ^ keys[0], word(1) ^ sums[0]), mixed(word(2) ^ keys[1], word(3) ^ sums[1]));
                sums = [a.wrapping_add(b.rotate_left(32)), b ^ a];
            };
            let (blocks, rest) = part.as_chunks::<32>();
            blocks.iter().for_each(&mut add);
            let mut last = [0; 32];
            last[..rest.len()].copy_from_slice(rest);
            add(&last);
        }
        [mixed(sums[0] ^ keys[0], sums[1] ^ keys[2]), mixed(sums[1] ^ keys[1], sums[0] ^ keys[3])]
    }
}

#[inline(always)]
fn mixed(a: u64, b: u64) -> u64 {
    let product = a as u128 * b as u128;
    product as u64 ^ (product >> 64) as u64
}

fn halves(hash: Hash) -> [u32; 4] {
    [hash[0] as u32, (hash[0] >> 32) as u32, hash[1] as u32, (hash[1] >> 32) as u32]
}

fn whole(words: &[u32]) -> Hash {
    let half = |i: usize| words[i] as u64 | (words[i + 1] as u64) << 32;
    [half(0), half(2)]
}

/// A number without padding for which all bytes are good.
trait Plain: Copy {}
impl Plain for u8 {}
impl Plain for u32 {}
impl Plain for u64 {}

fn bytes_of<T: Plain>(numbers: &[T]) -> &[u8] {
    // SAFETY: all bytes of numbers. The evaluator is for one kind of processor.
    unsafe { std::slice::from_raw_parts(numbers.as_ptr().cast(), size_of_val(numbers)) }
}

/// True if all numbers are there. `at` counts words.
fn recall<T: Plain>(place: &Key, at: usize, to: &mut [T]) -> bool {
    // SAFETY: each number is good for each of these bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut(to.as_mut_ptr().cast(), size_of_val(to)) };
    cache::recall(place, 4 * at as u64, bytes) == bytes.len()
}

/// The first words of an image. Then come the names, as `Syms` wants them, and the entries.
#[derive(Clone, Copy)]
struct Head {
    place: Key,
    day: u32,
    keys: Keys,
    /// The number of the first symbol of the image.
    first: Sym,
    names: NameSizes,
    entries: u32,
    hash: Hash,
}

impl Head {
    fn words(&self) -> [u32; HEAD_WORDS] {
        let mut words = [0; HEAD_WORDS];
        words[..2].copy_from_slice(&START);
        let NameSizes { count, bytes } = self.names;
        words[2..7].copy_from_slice(&[self.first, count, bytes, self.entries, self.day]);
        for (to, key) in words[8..16].as_chunks_mut().0.iter_mut().zip(self.keys.0) {
            *to = [key as u32, (key >> 32) as u32];
        }
        words[16..20].copy_from_slice(&halves(self.hash));
        for (to, bytes) in words[20..].iter_mut().zip(self.place.as_chunks().0) {
            *to = u32::from_le_bytes(*bytes);
        }
        words
    }

    /// `None` if a size is wrong. The caller compares `words`.
    fn of(words: &[u32; HEAD_WORDS]) -> Option<Head> {
        let &[_, _, first, count, bytes, entries, day, _] = words.first_chunk()?;
        let keys = Keys([8, 10, 12, 14].map(|i| words[i] as u64 | (words[i + 1] as u64) << 32));
        let names = NameSizes { count, bytes };
        let place = *bytes_of(&words[20..]).first_chunk()?;
        let head = Head { place, day, keys, first, names, entries, hash: whole(&words[16..20]) };
        let is_small = [first, count, bytes, entries].iter().all(|&size| size as usize <= MOST_BYTES / 4);
        is_small.then_some(head)
    }

    /// The first word of the ends of the names, of the table, of the texts, of the entries and of the tapes.
    fn parts(&self) -> [usize; 5] {
        let count = self.names.count as usize;
        let table = HEAD_WORDS + count;
        let text = table + 2 * slots_for(self.first as usize + count);
        let entries = text + (self.names.bytes as usize).div_ceil(4);
        [HEAD_WORDS, table, text, entries, entries + self.entries as usize * ENTRY_WORDS]
    }

    /// The hash of the head and of what comes before the tapes. Here the text has no padding.
    fn hash_with(&self, parts: [&[u8]; 4]) -> Hash {
        let words = Head { hash: [0; 2], ..*self }.words();
        let [ends, table, text, entries] = parts;
        self.keys.hash(&[bytes_of(&words), ends, table, text, entries])
    }
}

/// `None` if they are not sorted.
fn entries_in(words: &[u32]) -> Option<Vec<Entry>> {
    let entry = |words: &[u32; ENTRY_WORDS]| Entry {
        file: whole(words),
        hash: whole(&words[4..]),
        at: words[8],
        size: words[9],
    };
    let entries: Vec<Entry> = words.as_chunks().0.iter().map(entry).collect();
    entries.is_sorted_by(|a, b| a.file < b.file).then_some(entries)
}

/// Days since 1970.
fn today() -> u32 {
    std::time::UNIX_EPOCH.elapsed().map_or(0, |time| (time.as_secs() / (24 * 60 * 60)) as u32)
}

impl Image {
    /// Also if the clock went back.
    fn is_old(&self) -> bool {
        today().wrapping_sub(self.day) >= MOST_DAYS
    }

    fn find(&self, file: Hash) -> Option<&Entry> {
        self.entries.binary_search_by_key(&file, |entry| entry.file).ok().map(|at| &self.entries[at])
    }

    fn read(&self, entry: &Entry, tape: &mut Vec<u32>) -> bool {
        tape.clear();
        if entry.size as usize > MOST_BYTES / 4 {
            return false;
        }
        tape.resize(entry.size as usize, 0);
        recall(&self.place, entry.at as usize, tape) && self.keys.hash(&[bytes_of(tape)]) == entry.hash
    }
}

/// Whether each loaded unit is compiled again and compared. A test with changed images switches it off, so that they run.
#[doc(hidden)]
pub static COMPARES: AtomicBool = AtomicBool::new(cfg!(debug_assertions));

/// Where an image has its entries.
#[doc(hidden)]
pub fn entries_of(image: &[u32]) -> Option<Range<usize>> {
    let [.., first, end] = Head::of(image.first_chunk()?)?.parts();
    (end <= image.len()).then_some(first..end)
}

/// Gives an image right hashes, for tests of images that somebody has changed. `false` if it has no such parts any more.
#[doc(hidden)]
pub fn seal(image: &mut [u32]) -> bool {
    let Some(entries) = entries_of(image) else { return false };
    let Some(mut head) = image.first_chunk().and_then(Head::of) else { return false };
    for entry in entries.step_by(ENTRY_WORDS) {
        let (at, size) = (image[entry + 8] as usize, image[entry + 9] as usize);
        if let Some(tape) = image.get(at..).and_then(|rest| rest.get(..size)) {
            let hash = head.keys.hash(&[bytes_of(tape)]);
            image[entry + 4..entry + 8].copy_from_slice(&halves(hash));
        }
    }
    let [ends, table, text, entries, end] = head.parts();
    let texts = &bytes_of(&image[text..entries])[..head.names.bytes as usize];
    let parts = [bytes_of(&image[ends..table]), bytes_of(&image[table..text]), texts, bytes_of(&image[entries..end])];
    head.hash = head.hash_with(parts);
    image[16..20].copy_from_slice(&halves(head.hash));
    true
}

impl Vm {
    /// How many files have their code from an image, and how many an image has in a wrong form.
    pub fn files_of_image(&self) -> (u32, u32) {
        let Counts { loaded, refused } = &*self.images.counts;
        (loaded.load(Relaxed), refused.load(Relaxed))
    }

    /// Finds the image for these settings. It is the last act of a start: all symbols and globals of now count, and the image gives
    /// the numbers of the next symbols.
    pub(crate) fn open_image(&mut self) {
        // With `All`, the symbols have the order of the parser of Nix.
        let is_checked = !matches!(self.options.check, CheckMode::Off | CheckMode::All);
        if !is_checked || !cache::is_there() {
            return;
        }
        let place = self.place_of_image();
        let first = self.syms.len() as Sym;
        let mut image = Image {
            place,
            day: today(),
            name_words: 0,
            keys: Keys::new(),
            symbols: (first, first),
            entries: Vec::new(),
        };
        self.read_image(&mut image);
        self.images.image = Some(Arc::new(image));
    }

    /// If the image is not good, nothing changes.
    fn read_image(&mut self, image: &mut Image) -> Option<()> {
        let mut words = [0; HEAD_WORDS];
        let place = image.place;
        if !recall(&place, 0, &mut words) {
            return None;
        }
        let is_mine = |head: &Head| head.words() == words && head.place == place && head.first == image.symbols.0;
        let head = Head::of(&words).filter(is_mine)?;
        let mut entries = vec![0; head.entries as usize * ENTRY_WORDS];
        let [ends_at, table_at, text_at, entries_at, _] = head.parts();
        if !recall(&place, entries_at, &mut entries) {
            return None;
        }
        let read = |ends: &mut [u32], text: &mut [u8], table: &mut [u64]| {
            recall(&place, ends_at, ends)
                && recall(&place, table_at, table)
                && recall(&place, text_at, text)
                && head.hash_with([bytes_of(ends), bytes_of(table), text, bytes_of(&entries)]) == head.hash
        };
        let is_good = self.syms.add_stored(head.names, read);
        image.entries = is_good.then(|| entries_in(&entries))??;
        image.keys = head.keys;
        image.day = head.day;
        image.name_words = entries_at;
        image.symbols.1 = self.syms.len() as Sym;
        Some(())
    }

    /// All that decides about code beside the files.
    fn place_of_image(&self) -> Key {
        let mut sum = Sha256::new();
        let mut add = |text: &[u8]| {
            sum.update(&(text.len() as u64).to_le_bytes());
            sum.update(text);
        };
        add(env!("EVALUATOR_SOURCE").as_bytes());
        add(&[cfg!(debug_assertions) as u8, cfg!(test) as u8]);
        let Options { late, pure, lint_urls, lint_short_paths, lint_absolute_paths, features, .. } = &self.options;
        add(format!("{late} {pure} {lint_urls:?} {lint_short_paths:?} {lint_absolute_paths:?} {features:?}").as_bytes());
        add(&self.options.store_dir);
        add(&crate::sys::home());
        for symbol in 0..self.syms.len() as Sym {
            add(self.syms.text(symbol));
        }
        for (name, word) in self.generator.globals() {
            let shown = if is_obj(word) || is_thunk(word) { NONE } else { word };
            add(&[name.to_le_bytes(), shown.to_le_bytes()].concat());
        }
        sum.finish()
    }

    /// The hash of a file for the image. `None` if there is no place for images.
    pub(crate) fn hash_for_image(&self, f: FileId) -> Option<Hash> {
        let file = self.files.file(f);
        self.images.image.as_ref().map(|image| image.keys.of_code(file.path, &file.text))
    }

    /// The code of a file from the image. `None`: it has to be compiled.
    pub(crate) fn code_from_image(&mut self, f: FileId, hash: Hash) -> Option<BodyId> {
        let image = Arc::clone(self.images.image.as_ref()?);
        let entry = image.find(hash)?;
        let mut tape = std::mem::take(&mut self.images.tape);
        let body = if image.read(entry, &mut tape) { self.load(f, &tape, image.symbols.1).ok() } else { None };
        self.images.tape = tape;
        let Counts { loaded, refused } = &*self.images.counts;
        if body.is_some() { loaded } else { refused }.fetch_add(1, Relaxed);
        body
    }
}
