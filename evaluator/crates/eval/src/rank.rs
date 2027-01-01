//! The order in which Nix makes its symbols.
//!
//! Nix keeps a set in this order. It forces and compares the values of a set, and looks for a missing argument, in the
//! same order. The symbols here have another order, because the parser leaves long values out. So this module keeps a log
//! of what makes symbols in Nix. When an operation needs the order of some names, it looks for the first event that made one.
//! `words.rs` says whether a file can have a name, and `exact.rs` reads only these files. The first searches look for the
//! names in each text. After some of them, an index of all names costs less.
//!
//! Nix itself also visits sets in this order, but it gets only the names of the values that cross the border. So a symbol of
//! Nix gets its number from its place in this log (`number_for_host`).
//!
//! With several threads, the main thread has this log, too: a helper notes what makes symbols, and the main thread adds it when
//! it uses the value for which the helper did that. See `early.rs`. A helper does not know the order.

use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::ahead::for_others;
use crate::error::Failed;
use crate::exact;
use crate::maps::{HashMap, HashSet};
use crate::sym::{self, Syms};
use crate::table::NumberMap;
use crate::vm::Vm;
use crate::word::{FileId, ShapeId, Sym, Word};
use crate::words::{Filter, each_name};

/// The names that Nix has before it reads the first file.
pub(crate) fn first_names() -> impl Iterator<Item = &'static [u8]> {
    include_str!("cases/first_names.txt").lines().map(str::as_bytes)
}

/// Something that makes symbols in Nix.
#[derive(Clone, Copy)]
enum Event {
    /// The evaluation used a text as a name.
    Name(Sym),
    /// `readDir` made these names: a place in `Ranks::folders`.
    Folder(u32),
    /// The parser read a file.
    File(FileId),
}

/// The number of the event that made a name, and the number of the name in this event. The first names have the event 0,
/// and `log[i]` has the event `i + 1`.
type Rank = (u32, u32);

/// So many events get into the index at once.
const STEP: u32 = 64;

/// The searches read so many times the bytes of all files before there is an index.
const MAX_SEARCHES: usize = 4;

/// After so many times the bytes of all files, it costs less to find all names of a file one time than to look into its text again.
const MAX_WALKS: usize = 32;

/// To look for a name in a list takes about as long as to search so many bytes of a text.
const LOOK: usize = 64;

/// The names that an event made, each one time and in the order of Nix.
struct Names {
    all: Box<[Sym]>,
    /// The place of each one, if there are more than `FEW`. The host asks for one name after the other.
    places: OnceCell<HashMap<Sym, u32>>,
}

impl Names {
    const FEW: usize = 64;

    fn new(all: Box<[Sym]>) -> Rc<Names> {
        Rc::new(Names { all, places: OnceCell::new() })
    }

    fn place(&self, name: Sym) -> Option<u32> {
        if self.all.len() <= Names::FEW {
            count_steps(self.all.len());
            return self.all.iter().position(|&other| other == name).map(|k| k as u32);
        }
        let places = self.places.get_or_init(|| {
            count_steps(self.all.len());
            self.all.iter().copied().zip(0..).collect()
        });
        count_steps(1);
        places.get(&name).copied()
    }

    fn has_one_of(&self, wanted: &HashSet<Sym>) -> bool {
        if self.all.len() <= Names::FEW {
            count_steps(self.all.len());
            return self.all.iter().any(|name| wanted.contains(name));
        }
        wanted.iter().any(|&name| self.place(name).is_some())
    }
}

/// For the tests: how often a search looks at a name or an event, and how many bytes it reads.
#[inline(always)]
fn count_steps(_count: usize) {
    #[cfg(test)]
    tests::STEPS.set(tests::STEPS.get() + _count);
}

/// Numbers that all threads can look up, and that only the main thread adds.
struct Bits(Vec<AtomicU8>);

impl Bits {
    fn new(most: usize) -> Bits {
        Bits(zeroed(if cfg!(miri) { 1 << 10 } else { most / 8 }))
    }

    fn has(&self, number: u32) -> bool {
        self.0.get(number as usize / 8).is_some_and(|bits| bits.load(Ordering::Relaxed) >> (number % 8) & 1 != 0)
    }

    /// Without room, a helper notes this number each time.
    fn add(&self, number: u32) {
        if let Some(bits) = self.0.get(number as usize / 8) {
            bits.fetch_or(1 << (number % 8), Ordering::Relaxed);
        }
    }
}

/// The system gives this memory without a write.
fn zeroed(count: usize) -> Vec<AtomicU8> {
    let mut bytes = std::mem::ManuallyDrop::new(vec![0u8; count]);
    // SAFETY: both types have the same layout.
    unsafe { Vec::from_raw_parts(bytes.as_mut_ptr().cast(), bytes.len(), bytes.capacity()) }
}

