//! Two containers: a hash table with number keys, and a list that gets its memory in large steps.
//!
//! With several threads, one of them changes a table while the others read it. See `par.rs`.

use std::alloc::Layout;
use std::mem::MaybeUninit;
use std::ops::{Index, IndexMut};

use crate::par;
use crate::sys::{exit_full, need_memory, only_reserve, room_for};

const SPREAD: u64 = 0x9E37_79B9_7F4A_7C15;

/// A key of two 32-bit numbers.
#[inline(always)]
pub fn pair(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

/// The places of an open-address hash table: a power of two of them.
pub struct Slots<T: Copy> {
    /// The mask lies before the first place. So a reader gets both with one load, while another thread puts a larger table here.
    start: *mut T,
    /// Smaller tables that another thread can still read.
    old: Vec<*mut T>,
    /// The first growth makes at least so many places.
    usual: usize,
}

/// The places at one time. A search stays in them.
#[derive(Clone, Copy)]
pub struct View<T> {
    start: *mut T,
    pub mask: usize,
}

impl<T> View<T> {
    #[inline(always)]
    pub fn place(&self, at: usize) -> *mut T {
        unsafe { self.start.add(at & self.mask) }
    }
}

impl<T: Copy> Slots<T> {
    /// The bytes before the first place.
    const HEAD: usize = 64;

    /// `count` is a power of two.
    pub fn new(count: usize, unused: T) -> Slots<T> {
        Slots { start: Slots::filled(count, unused), old: Vec::new(), usual: 0 }
    }

    /// A small table that soon has `usual` places. The memory of the large tables takes a third of the time of a small evaluation.
    pub fn small(usual: usize, unused: T) -> Slots<T> {
        Slots { start: Slots::filled((usual / 16).max(8), unused), old: Vec::new(), usual }
    }

    fn filled(count: usize, unused: T) -> *mut T {
        assert!(count.is_power_of_two());
        let layout = Slots::<T>::layout(count);
        need_memory(layout.size());
        // SAFETY: the layout has the head and `count` places.
        unsafe {
            let memory = std::alloc::alloc(layout);
            assert!(!memory.is_null(), "no memory for a table");
            crate::sys::populate(memory, layout.size());
            let start = memory.add(Slots::<T>::HEAD);
            (start as *mut usize).sub(1).write(count - 1);
            let start = start as *mut T;
            for at in 0..count {
                start.add(at).write(unused);
            }
            start
        }
    }

    fn layout(count: usize) -> Layout {
        Layout::from_size_align(Slots::<T>::HEAD + count * size_of::<T>(), Slots::<T>::HEAD).expect("a layout")
    }

    /// An allocator can keep freed blocks with their pages, so the memory goes back to the system first.
    fn free(start: *mut T) {
        // SAFETY: `filled` made it.
        unsafe {
            let layout = Slots::<T>::layout(*(start as *const usize).sub(1) + 1);
            let memory = (start as *mut u8).sub(Slots::<T>::HEAD);
            crate::sys::give_back(std::slice::from_raw_parts_mut(memory as *mut MaybeUninit<u8>, layout.size()));
            std::alloc::dealloc(memory, layout);
        }
    }

    #[inline(always)]
    pub fn view(&self) -> View<T> {
        // SAFETY: `grow` publishes an address after it has written all that lies there.
        unsafe {
            let start = par::read_address(&raw const self.start);
            View { start, mask: *(start as *const usize).sub(1) }
        }
    }

    pub fn len(&self) -> usize {
        self.view().mask + 1
    }

    pub fn bytes(&self) -> usize {
        self.len() * size_of::<T>()
    }

    /// All places, for a table that no other thread knows.
    pub fn all_mut(&mut self) -> &mut [T] {
        // SAFETY: `filled` has made them.
        unsafe { std::slice::from_raw_parts_mut(self.start, self.len()) }
    }

    /// Makes the table at least twice as large. `fill` copies the entries from the first view to the second one.
    pub fn grow(&mut self, unused: T, fill: impl FnOnce(View<T>, View<T>)) {
        let old = self.view();
        let count = (self.len() * 2).max(self.usual);
        let start = Slots::filled(count, unused);
        fill(old, View { start, mask: count - 1 });
        // SAFETY: a field of this table.
        unsafe { par::publish_address(&raw mut self.start, start) };
        if par::is_on() {
            self.old.push(old.start);
        } else {
            Slots::free(old.start);
        }
    }
}

impl<T: Copy> Drop for Slots<T> {
    fn drop(&mut self) {
        Slots::free(self.start);
        self.old.iter().for_each(|&start| Slots::free(start));
    }
}

/// In parts, because a number of 64 bits would make it a third larger.
#[derive(Clone, Copy)]
#[repr(C)]
struct Entry {
    high: u32,
    low: u32,
    value: u32,
}

impl Entry {
    const UNUSED: Entry = Entry { high: u32::MAX, low: 0, value: 0 };
}

/// 32 well mixed bits.
#[inline(always)]
pub(crate) fn spread(key: u64) -> u64 {
    key.wrapping_mul(SPREAD) >> 32
}

/// An open-address hash table. The high half of a key is not `u32::MAX`. With several threads, `get` can miss a new key.
pub struct NumberMap {
    entries: Slots<Entry>,
    used: usize,
}

impl NumberMap {
    /// `capacity` is a power of two.
    pub fn new(capacity: usize) -> NumberMap {
        NumberMap { entries: Slots::new(capacity, Entry::UNUSED), used: 0 }
    }

    /// See `Slots::small`.
    pub fn small(usual: usize) -> NumberMap {
        NumberMap { entries: Slots::small(usual, Entry::UNUSED), used: 0 }
    }

    #[inline(always)]
    pub fn get(&self, key: u64) -> Option<u32> {
        // SAFETY: a place of the table, and `put` writes `high` last.
        unsafe { NumberMap::find(self.entries.view(), key).ok().map(|entry| par::read(&raw const (*entry).value)) }
    }

    /// The entry of a key, or the free place for it.
    #[inline(always)]
    fn find(entries: View<Entry>, key: u64) -> Result<*mut Entry, *mut Entry> {
        debug_assert!((key >> 32) as u32 != u32::MAX);
        let mut at = spread(key) as usize;
        loop {
            let entry = entries.place(at);
            // SAFETY: as in `get`.
            unsafe {
                let high = par::read(&raw const (*entry).high);
                if high == (key >> 32) as u32 && (*entry).low == key as u32 {
                    return Ok(entry);
                }
                if high == u32::MAX {
                    return Err(entry);
                }
            }
            at += 1;
        }
    }

    /// Adds a key that is not in the table.
    #[inline(never)]
    pub fn insert(&mut self, key: u64, value: u32) {
        debug_assert!(self.get(key).is_none());
        if self.used * 3 >= self.entries.len() * 2 {
            self.grow();
        }
        self.used += 1;
        put(self.entries.view(), key, value);
    }

    /// Adds a key, or changes its value.
    pub fn set(&mut self, key: u64, value: u32) {
        match NumberMap::find(self.entries.view(), key) {
            // SAFETY: a place of the table.
            Ok(entry) => unsafe { par::publish(&raw mut (*entry).value, value) },
            Err(_) => self.insert(key, value),
        }
    }

    /// Drops all entries if there are more than `count`. Then the table has the size `capacity` again.
    pub fn restart_over(&mut self, count: usize, capacity: usize) {
        if self.used > count {
            *self = NumberMap::new(capacity);
        }
    }

    pub fn bytes(&self) -> usize {
        self.entries.bytes()
    }

    #[cold]
    fn grow(&mut self) {
        self.entries.grow(Entry::UNUSED, |old, new| {
            for at in 0..=old.mask {
                // SAFETY: a place of the table.
                let Entry { high, low, value } = unsafe { *old.place(at) };
                if high != u32::MAX {
                    put(new, pair(high, low), value);
                }
            }
        });
    }
}

/// Adds a key that is not in the table.
fn put(entries: View<Entry>, key: u64, value: u32) {
    if let Err(entry) = NumberMap::find(entries, key) {
        // SAFETY: a free place. A reader that sees `high` finds the rest.
        unsafe {
            (*entry).value = value;
            (*entry).low = key as u32;
            par::publish(&raw mut (*entry).high, (key >> 32) as u32);
        }
    }
}

/// Finds the numbers of things by their hashes. The caller keeps the things, and gives them growing numbers.
pub struct Numbers {
    /// Number + 1, or 0. At most half of them are in use.
    slots: Slots<u32>,
    used: usize,
}

impl Numbers {
    /// `capacity` is a power of two.
    pub fn new(capacity: usize) -> Numbers {
        Numbers { slots: Slots::new(capacity, 0), used: 0 }
    }

    /// See `Slots::small`.
    pub fn small(usual: usize) -> Numbers {
        Numbers { slots: Slots::small(usual, 0), used: 0 }
    }

    /// The number of a thing, or the free slot for it. With several threads, `is_it` finds each number that it gets, and a new
    /// thing can be missing.
    #[inline(always)]
    pub fn find(&self, hash: u32, is_it: impl Fn(u32) -> bool) -> Result<u32, usize> {
        let slots = self.slots.view();
        let mut at = hash as usize;
        loop {
            // SAFETY: a place of the table.
            let slot = unsafe { par::read(slots.place(at)) };
            if slot == 0 {
                return Err(at & slots.mask);
            }
            if is_it(slot - 1) {
                return Ok(slot - 1);
            }
            at += 1;
        }
    }

    /// Adds the newest number to the free slot that `find` gave. `hash_of` gives the hashes of all numbers again.
    pub fn add(&mut self, slot: usize, number: u32, hash_of: impl Fn(u32) -> u32) {
        // SAFETY: a place of the table. A reader that sees the number finds the thing.
        unsafe { par::publish(self.slots.view().place(slot), number + 1) };
        self.used += 1;
        if self.used * 2 > self.slots.len() {
            self.slots.grow(0, |old, new| {
                for at in 0..=old.mask {
                    // SAFETY: places of both tables.
                    unsafe {
                        let slot = *old.place(at);
                        if slot != 0 {
                            *free_place(new, hash_of(slot - 1)) = slot;
                        }
                    }
                }
            });
        }
    }

    /// The hashes have changed. The things have the numbers below `count`, and one without a hash is not found again. With one
    /// thread only.
    pub fn index_again(&mut self, count: u32, hash_of: impl Fn(u32) -> Option<u32>) {
        let slots = self.slots.view();
        for at in 0..=slots.mask {
            // SAFETY: a place of the table.
            unsafe { *slots.place(at) = 0 };
        }
        self.used = 0;
        for number in 0..count {
            if let Some(hash) = hash_of(number) {
                // SAFETY: a place of the table.
                unsafe { *free_place(slots, hash) = number + 1 };
                self.used += 1;
            }
        }
    }

    /// Only these numbers stay, in a new table. No other thread may use the old one.
    pub fn restart(&mut self, capacity: usize, numbers: &[u32], hash_of: impl Fn(u32) -> u32) {
        *self = Numbers::new(capacity.max(numbers.len() * 2).next_power_of_two());
        self.used = numbers.len();
        for &number in numbers {
            // SAFETY: a place of the table.
            unsafe { *free_place(self.slots.view(), hash_of(number)) = number + 1 };
        }
    }

    pub fn bytes(&self) -> usize {
        self.slots.bytes()
    }
}

/// The first place that is 0 for an entry with this hash.
pub fn free_place<T: Copy + PartialEq + Default>(slots: View<T>, hash: u32) -> *mut T {
    let mut at = hash as usize;
    // SAFETY: a place of a table that no other thread knows.
    while unsafe { *slots.place(at) } != T::default() {
        at += 1;
    }
    slots.place(at)
}

/// Takes the memory for the entries `from..to`, which can be after the last one.
fn populate<T>(entries: &Vec<T>, from: usize, to: usize) {
    debug_assert!(from <= to && to <= entries.capacity());
    crate::sys::populate(entries.as_ptr().wrapping_add(from) as *const u8, (to - from) * size_of::<T>());
}

/// Drops a list. An allocator can keep freed blocks with their pages, so the memory goes back to the system first.
pub(crate) fn give_back<T>(mut entries: Vec<T>) {
    entries.clear();
    crate::sys::give_back(entries.spare_capacity_mut());
}

/// Makes a buffer empty, and drops its memory if it is large.
pub fn clear_buffer<T: Copy>(buffer: &mut Vec<T>) {
    buffer.clear();
    if buffer.capacity() * size_of::<T>() > KEPT_BUFFER {
        give_back(std::mem::take(buffer));
    }
}

const KEPT_BUFFER: usize = 128 << 10;

/// Buffers that nobody uses now. A function that can run inside of itself takes one, so a short list needs no new memory.
pub struct Spare<T>(Vec<Vec<T>>);

impl<T> Default for Spare<T> {
    fn default() -> Spare<T> {
        Spare(Vec::new())
    }
}

impl<T: Copy> Spare<T> {
    /// An empty buffer.
    #[inline(always)]
    pub fn take(&mut self) -> Vec<T> {
        self.0.pop().unwrap_or_default()
    }

    #[inline(always)]
    pub fn put(&mut self, mut buffer: Vec<T>) {
        clear_buffer(&mut buffer);
        self.0.push(buffer);
    }
}

/// The memory that a table gets at once.
const STEP_BYTES: usize = 16 << 10;

/// A list that takes its memory in large steps, because a page fault for each page is slow.
///
/// A thread that got the number of an entry from another one reads it without a lock. The length can be an old one then, so an
/// index is only compared with the room.
pub struct Table<T> {
    entries: Vec<T>,
    /// There is memory for this many entries.
    ready: usize,
    /// The name of a table with a fixed room: its entries never move, and the room costs nothing until it is used.
    fixed: Option<&'static str>,
}

impl<T> Index<usize> for Table<T> {
    type Output = T;

    #[inline(always)]
    fn index(&self, at: usize) -> &T {
        assert!(at < self.entries.capacity());
        // SAFETY: a number of an entry, which its writer wrote before the number.
        unsafe { &*self.entries.as_ptr().add(at) }
    }
}

impl<T> IndexMut<usize> for Table<T> {
    #[inline(always)]
    fn index_mut(&mut self, at: usize) -> &mut T {
        assert!(at < self.entries.capacity());
        // SAFETY: as in `index`.
        unsafe { &mut *self.entries.as_mut_ptr().add(at) }
    }
}

impl<T> Default for Table<T> {
    fn default() -> Table<T> {
        Table::growing(0)
    }
}

impl<T> Table<T> {
    /// `room` is the largest number of entries. There is less if the address space has a limit.
    pub fn new(what: &'static str, room: usize) -> Table<T> {
        let mut entries = Vec::new();
        let mut fits = room_for(room * size_of::<T>()) / size_of::<T>();
        while only_reserve(|| entries.try_reserve_exact(fits)).is_err() {
            fits /= 2;
        }
        Table { entries, ready: 0, fixed: Some(what) }
    }

    /// A table that all threads read, so its entries cannot move. One thread alone starts with room for `first` entries.
    pub fn shared(what: &'static str, room: usize, first: usize) -> Table<T> {
        if par::is_on() { Table::new(what, room) } else { Table::growing(first) }
    }

    #[inline(always)]
    pub fn len(&self) -> u32 {
        self.entries.len() as u32
    }

    #[inline(always)]
    pub fn start(&self) -> *const T {
        self.entries.as_ptr()
    }

    /// Entries that belong together, so the number of the first one tells that all of them are there.
    #[inline(always)]
    pub fn part(&self, first: u32, count: u32) -> &[T] {
        let (first, count) = (first as usize, count as usize);
        assert!(first + count <= self.entries.capacity());
        // SAFETY: as in `index`.
        unsafe { std::slice::from_raw_parts(self.entries.as_ptr().add(first), count) }
    }

    /// Without the room that is not used.
    pub fn bytes(&self) -> usize {
        self.entries.len() * size_of::<T>()
    }

    /// All entries, for a thread that has the lock.
    #[inline(always)]
    pub fn all(&self) -> &[T] {
        &self.entries
    }

    #[inline(always)]
    pub fn all_mut(&mut self) -> &mut [T] {
        &mut self.entries
    }

    /// The number of entries that fit in this table.
    pub fn room(&self) -> usize {
        self.entries.capacity()
    }

    /// The number of entries that fit before the entries move or a fixed table is full.
    pub fn free(&self) -> usize {
        self.entries.capacity() - self.entries.len()
    }

    /// Returns the index of the entry.
    #[inline]
    pub fn push(&mut self, entry: T) -> u32 {
        self.make_sure(1);
        self.entries.push(entry);
        self.len() - 1
    }

    /// Drops the entries from `len` on.
    pub fn truncate(&mut self, len: u32) {
        self.entries.truncate(len as usize);
    }

    /// The same, and their memory goes back to the system. The table keeps its room.
    pub fn free_after(&mut self, len: u32) {
        self.truncate(len);
        let unused = self.ready - self.entries.len();
        crate::sys::give_back(&mut self.entries.spare_capacity_mut()[..unused]);
        self.ready = self.entries.len();
    }

    /// Room for so many new entries, which the caller has to fill.
    #[inline(always)]
    pub fn add_room(&mut self, count: usize) -> *mut T {
        self.make_sure(count);
        let first = self.entries.len();
        // SAFETY: `make_sure` has made room for them.
        unsafe {
            self.entries.set_len(first + count);
            self.entries.as_mut_ptr().add(first)
        }
    }

    /// Gives the memory of these entries back to the system. Nobody reads them again.
    pub fn free_part(&mut self, entries: std::ops::Range<usize>) {
        assert!(entries.end <= self.entries.len());
        // SAFETY: a part of the entries, which have no destructor that anything calls.
        unsafe {
            let first = self.entries.as_mut_ptr().add(entries.start) as *mut MaybeUninit<T>;
            crate::sys::give_back(std::slice::from_raw_parts_mut(first, entries.len()));
        }
    }

    #[inline(always)]
    fn make_sure(&mut self, more: usize) {
        if self.ready - self.entries.len() < more {
            self.get_ready(self.entries.len() + more);
        }
    }

    /// A table without a limit. Its entries move when it grows.
    pub fn growing(capacity: usize) -> Table<T> {
        Table { entries: Vec::with_capacity(capacity), ready: 0, fixed: None }
    }

    #[cold]
    #[inline(never)]
    fn get_ready(&mut self, len: usize) {
        if len > self.entries.capacity() {
            self.make_room(len);
        }
        if self.fixed.is_some() && len > self.entries.capacity() / 2 {
            crate::ahead::note_short();
        }
        let step = (STEP_BYTES / size_of::<T>()).max(len / 16);
        let ready = (len + step).min(self.entries.capacity());
        need_memory((ready - self.ready) * size_of::<T>());
        populate(&self.entries, self.ready, ready);
        self.ready = ready;
    }

    fn make_room(&mut self, len: usize) {
        if let Some(what) = self.fixed {
            exit_full(what);
        }
        if len > u32::MAX as usize {
            exit_full("list");
        }
        let mut entries = Vec::with_capacity(len.max(self.entries.capacity() * 2));
        self.ready = self.entries.len();
        populate(&entries, 0, self.ready);
        entries.append(&mut self.entries);
        give_back(std::mem::replace(&mut self.entries, entries));
    }
}

impl<T: Copy> Table<T> {
    #[inline(always)]
    pub fn get(&self, at: u32) -> T {
        self[at as usize]
    }

    pub fn set(&mut self, at: u32, entry: T) {
        self[at as usize] = entry;
    }

    /// Returns the index of the first entry.
    pub fn extend(&mut self, entries: &[T]) -> u32 {
        self.make_sure(entries.len());
        let first = self.len();
        self.entries.extend_from_slice(entries);
        first
    }

    /// Adds equal entries until there are `len`.
    pub fn fill_up(&mut self, len: usize, entry: T) {
        self.make_sure(len.saturating_sub(self.entries.len()));
        self.entries.resize(len.max(self.entries.len()), entry);
    }

    /// Drops all entries, and the memory if it is large.
    pub fn clear(&mut self) {
        clear_buffer(&mut self.entries);
        self.ready = self.ready.min(self.entries.capacity());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_keeps_all_keys_when_it_grows() {
        let mut map = NumberMap::new(4);
        const MANY: u32 = if cfg!(miri) { 100 } else { 5000 };
        for i in 0..MANY {
            map.insert(pair(i % 7, i), i * 3);
        }
        map.set(pair(3, 3), 1);
        map.set(pair(9, 3), 2);
        for i in 0..MANY {
            let expected = if i == 3 { 1 } else { i * 3 };
            assert_eq!(map.get(pair(i % 7, i)), Some(expected));
        }
        assert_eq!(map.get(pair(9, 3)), Some(2));
        assert_eq!(map.get(pair(9, 4)), None);
    }

    #[test]
    fn a_small_table_gets_its_usual_size() {
        let (mut map, mut numbers) = (NumberMap::small(1 << 10), Numbers::small(1 << 10));
        let sizes = |map: &NumberMap, numbers: &Numbers| (map.entries.len(), numbers.slots.len());
        assert_eq!(sizes(&map, &numbers), (64, 64));
        let hash = |number: u32| number.wrapping_mul(0x9E37_79B1);
        for number in 0..100 {
            map.insert(number as u64, number);
            let slot = numbers.find(hash(number), |known| known == number).expect_err("a new number");
            numbers.add(slot, number, hash);
        }
        assert_eq!(sizes(&map, &numbers), (1 << 10, 1 << 10));
        for number in 0..100 {
            assert_eq!(map.get(number as u64), Some(number));
            assert_eq!(numbers.find(hash(number), |known| known == number), Ok(number));
        }
    }

    #[test]
    fn numbers_that_stay_are_found_again() {
        const MANY: u32 = if cfg!(miri) { 100 } else { 5000 };
        let hash = |number: u32| (number / 3).wrapping_mul(0x9E37_79B1);
        let mut numbers = Numbers::new(4);
        let add = |numbers: &mut Numbers, number: u32| {
            let slot = numbers.find(hash(number), |known| known == number).expect_err("a new number");
            numbers.add(slot, number, hash);
        };
        (0..MANY).for_each(|number| add(&mut numbers, number));
        let kept: Vec<u32> = (0..MANY).filter(|number| number % 7 == 0).collect();
        numbers.restart(4, &kept, hash);
        for number in 0..MANY {
            let is_found = numbers.find(hash(number), |known| known == number).is_ok();
            assert_eq!(is_found, number % 7 == 0);
        }
        (0..MANY).filter(|number| number % 7 != 0).for_each(|number| add(&mut numbers, number));
        assert!((0..MANY).all(|number| numbers.find(hash(number), |known| known == number) == Ok(number)));
    }

    #[test]
    fn a_table_gives_memory_back() {
        const MANY: u32 = 100_000;
        let mut table = Table::growing(MANY as usize);
        (0..MANY).for_each(|i| _ = table.push(i));
        table.free_part(20_000..60_000);
        assert!((0..20_000).chain(60_000..MANY).all(|i| table.get(i) == i));
        table.free_after(10);
        assert_eq!((table.len(), table.push(7)), (10, 10));
        let room = table.add_room(2);
        unsafe { (room.write(8), room.add(1).write(9)) };
        assert_eq!(table.all()[8..], [8, 9, 7, 8, 9]);
        assert_eq!(table.room(), MANY as usize);
    }

    #[test]
    fn table_does_not_move() {
        const MANY: u32 = if cfg!(miri) { 100 } else { 100_000 };
        let mut table = Table::new("test table", 1 << 20);
        table.push(1u32);
        let start = table.start();
        for i in 0..MANY {
            table.push(i);
        }
        assert_eq!(table.extend(&[7, 8]), MANY + 1);
        assert_eq!(table.start(), start);
        assert_eq!(table.get(MANY + 2), 8);
    }

    #[test]
    fn growing_table_keeps_its_entries() {
        const MANY: u32 = if cfg!(miri) { 100 } else { 100_000 };
        let mut table = Table::growing(0);
        for i in 0..MANY {
            assert_eq!(table.push(i), i);
        }
        table.extend(&[MANY, MANY + 1]);
        table.fill_up(MANY as usize + 500, 7);
        table.fill_up(3, 8);
        assert!(table.all()[..MANY as usize + 2].iter().copied().eq(0..MANY + 2));
        assert_eq!(table.all()[MANY as usize + 2..], [7; 498]);
    }
}
