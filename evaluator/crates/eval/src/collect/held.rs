//! How native code tells a safe point about the words that it has. See the rule in `collect.rs`.

use std::collections::{HashSet, VecDeque};

use crate::error::Failed;
use crate::heap::at;
use crate::par;
use crate::run::{Args, Record};
use crate::vm::Vm;
use crate::word::{ERR, Word};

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

/// Native code that waits for a function or for a cell, and all words that it has. It lies on the stack of this native code. See
/// `Vm::opened`.
pub(super) struct Opened {
    /// The next lower one, or null.
    before: *const Opened,
    /// The `NATIVE` record of the `run` that it calls.
    pub record: *mut Record,
    caller: Caller,
    /// Null, or the place of the cell that it waits for.
    pub cell: *mut Word,
    held: *mut [&'static mut dyn Held],
}

/// The upper one, or null.
#[derive(Clone, Copy)]
pub(super) struct AllOpened(*const Opened);

impl AllOpened {
    pub const NONE: AllOpened = AllOpened(std::ptr::null());

    pub fn is_empty(self) -> bool {
        self.0.is_null()
    }

    /// From the upper one down. Two can have the same record.
    ///
    /// # Safety
    /// All of them must still wait.
    pub unsafe fn iter<'a>(self) -> impl Iterator<Item = &'a Opened> {
        std::iter::successors(unsafe { self.0.as_ref() }, |opened| unsafe { opened.before.as_ref() })
    }
}

impl Opened {
    /// The end of the operands of the code around it. `None` for the program.
    pub fn args(&self) -> Option<*mut Word> {
        self.caller.operands()
    }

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
        let is_open = !self.heap.is_small();
        self.opened_if(is_open, Caller::Builtin(args), held, f)
    }

    #[inline(always)]
    fn opened_at<T>(
        &mut self,
        caller: Caller,
        cell: *mut Word,
        held: &mut [&mut dyn Held],
        f: impl FnOnce(&mut Vm) -> T,
    ) -> T {
        let held = std::ptr::from_mut(held) as *mut [&'static mut dyn Held];
        let before = self.collector.opened;
        let opened = Opened { before: before.0, record: self.machine.cs, caller, cell, held };
        self.collector.opened = AllOpened(&raw const opened);
        let result = f(self);
        self.collector.opened = before;
        result
    }

    #[inline(always)]
    fn opened_if<T>(
        &mut self,
        is_open: bool,
        caller: Caller,
        held: &mut [&mut dyn Held],
        f: impl FnOnce(&mut Vm) -> T,
    ) -> T {
        let before = self.collector.opened;
        let mut opened = std::mem::MaybeUninit::uninit();
        if is_open {
            let held = std::ptr::from_mut(held) as *mut [&'static mut dyn Held];
            let cell = std::ptr::null_mut();
            let opened = opened.write(Opened { before: before.0, record: self.machine.cs, caller, cell, held });
            self.collector.opened = AllOpened(opened);
        }
        // One call for both: with two, the compiler puts `f` into a function of its own.
        let result = f(self);
        self.collector.opened = before;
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
        let is_open = caller.can_open() && !self.heap.is_small();
        self.opened_if(is_open, caller, held, f)
    }

    /// Forces a cell and returns it. After that it can have another word, as all words of the caller but those in `held`. A caller
    /// that is known has no others, as at a `safe_point`. The next use of the cell gets its value at once.
    #[inline(always)]
    pub(crate) fn ready(&mut self, caller: Caller, cell: Word, held: &mut [&mut dyn Held]) -> Result<Word, Failed> {
        if self.heap.settled(cell).is_some() {
            return Ok(cell);
        }
        let (cell, value) = match self.heap.is_small() {
            true => (cell, self.force_open(cell)),
            false => self.ready_later(caller, cell, held),
        };
        if value == ERR { Err(Failed) } else { Ok(cell) }
    }

    /// As `ready`, but it returns the value.
    #[inline(always)]
    pub(crate) fn ready_value(
        &mut self,
        caller: Caller,
        cell: Word,
        held: &mut [&mut dyn Held],
    ) -> Result<Word, Failed> {
        let value = match self.heap.settled(cell) {
            Some(value) => value,
            None if self.heap.is_small() => self.force_open(cell),
            None => self.ready_later(caller, cell, held).1,
        };
        if value == ERR { Err(Failed) } else { Ok(value) }
    }

    /// The cell, and its value or `ERR`.
    #[inline(never)]
    fn ready_later(&mut self, caller: Caller, mut cell: Word, held: &mut [&mut dyn Held]) -> (Word, Word) {
        if par::is_on() {
            return self.ready_with_threads(caller, cell, held);
        }
        if !caller.can_open() {
            return (cell, self.force_alone(cell));
        }
        let place = &raw mut cell;
        let value = self.opened_at(caller, place, held, |vm| vm.force_alone(cell));
        // SAFETY: a collection wrote the word only while `force_alone` ran.
        (unsafe { place.read() }, value)
    }

    #[inline(never)]
    fn ready_with_threads(&mut self, caller: Caller, mut cell: Word, held: &mut [&mut dyn Held]) -> (Word, Word) {
        // No collection comes while a helper has words.
        if self.is_helper() || self.heap.has_value(cell) || !caller.can_open() {
            return (cell, self.force_early(cell));
        }
        let place = &raw mut cell;
        let value = self.opened_at(caller, place, held, |vm| vm.force_early(cell));
        // SAFETY: as in `ready_later`.
        (unsafe { place.read() }, value)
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

    /// Whether a call from here can be in `Vm::opened`. With one thread, the loop of the program can go back to a copy of the heap,
    /// and a collection of what lies before its result would drop this copy: see `Results`.
    #[inline(always)]
    fn can_open(self) -> bool {
        match self {
            Caller::Any => false,
            Caller::Builtin(_) | Caller::Operation(_) => true,
            Caller::Program => par::is_on(),
        }
    }

    /// The end of the operands of the code around the caller. `None` if there is no such code.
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