/// What the main thread has in its log. A helper that finds something here does not note it: the main thread uses the value of
/// the helper later than now.
struct Known {
    names: Bits,
    files: Bits,
}

/// The fields of `Vm` for this module.
pub struct Ranks {
    /// False for a helper thread, which has no log.
    is_used: bool,
    log: Vec<Event>,
    /// By symbol: whether `log` has it as an `Event::Name`. For a helper: whether that of the main thread has it.
    noted: Vec<bool>,
    in_log: Arc<Known>,
    /// The names of each folder: `Err` before somebody needs their order, which is that of the bytes.
    folders: Vec<Result<Rc<Names>, Box<[Sym]>>>,
    /// The ranks that an operation needed before.
    known: HashMap<Sym, Rank>,
    /// The bytes of all files up to the event `searched_to`, and how many bytes the searches read. A list of names that is there
    /// already counts as `LOOK` for each name, and a look at it as `LOOK`.
    size: usize,
    searched_to: u32,
    searched: usize,
    /// By the hash of a name: the first event that has it, up to the event `indexed`. The event can also have another name
    /// with the same hash, or a word that is no name.
    first: NumberMap,
    indexed: u32,
    /// The events up to this one did not make the name, but `first` has one of them.
    absent: HashMap<Sym, u32>,
    /// The names that `exact.rs` found in a file.
    files: HashMap<FileId, Rc<Names>>,
    /// Those of `files` that are not from an image.
    new: Vec<FileId>,
    /// No image has the names of these files.
    absent_files: HashSet<FileId>,
    /// Where the numbers of the next event start, for the symbols of the host. Each event has room for as many as it can make.
    /// Empty without a host.
    numbers: Vec<u32>,
}

impl Ranks {
    pub fn new() -> Ranks {
        let in_log = Known { names: Bits::new(1 << 26), files: Bits::new(1 << 23) };
        Ranks { log: Vec::with_capacity(1 << 15), ..Ranks::with(true, Arc::new(in_log)) }
    }

    /// For a helper thread.
    pub(crate) fn again(&self) -> Ranks {
        Ranks::with(false, self.in_log.clone())
    }

    fn with(is_used: bool, in_log: Arc<Known>) -> Ranks {
        Ranks {
            is_used,
            log: Vec::new(),
            // The system gives this memory without a write.
            noted: vec![false; if cfg!(miri) { 1 << 10 } else { 1 << 17 }],
            in_log,
            folders: Vec::new(),
            known: HashMap::default(),
            size: 0,
            searched_to: 0,
            searched: 0,
            first: NumberMap::new(1 << 10),
            indexed: 0,
            absent: HashMap::default(),
            files: HashMap::default(),
            new: Vec::new(),
            absent_files: HashSet::default(),
            numbers: Vec::new(),
        }
    }

    #[inline(always)]
    fn is_noted(&self, name: Sym) -> bool {
        self.noted.get(name as usize).is_some_and(|&noted| noted)
    }

    /// Whether the log of the main thread has it as an `Event::Name`.
    pub(crate) fn has_in_log(&self, name: Sym) -> bool {
        self.in_log.names.has(name)
    }

    fn set_noted(&mut self, name: Sym) {
        let at = name as usize;
        if at >= self.noted.len() {
            self.noted.resize((at + 1).next_power_of_two(), false);
        }
        self.noted[at] = true;
    }

    /// `made` has the names of the file, as `exact.rs` found them.
    pub(crate) fn keep_names(&mut self, file: FileId, mut made: Vec<Sym>) {
        if !self.is_used {
            return;
        }
        let mut seen = HashSet::<Sym>::default();
        made.retain(|&name| seen.insert(name));
        if self.files.insert(file, Names::new(made.into())).is_none() {
            self.new.push(file);
        }
    }

    pub(crate) fn names_of_files(&self) -> impl Iterator<Item = (FileId, &[Sym])> {
        self.files.iter().map(|(&file, names)| (file, &names.all[..]))
    }

    /// The names that no image has.
    pub(crate) fn new_names(&self) -> impl Iterator<Item = (FileId, &[Sym])> {
        self.new.iter().map(|file| (*file, &self.files[file].all[..]))
    }

    /// A search looked at an event of this size, and needed as long as for `cost` bytes.
    fn count_search(&mut self, event: u32, size: usize, cost: usize) {
        count_steps(cost);
        self.searched += cost;
        if event > self.searched_to {
            self.size += size;
            self.searched_to = event;
        }
    }

