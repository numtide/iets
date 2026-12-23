//! The order in which Nix makes its symbols.
//!
//! Nix keeps a set in this order. It forces and compares the values of a set, and looks for a missing argument, in the
//! same order. The symbols here have another order, because the parser leaves long values out. So this module keeps a log
//! of what makes symbols in Nix, and looks for a name in it only when an operation needs the order.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::lex::{Lexer, class, is_class};
use crate::strings::{text_end, unescaped};
use crate::sym::{Syms, hash};
use crate::vm::Vm;
use crate::word::{FileId, ShapeId, Sym};

/// The names that Nix has before it reads the first file.
pub(crate) fn first_names() -> impl Iterator<Item = &'static [u8]> {
    include_str!("cases/first_names.txt").lines().map(str::as_bytes)
}

/// Something that makes symbols in Nix.
#[derive(Clone, Copy)]
enum Event {
    /// The evaluation used a text as a name.
    Name(Sym),
    /// `readDir` made the names of the shape, in the order of their bytes.
    Folder(ShapeId),
    /// The import of the file that has this number in `Checks::made`.
    File(u32),
}

/// A name in a file: the place of its first byte or of its quote, and `sym::hash` of its text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Found {
    pub at: u32,
    pub hash: u32,
}

/// The names of a file in the order in which Nix makes them.
pub(crate) enum Made {
    Places(FileId, Box<[Found]>),
    /// For a file that `quick.rs` cannot read. A name can be there more than once.
    Texts(Vec<Vec<u8>>),
}

/// The number of the event that made a name, and the number of the name in this event.
type Rank = (u32, u32);

/// The fields of `Vm` for this module.
pub struct Ranks {
    log: Vec<Event>,
    /// By symbol: whether `log` has it as an `Event::Name`.
    noted: Vec<bool>,
    /// The ranks that an operation needed before. The first names have the event 0, and that of `log[i]` is `i + 1`.
    known: HashMap<Sym, Rank>,
    /// The slots of a set in the order of the ranks.
    orders: HashMap<ShapeId, Rc<[u32]>>,
}

impl Ranks {
    pub fn new() -> Ranks {
        // The system gives this memory without a write.
        let noted = vec![false; if cfg!(miri) { 1 << 10 } else { 1 << 17 }];
        Ranks { log: Vec::with_capacity(1 << 15), noted, known: HashMap::new(), orders: HashMap::new() }
    }

    /// Nix uses a text as a name now.
    #[inline(always)]
    pub(crate) fn note(&mut self, name: Sym) {
        let at = name as usize;
        if at >= self.noted.len() || !self.noted[at] {
            self.add_name(name);
        }
    }

    #[inline(never)]
    fn add_name(&mut self, name: Sym) {
        let at = name as usize;
        if at >= self.noted.len() {
            let mut noted = vec![false; (at + 1).next_power_of_two()];
            noted[..self.noted.len()].copy_from_slice(&self.noted);
            self.noted = noted;
        }
        self.noted[at] = true;
        self.log.push(Event::Name(name));
    }

    pub(crate) fn note_folder(&mut self, names: ShapeId) {
        self.log.push(Event::Folder(names));
    }

    /// `number` counts the files of `check.rs`.
    pub(crate) fn note_file(&mut self, number: u32) {
        self.log.push(Event::File(number));
    }
}

/// The names whose ranks a search looks for.
struct Wanted {
    left: HashSet<Sym>,
    by_hash: HashMap<u32, Vec<Sym>>,
    /// Bits of the hashes and of the symbols. Most names of the log are not here, so they cost one look.
    hashes: Vec<bool>,
    symbols: Vec<bool>,
    mask: u32,
}

impl Wanted {
    fn new(names: HashSet<Sym>, syms: &Syms) -> Wanted {
        let room = (names.len() * 16).next_power_of_two().max(1 << 10);
        let mask = room as u32 - 1;
        let (mut hashes, mut symbols) = (vec![false; room], vec![false; room]);
        let mut by_hash: HashMap<u32, Vec<Sym>> = HashMap::new();
        for &name in &names {
            let hash = hash(syms.text(name));
            hashes[(hash & mask) as usize] = true;
            symbols[(name & mask) as usize] = true;
            by_hash.entry(hash).or_default().push(name);
        }
        Wanted { left: names, by_hash, hashes, symbols, mask }
    }

    /// Whether the search still looks for a symbol. It is not after this.
    #[inline(always)]
    fn take(&mut self, name: Sym) -> bool {
        self.symbols[(name & self.mask) as usize] && self.left.remove(&name)
    }

    #[inline(always)]
    fn may_have(&self, hash: u32) -> bool {
        self.hashes[(hash & self.mask) as usize]
    }

    fn take_text(&mut self, hash: u32, text: &[u8], syms: &Syms) -> Option<Sym> {
        let name = self.by_hash.get(&hash)?.iter().copied().find(|&name| syms.text(name) == text)?;
        self.left.remove(&name).then_some(name)
    }
}

