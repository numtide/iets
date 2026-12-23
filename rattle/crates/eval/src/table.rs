//! Two containers: a hash table with number keys, and a list that gets its memory in large steps.

use std::ops::{Index, IndexMut};

use crate::sys::{exit_full, room_for};

const SPREAD: u64 = 0x9E37_79B9_7F4A_7C15;
const UNUSED: u64 = u64::MAX;

/// A key of two 32-bit numbers.
#[inline(always)]
pub fn pair(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

/// In parts, because a number of 64 bits would make it a third larger.
#[derive(Clone, Copy)]
struct Entry {
    high: u32,
    low: u32,
    value: u32,
}

impl Entry {
    const UNUSED: Entry = Entry { high: u32::MAX, low: u32::MAX, value: 0 };

    #[inline(always)]
    fn has(self, key: u64) -> bool {
        self.low == key as u32 && self.high == (key >> 32) as u32
    }
}

/// 32 well mixed bits.
#[inline(always)]
pub fn spread(key: u64) -> u64 {
    key.wrapping_mul(SPREAD) >> 32
}

/// An open-address hash table. A key can be any number but `u64::MAX`.
pub struct NumberMap {
    entries: Vec<Entry>,
    used: usize,
}

impl NumberMap {
    /// `capacity` is a power of two.
    pub fn new(capacity: usize) -> NumberMap {
        assert!(capacity.is_power_of_two());
        NumberMap { entries: filled(capacity, Entry::UNUSED), used: 0 }
    }

    #[inline(always)]
    fn start(&self, key: u64) -> usize {
        spread(key) as usize & (self.entries.len() - 1)
    }

    #[inline(always)]
    pub fn get(&self, key: u64) -> Option<u32> {
        let mask = self.entries.len() - 1;
        let mut at = self.start(key);
        loop {
            let entry = self.entries[at & mask];
            if entry.has(key) {
                return Some(entry.value);
            }
            if entry.has(UNUSED) {
                return None;
            }
            at += 1;
        }
    }

    /// Adds a key that is not in the table.
    #[inline(never)]
    pub fn insert(&mut self, key: u64, value: u32) {
        debug_assert!(key != UNUSED && self.get(key).is_none());
        if self.used * 3 >= self.entries.len() * 2 {
            self.grow();
        }
        self.used += 1;
        self.place(key, value);
    }

    /// Adds a key, or changes its value.
    pub fn set(&mut self, key: u64, value: u32) {
        let mask = self.entries.len() - 1;
        let mut at = self.start(key);
        while !self.entries[at & mask].has(UNUSED) {
            if self.entries[at & mask].has(key) {
                self.entries[at & mask].value = value;
                return;
            }
            at += 1;
        }
        self.insert(key, value);
    }

    fn place(&mut self, key: u64, value: u32) {
        let mask = self.entries.len() - 1;
        let mut at = self.start(key);
        while !self.entries[at & mask].has(UNUSED) {
            at += 1;
        }
        self.entries[at & mask] = Entry { high: (key >> 32) as u32, low: key as u32, value };
    }

    /// Drops all entries if there are more than `count`. Then the table has the size `capacity` again.
    pub fn restart_over(&mut self, count: usize, capacity: usize) {
        if self.used > count {
            give_back(std::mem::replace(self, NumberMap::new(capacity)).entries);
        }
    }

    pub fn bytes(&self) -> usize {
        self.entries.len() * size_of::<Entry>()
    }

    #[cold]
    fn grow(&mut self) {
        let doubled = filled(self.entries.len() * 2, Entry::UNUSED);
        let old = std::mem::replace(&mut self.entries, doubled);
        for entry in old.iter().filter(|entry| !entry.has(UNUSED)) {
            self.place(pair(entry.high, entry.low), entry.value);
        }
        give_back(old);
    }
}

/// Finds the numbers of things by their hashes. The caller keeps the things, and gives them growing numbers.
pub struct Numbers {
    /// Number + 1, or 0. At most half of them are in use.
    slots: Vec<u32>,
}

impl Numbers {
    /// `capacity` is a power of two.
    pub fn new(capacity: usize) -> Numbers {
        assert!(capacity.is_power_of_two());
        Numbers { slots: filled(capacity, 0) }
    }

    /// The number of a thing, or the free slot for it.
    #[inline(always)]
    pub fn find(&self, hash: u32, is_it: impl Fn(u32) -> bool) -> Result<u32, usize> {
        let mask = self.slots.len() - 1;
        let mut at = hash as usize & mask;
        while self.slots[at] != 0 {
            if is_it(self.slots[at] - 1) {
                return Ok(self.slots[at] - 1);
            }
            at = (at + 1) & mask;
        }
        Err(at)
    }

    /// Adds the newest number to the free slot that `find` gave. `hash_of` gives the hashes of all numbers again.
    pub fn add(&mut self, slot: usize, number: u32, hash_of: impl Fn(u32) -> u32) {
        self.slots[slot] = number + 1;
        if (number as usize + 1) * 2 > self.slots.len() {
            let doubled = filled(self.slots.len() * 2, 0);
            let old = std::mem::replace(&mut self.slots, doubled);
            for &used in old.iter().filter(|&&used| used != 0) {
                if let Err(slot) = self.find(hash_of(used - 1), |_| false) {
                    self.slots[slot] = used;
                }
            }
            give_back(old);
        }
    }

    pub fn bytes(&self) -> usize {
        self.slots.len() * size_of::<u32>()
    }
}

/// A new list of equal entries, for a hash table: all its memory is in use from the start.
pub fn filled<T: Copy>(count: usize, entry: T) -> Vec<T> {
    let mut entries = Vec::with_capacity(count);
    populate(&entries, 0, count);
    entries.resize(count, entry);
    entries
}

/// Takes the memory for the entries `from..to`, which can be after the last one.
fn populate<T>(entries: &Vec<T>, from: usize, to: usize) {
    debug_assert!(from <= to && to <= entries.capacity());
    crate::sys::populate(entries.as_ptr().wrapping_add(from) as *const u8, (to - from) * size_of::<T>());
}

/// Drops a list. The heap of Rattle keeps freed blocks with their pages, so the memory goes back to the system first.
pub fn give_back<T: Copy>(mut entries: Vec<T>) {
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

/// The memory that a table gets at once.
const STEP_BYTES: usize = 16 << 10;

/// A list that takes its memory in large steps, because a page fault for each page is slow.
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
        &self.entries[at]
    }
}

