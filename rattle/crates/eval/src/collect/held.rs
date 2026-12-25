//! How native code tells a safe point about the words that it has. See the rule in `collect.rs`.

use std::collections::{HashSet, VecDeque};

use crate::run::Args;
use crate::word::Word;

/// What native code keeps in its variables at a safe point.
pub trait Held {
    /// Calls `add` for the place of each word.
    fn places(&mut self, add: &mut dyn FnMut(*mut Word));

    /// The words can have new values.
    fn renewed(&mut self) {}
}

impl Held for Word {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        add(self);
    }
}

impl Held for Option<Word> {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        if let Some(word) = self {
            add(word);
        }
    }
}

impl<T: Held> Held for Vec<T> {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        self.iter_mut().for_each(|held| held.places(add));
    }
}

impl Held for VecDeque<Word> {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        self.iter_mut().for_each(|word| word.places(add));
    }
}

impl Held for [Word; 2] {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        self.iter_mut().for_each(|word| word.places(add));
    }
}

impl<K> Held for (K, Word) {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        add(&raw mut self.1);
    }
}

impl<K, L> Held for (K, L, Word) {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        add(&raw mut self.2);
    }
}

/// A set of objects.
#[derive(Default)]
pub struct Seen {
    all: Vec<Word>,
    index: HashSet<Word>,
}

impl Seen {
    /// Whether it is new.
    pub fn insert(&mut self, object: Word) -> bool {
        let is_new = self.index.insert(object);
        if is_new {
            self.all.push(object);
        }
        is_new
    }
}

impl Held for Seen {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        self.all.places(add);
    }

    fn renewed(&mut self) {
        self.index = self.all.iter().copied().collect();
    }
}

/// Who called a function that has a safe point in it.
#[derive(Clone, Copy)]
pub enum Caller {
    /// Code that can have words that nobody else knows. So there is no safe point.
    Any,
    /// A builtin that has no words but its arguments, and that needs no other word after the call.
    Builtin(Args),
    /// An operation of some code with two operands, which lie on the operand stack. Its record has the frame, as for a builtin.
    Operation(Args),
    /// The program. It has only handles, and there is nothing on the stacks.
    Program,
}

impl Caller {
    #[inline(always)]
    pub(crate) fn is_known(self) -> bool {
        !matches!(self, Caller::Any)
    }
}

/// Stands for a word that the program keeps while the evaluator goes on. The word itself can change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle(u32);

/// The words of the program.
#[derive(Default)]
pub(crate) struct Handles {
    words: Vec<Word>,
    free: Vec<u32>,
}

impl Handles {
    pub fn hold(&mut self, word: Word) -> Handle {
        if let Some(number) = self.free.pop() {
            self.words[number as usize] = word;
            return Handle(number);
        }
        self.words.push(word);
        Handle(self.words.len() as u32 - 1)
    }

    pub fn word(&self, handle: Handle) -> Word {
        self.words[handle.0 as usize]
    }

    pub fn release(&mut self, handle: Handle) {
        self.words[handle.0 as usize] = 0;
        self.free.push(handle.0);
    }

    pub fn words(&mut self) -> impl Iterator<Item = &mut Word> {
        self.words.iter_mut().filter(|word| **word != 0)
    }
}