    fn end(&self) -> u32 {
        self.log.len() as u32
    }
}

/// What makes symbols in Nix.
impl Vm {
    /// Nix uses a text as a name now. The result is whether nobody knows yet when that is.
    #[inline(always)]
    pub(crate) fn note_name(&mut self, name: Sym) -> bool {
        !self.ranks.is_noted(name) && self.note_new_name(name)
    }

    #[inline(never)]
    fn note_new_name(&mut self, name: Sym) -> bool {
        if self.is_helper() && !self.ranks.has_in_log(name) {
            self.note_name_ahead(name);
            return true;
        }
        self.ranks.set_noted(name);
        if !self.is_helper() {
            self.ranks.log.push(Event::Name(name));
            self.ranks.in_log.names.add(name);
        }
        false
    }

    /// Nix reads a file now, if it has not done so before.
    pub(crate) fn note_file(&mut self, file: FileId) {
        if self.ranks.in_log.files.has(file) {
            return;
        }
        if self.is_helper() {
            return self.note_file_ahead(file);
        }
        self.ranks.log.push(Event::File(file));
        self.ranks.in_log.files.add(file);
        self.say_warnings_of(file);
    }

    pub(crate) fn is_file_noted(&self, file: FileId) -> bool {
        self.ranks.in_log.files.has(file)
    }

    /// The host has made these names, in this order, since the last call. At the first call, these are all that it has.
    pub(crate) fn note_names_of_host(&mut self, names: &[Sym]) {
        if !self.ranks.numbers.is_empty() {
            return names.iter().for_each(|&name| _ = self.note_name(name));
        }
        self.ranks.known = names.iter().zip(0..).map(|(&name, i)| (name, (0, i))).collect();
        self.ranks.numbers = vec![names.len() as u32];
    }

    pub(crate) fn note_folder(&mut self, names: Box<[Sym]>) {
        if self.is_helper() {
            return self.note_folder_ahead(names);
        }
        self.ranks.log.push(Event::Folder(self.ranks.folders.len() as u32));
        self.ranks.folders.push(Err(names));
    }
}

fn add_first(first: &mut NumberMap, hash: u32, event: u32) {
    if first.get(hash as u64).is_none() {
        first.insert(hash as u64, event);
    }
}

/// Gives some names in the order in which Nix made them, by their places in a list. See `Vm::next_made`.
pub(crate) struct InOrder {
    /// The first one is the last entry.
    known: Vec<(Reverse<Rank>, u32)>,
    unknown: Vec<(Sym, u32)>,
    /// The events up to this one made no name of `unknown`.
    clear: u32,
    /// How often `next_made` has searched.
    searches: usize,
}

/// A search looks at all names that are left. For more names or searches than this, one search for all of them costs less.
const FEW: usize = 16;

impl Vm {
    /// The symbol of a text that is a name from now on.
    pub fn name_of(&mut self, text: &[u8]) -> Sym {
        let name = self.syms.intern(text);
        self.note_name(name);
        name
    }

    pub(crate) fn in_order(&mut self, names: impl IntoIterator<Item = Sym>) -> InOrder {
        debug_assert!(self.knows_order());
        if self.ranks.known.is_empty() {
            let first = first_names().zip(0..).map(|(name, i)| (self.syms.intern(name), (0, i)));
            self.ranks.known.extend(first);
        }
        let (mut known, mut unknown) = (Vec::new(), Vec::new());
        for (name, i) in names.into_iter().zip(0..) {
            match self.ranks.known.get(&name) {
                Some(&rank) => known.push((Reverse(rank), i)),
                None => unknown.push((name, i)),
            }
        }
        known.sort_unstable();
        InOrder { known, unknown, clear: 0, searches: 0 }
    }

    /// Whether the order of these names needs no search.
    pub(crate) fn knows_order_of(&self, shape: ShapeId) -> bool {
        let names = self.shapes.names(shape);
        self.knows_order() && names.len() <= FEW && names.iter().all(|name| self.ranks.known.contains_key(name))
    }

    /// Puts things with names in the order of Nix.
    pub(crate) fn put_in_order<T>(&mut self, all: &mut Vec<T>, name: impl Fn(&T) -> Sym) {
        if all.len() < 2 {
            return;
        }
        let mut order = self.in_order(all.iter().map(name));
        self.find_all(&mut order);
        let mut found: Vec<Option<T>> = all.drain(..).map(Some).collect();
        all.extend(order.known.iter().rev().filter_map(|&(_, i)| found[i as usize].take()));
    }