impl<T> IndexMut<usize> for Table<T> {
    #[inline(always)]
    fn index_mut(&mut self, at: usize) -> &mut T {
        &mut self.entries[at]
    }
}

impl<T: Copy> Default for Table<T> {
    fn default() -> Table<T> {
        Table::growing(0)
    }
}

impl<T: Copy> Table<T> {
    /// `room` is the largest number of entries. There is less if the address space has a limit.
    pub fn new(what: &'static str, room: usize) -> Table<T> {
        let mut entries = Vec::new();
        let mut fits = room_for(room * size_of::<T>()) / size_of::<T>();
        while entries.try_reserve_exact(fits).is_err() {
            fits /= 2;
        }
        Table { entries, ready: 0, fixed: Some(what) }
    }

    #[inline(always)]
    pub fn len(&self) -> u32 {
        self.entries.len() as u32
    }

    #[inline(always)]
    pub fn start(&self) -> *const T {
        self.entries.as_ptr()
    }

    #[inline(always)]
    pub fn get(&self, at: u32) -> T {
        self.entries[at as usize]
    }

    pub fn set(&mut self, at: u32, entry: T) {
        self.entries[at as usize] = entry;
    }

    /// Without the room that is not used.
    pub fn bytes(&self) -> usize {
        self.entries.len() * size_of::<T>()
    }

    #[inline(always)]
    pub fn all(&self) -> &[T] {
        &self.entries
    }

    #[inline(always)]
    pub fn all_mut(&mut self) -> &mut [T] {
        &mut self.entries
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

    /// Drops the entries from `len` on.
    pub fn truncate(&mut self, len: u32) {
        self.entries.truncate(len as usize);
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
        let step = (STEP_BYTES / size_of::<T>()).max(len / 16);
        let ready = (len + step).min(self.entries.capacity());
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
        entries.extend_from_slice(&self.entries);
        give_back(std::mem::replace(&mut self.entries, entries));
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
