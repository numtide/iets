//! Two containers: a hash table with number keys, and a list that never moves.

use std::marker::PhantomData;

use crate::sys;

const SPREAD: u64 = 0x9E37_79B9_7F4A_7C15;
const UNUSED: u64 = u64::MAX;

/// A key of two 32-bit numbers.
#[inline(always)]
pub fn pair(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

/// 32 well mixed bits.
#[inline(always)]
pub fn spread(key: u64) -> u64 {
    key.wrapping_mul(SPREAD) >> 32
}

/// An open-address hash table. A key can be any number but `u64::MAX`.
pub struct NumberMap {
    entries: Vec<(u64, u32)>,
    used: usize,
}

impl NumberMap {
    /// `capacity` is a power of two.
    pub fn new(capacity: usize) -> NumberMap {
        assert!(capacity.is_power_of_two());
        NumberMap { entries: vec![(UNUSED, 0); capacity], used: 0 }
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
            let (found, value) = self.entries[at & mask];
            if found == key {
                return Some(value);
            }
            if found == UNUSED {
                return None;
            }
            at += 1;
        }
    }

    /// Adds a key that is not in the table.
    #[inline(never)]
    pub fn insert(&mut self, key: u64, value: u32) {
        debug_assert!(key != UNUSED && self.get(key).is_none());
        if self.used * 2 >= self.entries.len() {
            self.grow();
        }
        self.used += 1;
        self.place(key, value);
    }

    /// Adds a key, or changes its value.
    pub fn set(&mut self, key: u64, value: u32) {
        let mask = self.entries.len() - 1;
        let mut at = self.start(key);
        while self.entries[at & mask].0 != UNUSED {
            if self.entries[at & mask].0 == key {
                self.entries[at & mask].1 = value;
                return;
            }
            at += 1;
        }
        self.insert(key, value);
    }

    fn place(&mut self, key: u64, value: u32) {
        let mask = self.entries.len() - 1;
        let mut at = self.start(key);
        while self.entries[at & mask].0 != UNUSED {
            at += 1;
        }
        self.entries[at & mask] = (key, value);
    }

    #[cold]
    fn grow(&mut self) {
        let doubled = vec![(UNUSED, 0); self.entries.len() * 2];
        for (key, value) in std::mem::replace(&mut self.entries, doubled) {
            if key != UNUSED {
                self.place(key, value);
            }
        }
    }
}

/// A list with a fixed room, so its entries never move. The room costs nothing until it is used.
pub struct Table<T> {
    entries: Vec<T>,
    what: &'static str,
}

impl<T: Copy> Table<T> {
    pub fn new(what: &'static str, room: usize) -> Table<T> {
        Table { entries: Vec::with_capacity(room), what }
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

    pub fn all(&self) -> &[T] {
        &self.entries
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

    /// Drops the entries from `len` on.
    pub fn truncate(&mut self, len: u32) {
        self.entries.truncate(len as usize);
    }

    #[inline(always)]
    fn make_sure(&self, more: usize) {
        if self.entries.capacity() - self.entries.len() < more {
            crate::sys::exit_full(self.what);
        }
    }
}

/// As `Table`, but at the fixed offset `AT` of the tables, so the run loop needs no load for its address. `Region` keeps the
/// memory.
pub struct FixedTable<T, const AT: usize> {
    len: u32,
    room: u32,
    what: &'static str,
    entry: PhantomData<T>,
}

impl<T: Copy, const AT: usize> FixedTable<T, AT> {
    pub fn new(what: &'static str, bytes: usize) -> FixedTable<T, AT> {
        assert!(AT + bytes <= sys::TABLE_BYTES);
        FixedTable { len: 0, room: (bytes / size_of::<T>()) as u32, what, entry: PhantomData }
    }

    #[inline(always)]
    pub fn len(&self) -> u32 {
        self.len
    }

    #[inline(always)]
    pub fn start(&self) -> *const T {
        sys::pointer(sys::TABLES + AT) as *const T
    }

    #[inline(always)]
    pub fn get(&self, at: u32) -> T {
        self.all()[at as usize]
    }

    pub fn set(&mut self, at: u32, entry: T) {
        self.all_mut()[at as usize] = entry;
    }

    #[inline(always)]
    pub fn all(&self) -> &[T] {
        // SAFETY: `extend` wrote the first `len` entries.
        unsafe { std::slice::from_raw_parts(self.start(), self.len as usize) }
    }

    fn all_mut(&mut self) -> &mut [T] {
        // SAFETY: as in `all`.
        unsafe { std::slice::from_raw_parts_mut(self.start() as *mut T, self.len as usize) }
    }

    /// Returns the index of the entry.
    #[inline]
    pub fn push(&mut self, entry: T) -> u32 {
        self.extend(&[entry])
    }

    /// Returns the index of the first entry.
    pub fn extend(&mut self, entries: &[T]) -> u32 {
        let first = self.len;
        if entries.len() > (self.room - first) as usize {
            sys::exit_full(self.what);
        }
        // SAFETY: there is room, and nobody has a reference to it.
        unsafe {
            std::ptr::copy_nonoverlapping(entries.as_ptr(), self.start().cast_mut().add(first as usize), entries.len())
        };
        self.len += entries.len() as u32;
        first
    }

    /// Drops the entries from `len` on.
    pub fn truncate(&mut self, len: u32) {
        self.len = self.len.min(len);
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
}