    /// Takes the next name out of the list. It reads only as much of the log as it needs.
    pub(crate) fn next_made(&mut self, order: &mut InOrder) -> Option<u32> {
        if order.known.is_empty() && order.unknown.len() == 1 {
            return order.unknown.pop().map(|(_, i)| i);
        }
        while !order.unknown.is_empty() {
            let limit = order.known.last().map(|(Reverse(rank), _)| rank.0);
            let end = limit.unwrap_or(self.ranks.end());
            if limit.is_some() && end <= order.clear {
                break;
            }
            order.searches += 1;
            if order.searches > FEW && order.unknown.len() > FEW {
                self.find_all(order);
                break;
            }
            match self.next_event(end, &order.unknown) {
                Some(event) => self.search_event(event, &order.unknown),
                None if limit.is_none() => self.add_unknown(&order.unknown),
                None => {
                    order.clear = end;
                    break;
                }
            }
            self.move_known(order);
        }
        order.known.pop().map(|(_, i)| i)
    }

    /// The slots of a set in the order of Nix.
    pub(crate) fn slot_order(&mut self, shape: ShapeId) -> Vec<u32> {
        let slots: Vec<u32> = (0..self.shapes.size(shape)).collect();
        self.slots_in_order(shape, slots)
    }

    /// Some slots of a set in the order of Nix. A helper gives them back as they are.
    pub(crate) fn slots_in_order(&mut self, shape: ShapeId, slots: Vec<u32>) -> Vec<u32> {
        if slots.len() < 2 || !self.knows_order() {
            return slots;
        }
        let names: Vec<Sym> = slots.iter().map(|&slot| self.shapes.names(shape)[slot as usize]).collect();
        let mut order = self.in_order(names);
        self.find_all(&mut order);
        order.known.iter().rev().map(|&(_, i)| slots[i as usize]).collect()
    }

    /// Finds the ranks of all names.
    fn find_all(&mut self, order: &mut InOrder) {
        let end = self.ranks.end();
        let mut is_end = false;
        while !is_end && order.unknown.len() > FEW && self.ranks.searched <= MAX_SEARCHES * self.ranks.size {
            let texts = order.unknown.iter().map(|&(name, _)| self.syms.text(name));
            let Some(filter) = Filter::new(texts) else { break };
            is_end = self.search_many(end, &order.unknown, filter);
            self.move_known(order);
        }
        if !is_end && order.unknown.len() > FEW {
            self.search_index(end, &order.unknown);
            self.move_known(order);
        }
        while !order.unknown.is_empty() {
            match self.next_event(end, &order.unknown) {
                Some(event) => self.search_event(event, &order.unknown),
                None => self.add_unknown(&order.unknown),
            }
            self.move_known(order);
        }
    }

    /// Searches the texts until half of the names are found, because then a new filter is faster. The answer is whether it came to
    /// the end.
    fn search_many(&mut self, end: u32, names: &[(Sym, u32)], mut filter: Filter) -> bool {
        let absent = |ranks: &Ranks, name: &Sym| ranks.absent.get(name).copied().unwrap_or(0);
        let mut wanted: HashSet<Sym> = names.iter().map(|&(name, _)| name).collect();
        let enough = wanted.len() / 2;
        let mut event = wanted.iter().map(|name| absent(&self.ranks, name)).min().unwrap_or(end);
        while event < end && wanted.len() > enough {
            event += 1;
            let may_have = match self.event(event) {
                Event::Name(name) => {
                    self.ranks.count_search(event, LOOK, LOOK);
                    wanted.contains(&name)
                }
                Event::File(file) if !self.has_names(file) => {
                    let text = self.files.text(file);
                    self.ranks.count_search(event, text.len(), text.len());
                    filter.may_have_name(text, || self.code.left_out_of(file))
                }
                _ => {
                    let cost = self.names_of_event(event).all.len() * LOOK;
                    self.ranks.count_search(event, cost, cost);
                    true
                }
            };
            if !may_have {
                continue;
            }
            for (&name, k) in self.names_of_event(event).all.iter().zip(0..) {
                if wanted.remove(&name) {
                    self.ranks.known.insert(name, (event, k));
                    filter.leave_out(self.syms.text(name));
                }
            }
        }
        for name in wanted {
            let last = absent(&self.ranks, &name).max(event);
            self.ranks.absent.insert(name, last);
        }
        event >= end
    }

    /// As `search_many`, but with the index and up to the end.
    fn search_index(&mut self, end: u32, names: &[(Sym, u32)]) {
        while self.ranks.indexed < end {
            self.index_events(end);
        }
        let mut next = BinaryHeap::new();
        let mut searched: Vec<(Sym, u32)> = names.to_vec();
        loop {
            for (name, _) in searched.drain(..) {
                if !self.ranks.known.contains_key(&name)
                    && let Some(event) = self.first_event(name)
                {
                    next.push(Reverse((event, name)));
                }
            }
            let Some(&Reverse((event, _))) = next.peek() else { return };
            while let Some(&Reverse((other, name))) = next.peek()
                && other == event
            {
                next.pop();
                searched.push((name, 0));
            }
            self.search_event(event, &searched);
        }
    }

