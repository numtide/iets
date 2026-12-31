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
//! With several threads, no log has this order. Then these functions give any order, and only inside of `Vm::unordered`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;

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
    /// `readDir` made the names of the shape, in the order of their bytes.
    Folder(ShapeId),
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

/// The fields of `Vm` for this module.
pub struct Ranks {
    /// False for a helper thread, because nobody reads its log.
    is_used: bool,
    log: Vec<Event>,
    /// By symbol: whether `log` has it as an `Event::Name`.
    noted: Vec<bool>,
    /// The ranks that an operation needed before.
    known: HashMap<Sym, Rank>,
    /// The bytes of all files up to the event `searched_to`, and how many bytes the searches read.
    size: usize,
    /// How many events there were before the first helper.
    sure: u32,
    searched_to: u32,
    searched: usize,
    /// By the hash of a name: the first event that has it, up to the event `indexed`. The event can also have another name
    /// with the same hash, or a word that is no name.
    first: NumberMap,
    indexed: u32,
    /// The events up to this one did not make the name, but `first` has one of them.
    absent: HashMap<Sym, u32>,
    /// The names that `exact.rs` found in a file.
    files: HashMap<FileId, Rc<[Sym]>>,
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
        Ranks {
            is_used: true,
            log: Vec::with_capacity(1 << 15),
            // The system gives this memory without a write.
            noted: vec![false; if cfg!(miri) { 1 << 10 } else { 1 << 17 }],
            ..Ranks::unused()
        }
    }

    /// For a helper thread.
    pub(crate) fn unused() -> Ranks {
        Ranks {
            is_used: false,
            log: Vec::new(),
            noted: Vec::new(),
            known: HashMap::default(),
            size: 0,
            sure: 0,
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
        if !self.is_used {
            return;
        }
        let at = name as usize;
        if at >= self.noted.len() {
            let mut noted = vec![false; (at + 1).next_power_of_two()];
            noted[..self.noted.len()].copy_from_slice(&self.noted);
            self.noted = noted;
        }
        self.noted[at] = true;
        self.log.push(Event::Name(name));
    }

    /// The shapes that this has.
    pub(crate) fn shapes(&self) -> impl Iterator<Item = ShapeId> {
        self.log.iter().filter_map(|event| if let Event::Folder(names) = *event { Some(names) } else { None })
    }

    pub(crate) fn note_folder(&mut self, names: ShapeId) {
        self.add_event(Event::Folder(names));
    }

    pub(crate) fn note_file(&mut self, file: FileId) {
        self.add_event(Event::File(file));
    }

    fn add_event(&mut self, event: Event) {
        if self.is_used {
            self.log.push(event);
        }
    }

    /// `made` has the names of the file, as `exact.rs` found them.
    pub(crate) fn keep_names(&mut self, file: FileId, mut made: Vec<Sym>) {
        if !self.is_used {
            return;
        }
        let mut seen = HashSet::<Sym>::default();
        made.retain(|&name| seen.insert(name));
        if self.files.insert(file, made.into()).is_none() {
            self.new.push(file);
        }
    }

    pub(crate) fn names_of_files(&self) -> impl Iterator<Item = (FileId, &[Sym])> {
        self.files.iter().map(|(&file, names)| (file, &names[..]))
    }

    /// The names that no image has.
    pub(crate) fn new_names(&self) -> impl Iterator<Item = (FileId, &[Sym])> {
        self.new.iter().map(|file| (*file, &self.files[file][..]))
    }

    /// The host has made these names, in this order, since the last call. At the first call, these are all that it has.
    pub(crate) fn note_names_of_host(&mut self, names: &[Sym]) {
        if !self.numbers.is_empty() {
            return names.iter().for_each(|&name| self.note(name));
        }
        self.known = names.iter().zip(0..).map(|(&name, i)| (name, (0, i))).collect();
        self.numbers = vec![names.len() as u32];
    }

    fn count_search(&mut self, event: u32, size: usize) {
        self.searched += size;
        if event > self.searched_to {
            self.size += size;
            self.searched_to = event;
        }
    }

    fn end(&self) -> u32 {
        self.log.len() as u32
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
}

impl Vm {
    /// The symbol of a text that is a name from now on.
    pub fn name_of(&mut self, text: &[u8]) -> Sym {
        let name = self.syms.intern(text);
        self.ranks.note(name);
        name
    }

    pub(crate) fn in_order(&mut self, names: impl IntoIterator<Item = Sym>) -> InOrder {
        if !self.knows_order() {
            let known = names.into_iter().zip(0..).map(|(_, i)| (Reverse((0, i)), i)).collect::<Vec<_>>();
            return InOrder { known: known.into_iter().rev().collect(), unknown: Vec::new() };
        }
        self.in_order_of_log(names)
    }

    fn in_order_of_log(&mut self, names: impl IntoIterator<Item = Sym>) -> InOrder {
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
        InOrder { known, unknown }
    }

    /// Whether the order of these names needs no search.
    pub(crate) fn knows_order_of(&self, shape: ShapeId) -> bool {
        const FEW: usize = 16;
        let names = self.shapes.names(shape);
        self.knows_order() && names.len() <= FEW && names.iter().all(|name| self.ranks.known.contains_key(name))
    }

    /// The places of names, first those whose order is sure: Nix made these before the first helper worked, and all others later.
    pub(crate) fn sure_order(&mut self, names: &[Sym]) -> (Vec<usize>, Vec<usize>) {
        if names.len() < 2 || self.is_helper() {
            let all = (0..names.len()).collect();
            return if names.len() < 2 { (all, Vec::new()) } else { (Vec::new(), all) };
        }
        let end = self.ranks.sure;
        let mut order = self.in_order_of_log(names.iter().copied());
        let late = order.known.partition_point(|(Reverse(rank), _)| rank.0 > end);
        if order.unknown.is_empty() && late == 0 {
            return (order.known.iter().rev().map(|entry| entry.1 as usize).collect(), Vec::new());
        }
        let late: Vec<_> = order.known.drain(..late).collect();
        let mut first = Vec::with_capacity(names.len());
        loop {
            let limit = order.known.last().map_or(end, |(Reverse(rank), _)| rank.0);
            if !order.unknown.is_empty()
                && let Some(event) = self.next_event(limit, &order.unknown)
            {
                self.search_event(event, &order.unknown);
                self.move_known(&mut order);
                continue;
            }
            let Some((_, i)) = order.known.pop() else { break };
            first.push(i as usize);
        }
        let mut others: Vec<usize> = order
            .unknown
            .iter()
            .map(|entry| entry.1)
            .chain(late.iter().map(|entry| entry.1))
            .map(|i| i as usize)
            .collect();
        if others.len() == 1 {
            first.append(&mut others);
        }
        (first, others)
    }

    /// The first helper starts now.
    pub(crate) fn note_first_helper_in_ranks(&mut self) {
        if self.knows_order() {
            self.ranks.sure = self.ranks.end();
        }
    }

    /// Takes the next name out of the list. It reads only as much of the log as it needs.
    pub(crate) fn next_made(&mut self, order: &mut InOrder) -> Option<u32> {
        if order.known.is_empty() && order.unknown.len() == 1 {
            return order.unknown.pop().map(|(_, i)| i);
        }
        while !order.unknown.is_empty() {
            let limit = order.known.last().map(|(Reverse(rank), _)| rank.0);
            let end = limit.unwrap_or(self.ranks.end());
            match self.next_event(end, &order.unknown) {
                Some(event) => self.search_event(event, &order.unknown),
                None if limit.is_none() => self.add_unknown(&order.unknown),
                None => break,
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

    /// Some slots of a set in the order of Nix.
    pub(crate) fn slots_in_order(&mut self, shape: ShapeId, slots: Vec<u32>) -> Vec<u32> {
        if slots.len() < 2 || !self.knows_order() { slots } else { self.slots_in_order_of_log(shape, slots) }
    }

    /// Without the order of all threads, this is the order in which the main thread met the names. It is the right one if no
    /// helper was the first to meet one of them.
    pub(crate) fn likely_slot_order(&mut self, shape: ShapeId) -> Vec<u32> {
        let slots: Vec<u32> = (0..self.shapes.size(shape)).collect();
        if slots.len() < 2 { slots } else { self.slots_in_order_of_log(shape, slots) }
    }

    fn slots_in_order_of_log(&mut self, shape: ShapeId, slots: Vec<u32>) -> Vec<u32> {
        let names: Vec<Sym> = slots.iter().map(|&slot| self.shapes.names(shape)[slot as usize]).collect();
        let mut order = self.in_order_of_log(names);
        self.find_all(&mut order);
        order.known.iter().rev().map(|&(_, i)| slots[i as usize]).collect()
    }

    /// Finds the ranks of all names. `next_made` looks at all of them for each one, so the time would grow with the square.
    fn find_all(&mut self, order: &mut InOrder) {
        const FEW: usize = 16;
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
                Event::Name(name) => wanted.contains(&name),
                Event::File(file) if !self.has_names(file) => {
                    let text = self.files.text(file);
                    self.ranks.count_search(event, text.len());
                    filter.may_have_name(text, || self.code.left_out_of(file))
                }
                _ => true,
            };
            if !may_have {
                continue;
            }
            for (&name, k) in self.names_of_event(event).iter().zip(0..) {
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
        let mut see_all = |vm: &mut Vm, slots: &[u32]| {
            slots.iter().try_for_each(|&slot| {
                let (name, cell) = (vm.shapes.names(shape)[slot as usize], vm.slot(set, slot));
                see(vm, name, cell)
            })
        };
        if self.knows_order() || self.shapes.size(shape) < 2 {
            let slots = self.slot_order(shape);
            return see_all(self, &slots);
        }
        let names = self.shapes.names(shape).to_vec();
        let (first, others) = self.sure_order(&names);
        let slots = |places: Vec<usize>| places.into_iter().map(|i| i as u32).collect::<Vec<_>>();
        see_all(self, &slots(first))?;
        if self.is_helper() {
            return self.unordered(others.len(), |vm| see_all(vm, &slots(others)));
        }
        let cells: Vec<Word> = others.iter().map(|&i| self.slot(set, i as u32)).collect();
        let open = self.settle(&cells).places;
        if open.len() > 1 {
            self.need_order()?;
        }
        let done = (0..others.len()).filter(|i| !open.contains(i)).map(|i| others[i]).collect();
        self.unordered(others.len(), |vm| see_all(vm, &slots(done)))?;
        see_all(self, &slots(open.into_iter().map(|i| others[i]).collect()))
    }

    /// The name that Nix made first.
    pub fn first_made(&mut self, names: &[Sym]) -> Option<Sym> {
        if names.len() > 1 && !self.knows_order() {
            let _ = self.need_order();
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
            Event::Name(name) => wanted.contains(&name),
            Event::File(file) if !self.has_names(file) => {
                let text = self.files.text(file);
                self.ranks.count_search(event, text.len());
                filter.may_have_name(text, || self.code.left_out_of(file))
            }
            _ => self.names_of_event(event).iter().any(|name| wanted.contains(name)),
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
        match self.event(event) {
            Event::File(file) if !self.has_names(file) => {
                let mut has_name = false;
                let wanted = self.syms.text(name);
                let is_clear = each_name(self.files.text(file), |word| has_name |= word == wanted);
                has_name || !is_clear
            }
            _ => self.names_of_event(event).contains(&name),
        }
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
            for &name in &*self.names_of_event(event) {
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
                self.ranks.known.insert(name, (self.ranks.end(), 0));
            }
        }
    }

    /// Finds the names that the event made. No event before it made one of them.
    fn search_event(&mut self, event: u32, names: &[(Sym, u32)]) {
        let made = self.names_of_event(event);
        if let &[(name, _)] = names {
            // The host asks for one name after the other, and a table of a large file for each of them costs too much.
            let k = made.iter().position(|&other| other == name);
            return self.note_search(event, name, k.map(|k| k as u32));
        }
        let made: HashMap<Sym, u32> = made.iter().copied().zip(0..).collect();
        for &(name, _) in names {
            self.note_search(event, name, made.get(&name).copied());
        }
    }

    fn note_search(&mut self, event: u32, name: Sym, found: Option<u32>) {
        match found {
            Some(k) => _ = self.ranks.known.insert(name, (event, k)),
            None => _ = self.ranks.absent.insert(name, event),
        }
    }

    fn event(&self, number: u32) -> Event {
        self.ranks.log[number as usize - 1]
    }

    fn names_of_event(&mut self, event: u32) -> Rc<[Sym]> {
        match self.event(event) {
            Event::Name(name) => vec![name].into(),
            Event::Folder(shape) => self.names_of_folder(shape),
            Event::File(file) => self.names_of_file(file),
        }
    }

    fn names_of_folder(&mut self, shape: ShapeId) -> Rc<[Sym]> {
        self.shapes.order(shape, &self.syms);
        (0..self.shapes.size(shape)).map(|k| self.shapes.nth_by_name(shape, k).0).collect()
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
            Some(names) => _ = self.ranks.files.insert(file, names),
            None => _ = self.ranks.absent_files.insert(file),
        }
        is_there
    }

    fn names_of_file(&mut self, file: FileId) -> Rc<[Sym]> {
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
        let mut order = self.in_order_of_log([name]);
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
                Event::Folder(shape) => self.shapes.size(shape),
                // Between two names is at least one byte.
                Event::File(file) => self.files.text(file).len() as u32 / 2 + 1,
            };
            let start = *self.ranks.numbers.last()?;
            self.ranks.numbers.push(start.saturating_add(room));
        }
        let (start, end) = (self.ranks.numbers[event.checked_sub(1)? as usize], self.ranks.numbers[event as usize]);
        (end <= MOST).then_some(start..end)
    }

    /// Symbols that have the order of Nix, for all names until now.
    pub(crate) fn symbols_of_nix(&mut self) -> Syms {
        let mut ranks: HashMap<Sym, Rank> =
            first_names().zip(0..).map(|(name, i)| (self.syms.intern(name), (0, i))).collect();
        for event in 1..=self.ranks.end() {
            for (&name, k) in self.names_of_event(event).iter().zip(0..) {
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
    use super::*;
    use crate::testing::vm;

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
                vm.ranks.searched = usize::MAX;
            }
            let texts = (0..count + 60).map(|i| format!("name{i}")).chain([odd.to_string()]);
            let names: Vec<Sym> = texts.map(|text| vm.syms.intern(text.as_bytes())).collect();
            let mut order = vm.in_order_of_log(names.iter().copied());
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
        for is_index in [false, true] {
            let (_lock, mut vm) = vm();
            let start = ["first", "j", "second"].map(|text| vm.syms.intern(text.as_bytes()));
            vm.ranks.note_names_of_host(&start);
            let mut texts = vec!["a*b<c-d", "a: b: e", "{ f.g.h.i = {}.j or 1; }", "[ x y z ]"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>();
            texts.extend(files(60));
            texts.iter().for_each(|text| _ = vm.eval_text(text.as_bytes(), b"/"));
            if is_index {
                vm.ranks.searched = usize::MAX;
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
            assert!(ranks.is_sorted(), "index: {is_index}");
        }
    }
}