impl Vm {
    /// The symbol of a text that is a name from now on.
    pub fn name_of(&mut self, text: &[u8]) -> Sym {
        let name = self.syms.intern(text);
        self.ranks.note(name);
        name
    }

    /// The slots of a set in the order of Nix.
    pub(crate) fn slot_order(&mut self, shape: ShapeId) -> Rc<[u32]> {
        if let Some(order) = self.ranks.orders.get(&shape) {
            return Rc::clone(order);
        }
        let names = self.shapes.names(shape).to_vec();
        self.find_ranks(&names);
        let mut order: Vec<u32> = (0..names.len() as u32).collect();
        order.sort_unstable_by_key(|&slot| self.ranks.known[&names[slot as usize]]);
        let order: Rc<[u32]> = order.into();
        self.ranks.orders.insert(shape, Rc::clone(&order));
        order
    }

    /// The name that Nix made first.
    pub fn first_made(&mut self, names: &[Sym]) -> Option<Sym> {
        self.find_ranks(names);
        names.iter().copied().min_by_key(|name| self.ranks.known[name])
    }

    fn find_ranks(&mut self, names: &[Sym]) {
        if self.ranks.known.is_empty() {
            let first = first_names().zip(0..).map(|(name, i)| (self.syms.intern(name), (0, i)));
            self.ranks.known.extend(first);
        }
        let unknown: HashSet<Sym> = names.iter().copied().filter(|name| !self.ranks.known.contains_key(name)).collect();
        if unknown.is_empty() {
            return;
        }
        let mut wanted = Wanted::new(unknown, &self.syms);
        for number in 0..self.ranks.log.len() {
            self.find_in_event(number, &mut wanted);
            if wanted.left.is_empty() {
                return;
            }
        }
        // Nix does not have them, or this evaluator did not note them.
        for &name in names {
            if wanted.left.remove(&name) {
                self.ranks.log.push(Event::Name(name));
                self.ranks.known.insert(name, (self.ranks.log.len() as u32, 0));
            }
        }
    }

    fn find_in_event(&mut self, number: usize, wanted: &mut Wanted) {
        let event = number as u32 + 1;
        match self.ranks.log[number] {
            Event::Name(name) => {
                if wanted.take(name) {
                    self.ranks.known.insert(name, (event, 0));
                }
            }
            Event::Folder(shape) => {
                let found: Vec<Sym> =
                    self.shapes.names(shape).iter().copied().filter(|&name| wanted.take(name)).collect();
                if found.is_empty() {
                    return;
                }
                self.shapes.order(shape, &self.syms);
                let sorted = (0..self.shapes.size(shape)).map(|k| self.shapes.nth_by_name(shape, k).0).zip(0..);
                let ranks = sorted.filter(|(name, _)| found.contains(name)).map(|(name, k)| (name, (event, k)));
                self.ranks.known.extend(ranks);
            }
            Event::File(number) => match self.checks.made(number) {
                Made::Places(file, places) => {
                    let text = self.files.text(*file);
                    for (&Found { at, hash }, k) in places.iter().zip(0..) {
                        if wanted.may_have(hash)
                            && let Some(name) = wanted.take_text(hash, &name_at(text, at), &self.syms)
                        {
                            self.ranks.known.insert(name, (event, k));
                        }
                    }
                }
                Made::Texts(texts) => {
                    for (text, k) in texts.iter().zip(0..) {
                        if let Some(name) = wanted.take_text(hash(text), text, &self.syms) {
                            self.ranks.known.insert(name, (event, k));
                        }
                    }
                }
            },
        }
    }

    /// Symbols that have the order of Nix, for all names until now.
    pub(crate) fn symbols_of_nix(&mut self) -> Syms {
        let mut syms = Syms::empty(1 << 17);
        first_names().for_each(|name| _ = syms.intern(name));
        for &event in &self.ranks.log {
            match event {
                Event::Name(name) => _ = syms.intern(self.syms.text(name)),
                Event::Folder(shape) => {
                    self.shapes.order(shape, &self.syms);
                    for k in 0..self.shapes.size(shape) {
                        syms.intern(self.syms.text(self.shapes.nth_by_name(shape, k).0));
                    }
                }
                Event::File(number) => match self.checks.made(number) {
                    Made::Places(file, places) => {
                        let text = self.files.text(*file);
                        places.iter().for_each(|found| _ = syms.intern(&name_at(text, found.at)));
                    }
                    Made::Texts(texts) => texts.iter().for_each(|text| _ = syms.intern(text)),
                },
            }
        }
        syms
    }
}

/// The name that starts at the place of a `Found`.
pub fn name_at(text: &[u8], at: u32) -> Cow<'_, [u8]> {
    let at = at as usize;
    if text[at] == b'"' {
        let end = text_end(&Lexer::new(text, 0), at + 1);
        return Cow::Owned(unescaped(&text[at + 1..end]).0);
    }
    let length = text[at..].iter().take_while(|&&c| is_class(c, class::ID)).count();
    Cow::Borrowed(&text[at..at + length])
}