    /// Calls `see` with each name of a set and its cell, in the order of Nix, up to the first error.
    pub(crate) fn see_in_order(
        &mut self,
        set: Word,
        mut see: impl FnMut(&mut Vm, Sym, Word) -> Result<(), Failed>,
    ) -> Result<(), Failed> {
        let shape = self.shape_of(set);
        let slots = self.slot_order(shape);
        self.walk_slots(set, &slots, |vm, slot| {
            let (shape, cell) = (vm.shape_of(set), vm.slot(set, slot));
            see(vm, vm.shapes.names(shape)[slot as usize], cell)
        })
    }

    /// Calls `see` with some slots of a set, which come from `slots_in_order`, up to the first error.
    pub(crate) fn walk_slots(
        &mut self,
        set: Word,
        slots: &[u32],
        mut see: impl FnMut(&mut Vm, u32) -> Result<(), Failed>,
    ) -> Result<(), Failed> {
        if slots.len() < 2 || self.knows_order() {
            return slots.iter().try_for_each(|&slot| see(self, slot));
        }
        let shape = self.shape_of(set);
        let names: Vec<Sym> = slots.iter().map(|&slot| self.shapes.names(shape)[slot as usize]).collect();
        self.walk_ahead(&names, |vm, i| see(vm, slots[i]).map(|()| true))
    }

    /// The name that Nix made first.
    pub fn first_made(&mut self, names: &[Sym]) -> Option<Sym> {
        if names.len() > 1 && !self.knows_order() {
            self.stop();
            return names.first().copied();
        }
        let mut order = self.in_order(names.iter().copied());
        self.next_made(&mut order).map(|i| names[i as usize])
    }

    fn move_known(&self, order: &mut InOrder) {
        let known = &self.ranks.known;
        let found = order.unknown.iter().filter_map(|&(name, i)| known.get(&name).map(|&rank| (Reverse(rank), i)));
        order.known.extend(found);
        order.known.sort_unstable();
        order.unknown.retain(|(name, _)| !known.contains_key(name));
    }

    /// The first event up to `end` that can have made one of the names.
    fn next_event(&mut self, end: u32, names: &[(Sym, u32)]) -> Option<u32> {
        let start = names.iter().map(|(name, _)| self.ranks.absent.get(name).copied().unwrap_or(0)).min()?;
        if start >= end {
            return None;
        }
        if self.ranks.searched <= MAX_SEARCHES * self.ranks.size
            && let Some(filter) = Filter::new(names.iter().map(|&(name, _)| self.syms.text(name)))
        {
            return self.search_texts(start + 1..=end, names, &filter);
        }
        loop {
            match names.iter().filter_map(|&(name, _)| self.first_event(name)).min() {
                None if self.ranks.indexed < end => self.index_events(end),
                first => return first.filter(|&event| event <= end),
            }
        }
    }

    /// `next_event` without the index. The events before these did not make the names.
    fn search_texts(&mut self, mut events: RangeInclusive<u32>, names: &[(Sym, u32)], filter: &Filter) -> Option<u32> {
        let wanted: HashSet<Sym> = names.iter().map(|&(name, _)| name).collect();
        let end = *events.end();
        let found = events.find(|&event| match self.event(event) {
            Event::Name(name) => {
                self.ranks.count_search(event, LOOK, LOOK);
                wanted.contains(&name)
            }
            Event::File(file) if !self.has_names(file) => {
                let text = self.files.text(file);
                self.ranks.count_search(event, text.len(), text.len());
                filter.may_have_name(text, || self.code.left_out_of(file))
            }
            _ => {
                let made = self.names_of_event(event);
                self.ranks.count_search(event, made.all.len() * LOOK, LOOK);
                made.has_one_of(&wanted)
            }
        });
        if found.is_none() {
            self.ranks.absent.extend(wanted.iter().map(|&name| (name, end)));
        }
        found
    }

    /// The first event in the index that can have made the name.
    fn first_event(&mut self, name: Sym) -> Option<u32> {
        let first = self.ranks.first.get(sym::hash(self.syms.text(name)) as u64)?;
        match self.ranks.absent.get(&name) {
            Some(&absent) if first <= absent => {
                let found = (absent + 1..=self.ranks.indexed).find(|&event| self.may_make(event, name));
                let absent = found.map_or(self.ranks.indexed, |found| found - 1);
                self.ranks.absent.insert(name, absent);
                found
            }
            _ => Some(first),
        }
    }

