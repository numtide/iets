//! How native code tells a safe point about the words that it has. See the rule in `collect.rs`.

use std::collections::{HashSet, VecDeque};

use crate::error::Failed;
use crate::heap::at;
use crate::run::Args;
use crate::vm::Vm;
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

/// Native code that waits for a function or for a cell, and all words that it has. See `Vm::opened`.
pub(super) struct Opened {
    /// Where the `run` that it calls has its `NATIVE` record.
    pub place: usize,
    /// The end of the operands of the code around it.
    pub args: *mut Word,
    /// Null, or the place of the cell that it waits for.
    pub cell: *mut Word,
    held: *mut [&'static mut dyn Held],
}

impl Opened {
    /// The places for the variables of the caller, which waits.
    ///
    /// # Safety
    /// The call that made this must still run.
    pub unsafe fn held(&self) -> &mut [&'static mut dyn Held] {
        unsafe { &mut *self.held }
    }
}

impl Vm {
    /// Calls `f`, which only runs a function or forces a cell. The caller is a builtin with these arguments, and it may have no words
    /// but those in `held`, as at a `safe_point`. So a collection in the middle of `f` can also free what the builtin and the code
    /// around it made.
    #[inline(always)]
    pub(crate) fn opened<T>(&mut self, args: Args, held: &mut [&mut dyn Held], f: impl FnOnce(&mut Vm) -> T) -> T {
        self.opened_at(at(0).wrapping_add(args.0 as usize), std::ptr::null_mut(), held, f)
    }

    #[inline(always)]
    fn opened_at<T>(
        &mut self,
        args: *mut Word,
        cell: *mut Word,
        held: &mut [&mut dyn Held],
        f: impl FnOnce(&mut Vm) -> T,
    ) -> T {
        let held = std::ptr::from_mut(held) as *mut [&'static mut dyn Held];
        let place = self.records().len();
        self.collector.opened.push(Opened { place, args, cell, held });
        let result = f(self);
        self.collector.opened.pop();
        result
    }

    /// As `opened`, if the caller is known. Then the caller has only the words in `held`.
    #[inline(always)]
    pub(crate) fn opened_by<T>(
        &mut self,
        caller: Caller,
        held: &mut [&mut dyn Held],
        f: impl FnOnce(&mut Vm) -> T,
    ) -> T {
        match caller.operands() {
            Some(args) => self.opened_at(args, std::ptr::null_mut(), held, f),
            None => f(self),
        }
    }

    /// Forces a cell and returns it. After that it can have another word, as all words of the caller but those in `held`. A caller
    /// that is known has no others, as at a `safe_point`. The next use of the cell gets its value at once.
    #[inline(always)]
    pub(crate) fn ready(&mut self, caller: Caller, cell: Word, held: &mut [&mut dyn Held]) -> Result<Word, Failed> {
        if self.heap.settled(cell).is_some() {
            return Ok(cell);
        }
        self.ready_later(caller, cell, held)
    }

    #[inline(never)]
    fn ready_later(&mut self, caller: Caller, mut cell: Word, held: &mut [&mut dyn Held]) -> Result<Word, Failed> {
        let Some(args) = caller.operands() else {
            self.forced(cell)?;
            return Ok(cell);
        };
        let place = &raw mut cell;
        // SAFETY: a collection writes the word only while `forced` runs.
        unsafe {
            self.opened_at(args, place, held, |vm| vm.forced(place.read()))?;
            Ok(place.read())
        }
    }

    /// Puts a word on the stack of words that all safe points know, and returns its number. For native code that calls something
    /// with its own `Caller`. `forget` removes it, and all after it.
    #[inline(always)]
    pub(crate) fn keep(&mut self, word: Word) -> usize {
        self.collector.kept.push(word);
        self.collector.kept.len() - 1
    }

    #[inline(always)]
    pub(crate) fn kept(&self, number: usize) -> Word {
        self.collector.kept[number]
    }

    pub(crate) fn keep_other(&mut self, number: usize, word: Word) {
        self.collector.kept[number] = word;
    }

    #[inline(always)]
    pub(crate) fn forget(&mut self, number: usize) {
        self.collector.kept.truncate(number);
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

    /// The end of the operands of the code around the caller. `None` if a call from here cannot be in `Vm::opened`.
    #[inline(always)]
    pub(super) fn operands(self) -> Option<*mut Word> {
        match self {
            Caller::Any | Caller::Program => None,
            Caller::Builtin(args) => Some(at(0).wrapping_add(args.0 as usize)),
            // For the code, the last operand is not on the stack. The other one can be missing, also at the start of the stack.
            Caller::Operation(operands) => Some(at(0).wrapping_add(operands.0.wrapping_add(1) as usize)),
        }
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
