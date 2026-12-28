//! The numbers that the host has for cells and values of this evaluator. All other code of `host` gets a word only from here.
//!
//! A collection moves things, and the host keeps its numbers. So a number is a word and an age. Until the next collection the word
//! is right, and nothing has to be looked up. The collection puts all numbers of its age into a table, and a new age begins. So
//! an address that is used again gets another number. The host can have millions of them, so the tables are sorted lists.

use std::cell::RefCell;

use native::host::layout::{CORE, Ref};

use crate::word::*;

/// So many words can wait before equal ones become one.
const LEAST: usize = 1 << 17;

pub(super) struct Numbers {
    age: u32,
    /// The words that got a number of this age. One can be here several times.
    given: RefCell<Vec<Word>>,
    /// `tidy` waits until `given` is so long.
    next_tidy: usize,
    /// The numbers of the earlier ages, and where their things are now.
    old: Vec<u64>,
    words: Vec<Word>,
    /// The words that have such a number, each one time, with its place in `old`.
    index: Vec<(Word, u32)>,
}

impl Default for Numbers {
    fn default() -> Numbers {
        Numbers {
            age: 1,
            given: RefCell::default(),
            next_tidy: LEAST,
            old: Vec::new(),
            words: Vec::new(),
            index: Vec::new(),
        }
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
        } else if let Ok(at) = self.index.binary_search_by_key(&word, |entry| entry.0) {
            self.old[self.index[at].1 as usize]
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
        match self.old.binary_search(&id) {
            Ok(at) => self.words[at],
            Err(_) => panic!("the host does not have the number {id:#x}"),
        }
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
        let before = given.len();
        if before >= self.next_tidy {
            given.sort_unstable();
            given.dedup();
            let is_poor = given.len() > before / 2;
            self.next_tidy = LEAST.max(given.len() * if is_poor { 8 } else { 2 });
        }
    }

    pub fn count(&self) -> usize {
        self.given.borrow().len() + self.old.len()
    }

    /// The words are roots, and they change. After that comes `moved`.
    pub fn words(&mut self) -> impl Iterator<Item = &mut Word> {
        self.end_age();
        self.words.iter_mut()
    }

    fn end_age(&mut self) {
        let mut given = self.given.take();
        given.sort_unstable();
        given.dedup();
        self.old.extend(given.iter().map(|&word| number_of(self.age, word)));
        self.words.append(&mut given);
        debug_assert!(self.old.is_sorted());
        self.next_tidy = LEAST;
    }

    pub fn moved(&mut self) {
        self.end_age();
        self.age = self.age.checked_add(1).expect("a number of the next age");
        self.make_index();
    }

    fn make_index(&mut self) {
        self.index.clear();
        self.index.extend(self.words.iter().zip(0..).map(|(&word, at)| (word, at)));
        self.index.sort_unstable();
        // A cell that is done has become its value, which can have a number, too. The host knows a set by that one.
        let is_of_value = |at: u32| !is_thunk(self.old[at as usize] as Word);
        self.index.dedup_by(|next, known| {
            let is_equal = next.0 == known.0;
            if is_equal && is_of_value(next.1) && !is_of_value(known.1) {
                known.1 = next.1;
            }
            is_equal
        });
    }

    /// The host does not have these numbers any more.
    pub fn release(&mut self, numbers: &[u64]) {
        let mut numbers = numbers.to_vec();
        numbers.sort_unstable();
        let is_known = |id: u64| numbers.binary_search(&id).is_err();
        let age = self.age;
        self.given.get_mut().retain(|&word| is_known(number_of(age, word)));
        let mut words = self.old.iter().map(|&id| is_known(id));
        self.words.retain(|_| words.next() == Some(true));
        self.old.retain(|&id| is_known(id));
        let most = 2 * self.old.len();
        self.old.shrink_to(most);
        self.words.shrink_to(most);
        self.index.clear();
        self.index.shrink_to(most);
        self.make_index();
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
        numbers.forget_after(place, CELL);
        assert_eq!(numbers.count(), 2);
        numbers.forget_after(place, VALUE);
        assert_eq!(numbers.count(), 1);
    }

    #[test]
    #[should_panic(expected = "does not have the number")]
    fn a_number_that_came_back_has_no_word() {
        let mut numbers = Numbers::default();
        let ids = [CELL, VALUE].map(|word| numbers.number(word).id);
        move_all(&mut numbers, |word| word);
        numbers.release(&ids[..1]);
        assert_eq!((numbers.word(ids[1]), numbers.count()), (VALUE, 1));
        numbers.word(ids[0]);
    }
}