    fn may_make(&mut self, event: u32, name: Sym) -> bool {
        if let Event::Name(other) = self.event(event) {
            self.ranks.count_search(event, LOOK, LOOK);
            return other == name;
        }
        if let Event::File(file) = self.event(event)
            && self.ranks.searched <= MAX_WALKS * self.ranks.size
            && !self.has_names(file)
        {
            let text = self.files.text(file);
            self.ranks.count_search(event, text.len(), text.len());
            let mut has_name = false;
            let wanted = self.syms.text(name);
            let is_clear = each_name(text, |word| has_name |= word == wanted);
            return has_name || !is_clear;
        }
        let made = self.names_of_event(event);
        self.ranks.count_search(event, made.all.len() * LOOK, LOOK);
        made.place(name).is_some()
    }

    /// Puts more events into the index, but none after `end`.
    fn index_events(&mut self, end: u32) {
        let events: Range<u32> = self.ranks.indexed + 1..(self.ranks.indexed + STEP).min(end) + 1;
        for event in events {
            if let Event::File(file) = self.event(event)
                && !self.has_names(file)
            {
                let first = &mut self.ranks.first;
                if each_name(self.files.text(file), |word| add_first(first, sym::hash(word), event)) {
                    continue;
                }
            }
            for &name in &self.names_of_event(event).all {
                add_first(&mut self.ranks.first, sym::hash(self.syms.text(name)), event);
            }
        }
        self.ranks.indexed = (self.ranks.indexed + STEP).min(end);
    }

    /// Nix does not have these names, or this evaluator did not note them.
    fn add_unknown(&mut self, names: &[(Sym, u32)]) {
        for &(name, _) in names {
            if !self.ranks.known.contains_key(&name) {
                self.ranks.log.push(Event::Name(name));
                self.ranks.in_log.names.add(name);
                self.ranks.known.insert(name, (self.ranks.end(), 0));
            }
        }
    }

    /// Finds the names that the event made. No event before it made one of them.
    fn search_event(&mut self, event: u32, names: &[(Sym, u32)]) {
        let made = self.names_of_event(event);
        for &(name, _) in names {
            match made.place(name) {
                Some(k) => _ = self.ranks.known.insert(name, (event, k)),
                None => _ = self.ranks.absent.insert(name, event),
            }
        }
    }

    fn event(&self, number: u32) -> Event {
        self.ranks.log[number as usize - 1]
    }

    fn names_of_event(&mut self, event: u32) -> Rc<Names> {
        match self.event(event) {
            Event::Name(name) => Names::new([name].into()),
            Event::Folder(place) => self.names_of_folder(place as usize),
            Event::File(file) => self.names_of_file(file),
        }
    }

    fn names_of_folder(&mut self, place: usize) -> Rc<Names> {
        let names = match &mut self.ranks.folders[place] {
            Ok(names) => return Rc::clone(names),
            Err(names) => {
                names.sort_unstable_by(|&a, &b| self.syms.text(a).cmp(self.syms.text(b)));
                Names::new(std::mem::take(names))
            }
        };
        self.ranks.folders[place] = Ok(Rc::clone(&names));
        names
    }

    /// Whether the exact names of the file are there, so that nobody has to read its text.
    fn has_names(&mut self, file: FileId) -> bool {
        if self.ranks.files.contains_key(&file) {
            return true;
        }
        if self.ranks.absent_files.contains(&file) {
            return false;
        }
        let names = self.names_from_image(file);
        let is_there = names.is_some();
        match names {
            Some(names) => _ = self.ranks.files.insert(file, Names::new(names)),
            None => _ = self.ranks.absent_files.insert(file),
        }
        is_there
    }

    fn names_of_file(&mut self, file: FileId) -> Rc<Names> {
        if self.has_names(file) {
            return Rc::clone(&self.ranks.files[&file]);
        }
        let dialect = self.dialect();
        // The table needs all of them.
        let made = for_others(|| exact::read(self.files.text(file), dialect, &mut self.syms, &[])).made;
        self.ranks.keep_names(file, made);
        self.names_of_file(file)
    }

    /// The number for a new symbol of the host, from 0. A name that Nix makes before it has a lower one, also if the host asks for
    /// that name later. `None`: there are no more numbers.
    pub(crate) fn number_for_host(&mut self, name: Sym) -> Option<u32> {
        let mut order = self.in_order([name]);
        self.find_all(&mut order);
        let (event, k) = self.ranks.known[&name];
        let room = self.numbers_of_event(event)?;
        // A file has fewer names than room, but the names of an image can be wrong.
        room.contains(&(room.start + k)).then_some(room.start + k)
    }

