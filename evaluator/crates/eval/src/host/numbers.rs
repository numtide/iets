//! The numbers that the host has for cells and values of this evaluator. All other code of `host` gets a word only from here.
//!
//! A collection moves things, and the host keeps its numbers. So a number is a word and an age. Until the next collection the word
//! is right, and nothing has to be looked up. The collection puts all numbers of its age into a table, and a new age begins. So
//! an address that is used again gets another number.

use std::cell::RefCell;
use std::collections::HashMap;

use native::host::layout::{CORE, Ref};

use crate::word::*;

/// So many words can wait before equal ones become one.
const LEAST: usize = 1 << 16;

pub(super) struct Numbers {
    age: u32,
    /// The words that got a number of this age. One can be here several times.
    given: RefCell<Vec<Word>>,
    /// How long `given` was after the last `tidy`.
    tidied: usize,
    /// Where the things are now that have a number of an earlier age.
    old: HashMap<u64, Word>,
    index: HashMap<Word, u64>,
}

impl Default for Numbers {
    fn default() -> Numbers {
        Numbers { age: 1, given: RefCell::default(), tidied: 0, old: HashMap::new(), index: HashMap::new() }
    }
}

fn number_of(age: u32, word: Word) -> u64 {
    (age as u64) << 32 | word as u64
}

impl Numbers {
    /// It is never 0.
    pub fn number(&self, word: Word) -> Ref {
        let id = if word >= FIRST_IMMEDIATE {
            word as u64
        } else if let Some(&id) = self.index.get(&word) {
            id
        } else {
            self.given.borrow_mut().push(word);
            number_of(self.age, word)
        };
        Ref { id, side: CORE, zero: 0 }
    }

    pub fn word(&self, id: u64) -> Word {
        let age = (id >> 32) as u32;
        if age == 0 || age == self.age {
            return id as Word;
        }
        *self.old.get(&id).unwrap_or_else(|| panic!("the host does not have the number {id:#x}"))
    }

    /// For `forget_after`.
    pub fn place(&self) -> usize {
        self.given.borrow().len()
    }

    /// The host does not keep the number that `number` gave for this word at this place.
    pub fn forget_after(&mut self, place: usize, word: Word) {
        let given = self.given.get_mut();
        if given.get(place) == Some(&word) {
            given.swap_remove(place);
        }
    }

    /// The host can ask for the same thing again and again.
    pub fn tidy(&mut self) {
        let given = self.given.get_mut();
        if given.len() >= LEAST.max(2 * self.tidied) {
            given.sort_unstable();
            given.dedup();
            self.tidied = given.len();
        }
    }

    pub fn count(&self) -> usize {
        self.given.borrow().len() + self.old.len()
    }

    /// The words are roots, and they change. After that comes `moved`.
    pub fn words(&mut self) -> impl Iterator<Item = &mut Word> {
        self.end_age();
        self.old.values_mut()
    }

    fn end_age(&mut self) {
        let age = self.age;
        self.old.extend(self.given.get_mut().drain(..).map(|word| (number_of(age, word), word)));
        self.tidied = 0;
    }

    pub fn moved(&mut self) {
        self.end_age();
        self.age = self.age.checked_add(1).expect("a number of the next age");
        self.make_index();
    }

    fn make_index(&mut self) {
        self.index.clear();
        // A cell that is done has become its value, which can have a number, too. The host knows a set by that one.
        let is_of_value = |id: u64| !is_thunk(id as Word);
        for (&id, &word) in &self.old {
            let known = self.index.entry(word).or_insert(id);
            // One of two numbers, but always the same one.
            if (is_of_value(id), *known) > (is_of_value(*known), id) {
                *known = id;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::FIRST_OBJECT;

    const VALUE: Word = FIRST_OBJECT + 10;
    const CELL: Word = FIRST_THUNK + 10;

    fn move_all(numbers: &mut Numbers, to: impl Fn(Word) -> Word) {
        numbers.words().for_each(|word| *word = to(*word));
        numbers.moved();
    }

    #[test]
    fn a_number_stays_and_an_address_gets_a_new_one() {
        let mut numbers = Numbers::default();
        let (first, second) = (numbers.number(CELL).id, numbers.number(CELL + 5).id);
        assert_eq!((numbers.word(first), numbers.number(CELL).id), (CELL, first));
        move_all(&mut numbers, |word| word - 5);
        assert_eq!((numbers.word(first), numbers.word(second)), (CELL - 5, CELL));
        assert_eq!(numbers.number(CELL).id, second);
        assert_ne!(numbers.number(CELL + 5).id, second);
        assert_eq!(numbers.number(NULL).id, NULL as u64);
        assert_eq!(numbers.word(NULL as u64), NULL);
    }

    #[test]
    fn the_number_of_a_value_wins() {
        for _ in 0..20 {
            let mut numbers = Numbers::default();
            let (cell, value) = (numbers.number(CELL).id, numbers.number(VALUE).id);
            move_all(&mut numbers, |_| VALUE - 1);
            assert_eq!(numbers.number(VALUE - 1).id, value);
            assert_eq!(numbers.word(cell), VALUE - 1);
        }
    }

    #[test]
    fn equal_words_become_one() {
        let mut numbers = Numbers::default();
        for _ in 0..LEAST {
            numbers.number(CELL);
        }
        numbers.tidy();
        assert_eq!(numbers.count(), 1);
        let place = numbers.place();
        numbers.number(VALUE);
        numbers.forget_after(place, VALUE);
        assert_eq!(numbers.count(), 1);
    }
}