    fn numbers_of_event(&mut self, event: u32) -> Option<Range<u32>> {
        const MOST: u32 = 1 << 31;
        while self.ranks.numbers.len() <= event as usize {
            let room = match self.event(self.ranks.numbers.len() as u32) {
                Event::Name(_) => 1,
                Event::Folder(place) => match &self.ranks.folders[place as usize] {
                    Ok(names) => names.all.len() as u32,
                    Err(names) => names.len() as u32,
                },
                // Between two names is at least one byte.
                Event::File(file) => self.files.text(file).len() as u32 / 2 + 1,
            };
            let start = *self.ranks.numbers.last()?;
            self.ranks.numbers.push(start.saturating_add(room));
        }
        let (start, end) = (self.ranks.numbers[event.checked_sub(1)? as usize], self.ranks.numbers[event as usize]);
        (end <= MOST).then_some(start..end)
    }

    /// The texts of all names until now in the order of Nix, for a test.
    pub fn names_of_nix(&mut self) -> Vec<u8> {
        let syms = self.symbols_of_nix();
        (0..syms.len() as Sym).flat_map(|name| [syms.text(name), b"\0\n"].concat()).collect()
    }

    /// Symbols that have the order of Nix, for all names until now.
    pub(crate) fn symbols_of_nix(&mut self) -> Syms {
        let mut ranks: HashMap<Sym, Rank> =
            first_names().zip(0..).map(|(name, i)| (self.syms.intern(name), (0, i))).collect();
        for event in 1..=self.ranks.end() {
            for (&name, k) in self.names_of_event(event).all.iter().zip(0..) {
                ranks.entry(name).or_insert((event, k));
            }
        }
        let mut names: Vec<(Rank, Sym)> = ranks.iter().map(|(&name, &rank)| (rank, name)).collect();
        names.sort_unstable();
        let mut syms = Syms::empty(1 << 17);
        names.iter().for_each(|&(_, name)| _ = syms.intern(self.syms.text(name)));
        syms
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::testing::vm;

    thread_local!(pub(super) static STEPS: Cell<usize> = const { Cell::new(0) });

    /// As after many searches. `walks`: but not so many that no text is read again.
    fn use_index(vm: &mut Vm, walks: bool) {
        (vm.ranks.size, vm.ranks.searched) = (1 << 30, if walks { 8 << 30 } else { 64 << 30 });
    }

    /// Each file makes some of the names again, and `a.b` is a name that only an evaluation makes.
    fn files(count: usize) -> Vec<String> {
        let name = |i: usize| format!("name{}", i * 7919 % 1009);
        (0..count)
            .map(|i| {
                let sets = (i..i + 5).rev().map(|i| format!("{} = \"{}\"; ", name(i), name(i + 40)));
                format!("{{ {}inherit ({{ {} = 1; }}) {}; }}", sets.collect::<String>(), name(i + 9), name(i + 9))
            })
            .collect()
    }

    #[test]
    fn many_names_need_few_searches() {
        let (_lock, mut vm) = vm();
        let names: Vec<Sym> = (0..5000).map(|i| vm.name_of(format!("n{}", i * 7919 % 5003).as_bytes())).collect();
        let shuffled: Vec<Sym> = (0..5000).map(|i| names[i * 4003 % 5000]).collect();
        let mut order = vm.in_order(shuffled.iter().copied());
        let found: Vec<Sym> = std::iter::from_fn(|| vm.next_made(&mut order)).map(|i| shuffled[i as usize]).collect();
        assert!(found == names && order.searches <= FEW + 1, "{}", order.searches);
        // The first name needs no search for the others.
        vm.ranks.known.clear();
        let mut order = vm.in_order(shuffled);
        assert!(vm.next_made(&mut order).is_some() && order.unknown.len() > 4900);
    }

    #[test]
    fn all_names_have_the_order_of_nix() {
        for (count, is_index, odd) in
            [(300, false, ""), (300, true, ""), (300, false, "a.b"), (10, false, ""), (2, true, "")]
        {
            let (_lock, mut vm) = vm();
            for text in files(count) {
                vm.eval_text(text.as_bytes(), b"/");
            }
            vm.name_of(odd.as_bytes());
            if is_index {
                use_index(&mut vm, true);
            }
            let texts = (0..count + 60).map(|i| format!("name{i}")).chain([odd.to_string()]);
            let names: Vec<Sym> = texts.map(|text| vm.syms.intern(text.as_bytes())).collect();
            let mut order = vm.in_order(names.iter().copied());
            vm.find_all(&mut order);
            let found: Vec<Sym> = order.known.iter().rev().map(|&(_, i)| names[i as usize]).collect();
            let mut right = vm.symbols_of_nix();
            let ranks: Vec<Sym> = found.iter().map(|&name| right.intern(vm.syms.text(name))).collect();
            assert_eq!(found.len(), names.len());
            assert!(ranks.is_sorted(), "{count} files, index: {is_index}, {odd}");
        }
    }

    #[test]
    fn numbers_for_the_host_have_the_order_of_nix() {
        for index in [None, Some(true), Some(false)] {
            let (_lock, mut vm) = vm();
            let start = ["first", "j", "second"].map(|text| vm.syms.intern(text.as_bytes()));
            vm.note_names_of_host(&start);
            let mut texts = vec!["a*b<c-d", "a: b: e", "{ f.g.h.i = {}.j or 1; }", "[ x y z ]"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>();
            texts.extend(files(60));
            texts.iter().for_each(|text| _ = vm.eval_text(text.as_bytes(), b"/"));
            if let Some(walks) = index {
                use_index(&mut vm, walks);
            }
            let names =
                (0..100).map(|i| format!("name{i}")).chain("a b c-d e f g h i x y z".split(' ').map(String::from));
            let names: Vec<Sym> = names.map(|text| vm.syms.intern(text.as_bytes())).collect();
            // The host asks in another order than that of the texts, and it makes a name itself.
            let mut found: Vec<(Option<u32>, Sym)> =
                names.iter().map(|&name| (vm.number_for_host(name), name)).collect();
            let own = vm.syms.intern(b"only the host");
            found.push((vm.number_for_host(own), own));
            vm.eval_text(b"{ later = 1; }", b"/");
            let later = vm.syms.intern(b"later");
            found.push((vm.number_for_host(later), later));
            assert!(found.iter().all(|&(number, _)| number.is_some_and(|number| number >= 3)));
            found.sort_unstable();
            assert!(found.windows(2).all(|two| two[0].0 != two[1].0));
            let mut right = vm.symbols_of_nix();
            let ranks: Vec<Sym> = found.iter().map(|&(_, name)| right.intern(vm.syms.text(name))).collect();
            assert!(ranks.is_sorted(), "index: {index:?}");
        }
    }

    /// The host asks for one name after the other. The work for all of them may not grow with the square.
    #[test]
    fn steps_for_the_host_grow_with_the_number_of_names() {
        const COUNT: usize = if cfg!(miri) { 100 } else { 2_000 };
        let names = |count: usize| (0..count).map(move |i| format!("big{}", i * 7919 % count));
        let one_file = |count| vec![format!("{{ {} }}", names(count).map(|name| name + " = 1; ").collect::<String>())];
        let after_words = |count| {
            // Words that are no names here, and texts before the file that makes them.
            let mut texts =
                vec![format!("[ {}]", names(count).map(|name| format!("\"x{name}\" ")).collect::<String>())];
            texts[0].push_str(&format!(" # {}", names(count).collect::<Vec<_>>().join(" ")));
            texts.extend(files(40));
            texts.extend(one_file(count));
            texts
        };
        let small_files = |count| {
            let all: Vec<String> = names(count).collect();
            all.chunks(20).map(|names| format!("{{ {} = 1; }}", names.join(" = 1; "))).collect()
        };
        let steps = |texts: Vec<String>, count: usize, in_a_folder: bool| {
            let (_lock, mut vm) = vm();
            vm.note_names_of_host(&[]);
            let all: Vec<Sym> = names(count).map(|name| vm.syms.intern(name.as_bytes())).collect();
            texts.iter().for_each(|text| _ = vm.eval_text(text.as_bytes(), b"/"));
            if in_a_folder {
                vm.note_folder(all.clone().into());
            }
            STEPS.set(0);
            let numbers: HashSet<u32> = all.iter().filter_map(|&name| vm.number_for_host(name)).collect();
            assert_eq!(numbers.len(), count);
            STEPS.get()
        };
        let cases: [(&str, &dyn Fn(usize) -> Vec<String>, bool); 4] = [
            ("one file", &one_file, false),
            ("after words that are no names", &after_words, false),
            ("small files", &small_files, false),
            ("a folder", &|_| Vec::new(), true),
        ];
        for (case, texts, in_a_folder) in cases {
            let (few, many) =
                (steps(texts(COUNT), COUNT, in_a_folder), steps(texts(4 * COUNT), 4 * COUNT, in_a_folder));
            assert!(many <= 6 * few, "{case}: {few} steps for {COUNT} names, {many} for {}", 4 * COUNT);
        }
    }
}
