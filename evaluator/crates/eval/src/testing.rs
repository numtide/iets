//! Helpers for unit tests.

use std::sync::{Mutex, MutexGuard};

use crate::builtins::BUILTINS;
use crate::error::Failed;
use crate::heap::{Heap, is_constant, state};
use crate::par::{self, Settings};
use crate::vm::{Options, Vm};
use crate::word::*;

/// The heap has a fixed address, so only one test at a time can have one.
static HEAP: Mutex<()> = Mutex::new(());

pub type Lock = MutexGuard<'static, ()>;

fn lock() -> Lock {
    HEAP.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Use `let (_lock, mut heap) = heap();`. The last name is dropped first, and the heap must go before the lock.
pub fn heap() -> (Lock, Heap) {
    let lock = lock();
    (lock, Heap::new().expect("a heap"))
}

/// As `heap`.
pub fn vm() -> (Lock, Vm) {
    vm_with(Options::default())
}

pub fn vm_with(options: Options) -> (Lock, Vm) {
    let lock = lock();
    (lock, Vm::new(options).expect("an evaluator"))
}

/// The value of an expression as `nix-instantiate --eval --strict` prints it, or `error: …`.
pub fn eval(expression: &str) -> String {
    eval_with(Options::default(), expression)
}

pub fn eval_with(options: Options, expression: &str) -> String {
    eval_as(options, expression, true)
}

pub fn eval_as(options: Options, expression: &str, strict: bool) -> String {
    eval_and_count(options, expression, strict).0
}

/// As `eval`, with several threads.
pub fn eval_with_threads(count: u32, expression: &str) -> String {
    eval_as_program(Options { threads: many(count), ..Options::default() }, expression, true)
}

/// It starts again with one thread, if it must.
pub fn eval_as_program(options: Options, expression: &str, strict: bool) -> String {
    let alone = Options { threads: Settings::with_threads(1), ..options.clone() };
    let (text, needs_order) = eval_and_count(options, expression, strict);
    if needs_order { eval_as(alone, expression, strict) } else { text }
}

/// Settings that make each cell with work a task for a helper.
pub fn many(count: u32) -> Settings {
    Settings { batch: 1, start: 0, ..Settings::with_threads(count) }
}

/// The second value is `needs_order`: whether the text is of no use.
pub fn eval_and_count(options: Options, expression: &str, strict: bool) -> (String, bool) {
    let has_threads = options.threads.most > 1;
    let (_lock, mut vm) = vm_with(options);
    let value = vm.eval_text(expression.as_bytes(), b"/");
    let mut text = printed(&mut vm, value, strict);
    if text.is_err() && value != ERR && vm.has_second_pass() && vm.go_alone() {
        text = printed(&mut vm, value, strict);
    }
    par::wait_idle(&mut vm);
    let out = text.unwrap_or_else(|Failed| [b"error: ", vm.error.current.msg.as_bytes()].concat());
    // Each thread knows only its own objects.
    if !has_threads {
        check_heap(&vm);
    }
    (String::from_utf8_lossy(&out).into_owned(), vm.needs_order())
}

fn printed(vm: &mut Vm, cell: Word, strict: bool) -> Result<Vec<u8>, Failed> {
    let mut out = Vec::new();
    let value = vm.forced(cell)?;
    if strict {
        vm.deep(value)?;
    } else {
        vm.prepare_to_show();
    }
    vm.print(value, &mut out)?;
    Ok(out)
}

/// As `eval`, with the stack that the program has. A test thread has only a small one.
pub fn eval_deep(expression: &str) -> String {
    let expression = expression.to_string();
    native::stack::with_stack(1 << 30, move || eval(&expression))
}

/// A small generator of numbers. The same seed gives the same numbers.
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Random {
        Random(seed)
    }

    pub fn below(&mut self, end: u32) -> u32 {
        self.0 = self.0.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405_7B7E_F767_814F);
        (((self.0 >> 32) * end as u64) >> 32) as u32
    }
}

/// Checks each object and each thunk: the size, the kind of each word in it, and that no work is left half done. Call it when
/// nothing is evaluated. A release build does not know where the objects are, so there it checks nothing.
pub fn check_heap(vm: &Vm) {
    let check = Check { vm };
    for (word, words) in vm.heap.all_objects() {
        check.object(word, words).unwrap_or_else(|problem| panic!("object {word:#x} {words:x?}: {problem}"));
    }
    for (word, words) in vm.heap.all_thunks() {
        check.thunk(words).unwrap_or_else(|problem| panic!("thunk {word:#x} {words:x?}: {problem}"));
    }
}

struct Check<'v> {
    vm: &'v Vm,
}

type Checked = Result<(), String>;

fn ensure(holds: bool, problem: &str) -> Checked {
    if holds { Ok(()) } else { Err(problem.to_string()) }
}

const SET: u32 = Kind::Set as u32;
const LIST: u32 = Kind::List as u32;
const LAMBDA: u32 = Kind::Lambda as u32;
const STR: u32 = Kind::Str as u32;
const PATH: u32 = Kind::Path as u32;
const FLOAT: u32 = Kind::Float as u32;
const BIG: u32 = Kind::Big as u32;
const PAP: u32 = Kind::Pap as u32;
const FRAME: u32 = Kind::Frame as u32;
const MAPPED: u32 = Kind::Mapped as u32;
const OVERLAY: u32 = Kind::Overlay as u32;
const BUFFER: u32 = Kind::Buffer as u32;

impl Check<'_> {
    fn object(&self, word: Word, words: &[u32]) -> Checked {
        let x = words[0] >> 8;
        let size = |used: usize| ensure(words.len() == used.next_multiple_of(2), "wrong size");
        match words[0] & 0xFF {
            // Slots that are not filled yet can have any value.
            FRAME => {
                size(2 + x as usize)?;
                self.frame(words[1])
            }
            SET => {
                let n = self.shape_size(words[1])?;
                size(2 + n)?;
                self.cells(&words[2..2 + n])
            }
            MAPPED => self.mapped(words),
            OVERLAY => self.overlay(words),
            LIST => {
                let items = self.vm.heap.items(word).expect("a list");
                ensure(!items.is_empty(), "an empty list")?;
                let first = (items.as_ptr().addr().wrapping_sub(words.as_ptr().addr())) / 4;
                if first >= words.len() {
                    return self.view(words, words[2], items.as_ptr().addr(), items.len() * 4);
                }
                size(first + items.len())?;
                self.cells(items)
            }
            LAMBDA => {
                size(2)?;
                self.body(x)?;
                self.frame(words[1])
            }
            STR | PATH => {
                let bytes = self.vm.heap.text_of_object(word);
                if bytes.as_ptr().addr() != words.as_ptr().addr() + 12 {
                    return self.view(words, words[3], bytes.as_ptr().addr(), bytes.len());
                }
                size(3 + bytes.len().div_ceil(4))
            }
            BUFFER => {
                let (capacity, start, end) = (words[1] as usize, words[2] as usize, words[3] as usize);
                ensure(start < end && end <= capacity, "wrong part in use")?;
                size(4 + if x == 1 { capacity } else { capacity.div_ceil(4) })?;
                self.cells(if x == 1 { &words[4 + start..4 + end] } else { &[] })
            }
            FLOAT | BIG => ensure(words.len() == 4, "wrong size"),
            PAP => {
                size(2 + x as usize)?;
                ensure(self.vm.heap.is_function(words[1]), "no function")?;
                self.cells(&words[2..2 + x as usize])
            }
            _ => Err("unknown kind".to_string()),
        }
    }

    /// A text or a list that shows a part of its owner.
    fn view(&self, words: &[u32], owner: Word, start: usize, bytes: usize) -> Checked {
        ensure(words.len() <= 6, "wrong size")?;
        let heap = &self.vm.heap;
        ensure(heap.is_object(owner) || is_constant(owner), "no owner")?;
        let (from, units) = match heap.kind(owner) {
            Some(Kind::Str | Kind::Path) => {
                (heap.text_of_object(owner).as_ptr().addr(), heap.text_of_object(owner).len())
            }
            Some(Kind::List) => (heap.items(owner).unwrap().as_ptr().addr(), heap.items(owner).unwrap().len() * 4),
            Some(Kind::Buffer) => return ensure(heap.is_in_use(owner, start, bytes), "outside of the buffer"),
            _ => return ensure(false, "wrong owner"),
        };
        ensure(from <= start && start + bytes <= from + units, "outside of the owner")
    }

    fn mapped(&self, words: &[u32]) -> Checked {
        let n = self.shape_size(words[1])?;
        ensure(words.len() == (4 + n).next_multiple_of(2), "wrong size")?;
        for &slot in &words[2..2 + n] {
            ensure(slot == HOLE || self.cell(slot).is_ok(), "wrong cell")?;
        }
        let source = words[3 + n];
        if self.vm.heap.kind(words[2 + n]) == Some(Kind::Frame) {
            let lit = self.vm.code.lits.get(source);
            self.frame(words[2 + n])?;
            return ensure(lit.shape == words[1] && lit.origin == words[0] >> 8, "another literal");
        }
        self.cell(words[2 + n])?;
        ensure(source != EMPTY_SET && self.vm.is_set(source), "the source is no set")?;
        ensure(self.vm.shape_word(source) == words[1], "the source has other names")
    }

    fn overlay(&self, words: &[u32]) -> Checked {
        let [_, shape, flat, bound, count, ..] = *words else { return Err("wrong size".to_string()) };
        let layers = &words[5..5 + count as usize];
        ensure(count != 0, "no layers")?;
        let mut size = 0;
        for &layer in layers.iter().chain((flat != 0).then_some(&flat)) {
            let kind = self.vm.heap.kind(layer);
            ensure(layer != 0 && matches!(kind, Some(Kind::Set | Kind::Mapped)), "wrong kind of layer")?;
            size += self.shape_size(self.vm.shape_word(layer))?;
        }
        if self.shape_size(shape).is_err() {
            ensure(flat == 0 && bound as usize >= size, "wrong bound")?;
            return Ok(());
        }
        ensure(bound as usize == self.shape_size(shape)?, "wrong bound for the shape")?;
        ensure(flat == 0 || self.vm.shape_word(flat) == shape, "the flat set has other names")
    }

    fn thunk(&self, words: &[u32]) -> Checked {
        let (state, second) = (words[0], words[1]);
        ensure(words.len().is_multiple_of(2), "wrong size")?;
        match state & 3 {
            state::DONE => {
                ensure(!is_thunk(second), "done with a thunk")?;
                self.cell(second)?;
                let keeps = self.vm.heap.keeps_cell(second);
                ensure(keeps == (state == state::DONE_CELL), "wrong state for this value")
            }
            state::CODE => {
                ensure(words.len() == 2, "wrong size")?;
                self.body(state >> 2)?;
                self.frame(second)
            }
            state::APPLY => {
                let count = (state >> 2) as usize;
                ensure(words.len() == (2 + count).next_multiple_of(2), "wrong size")?;
                self.cell(second)?;
                self.cells(&words[2..2 + count])
            }
            _ => ensure(state == state::FAILED, "still busy"),
        }
    }

    fn shape_size(&self, shape: ShapeId) -> Result<usize, String> {
        ensure((shape as usize) < self.vm.shapes.len(), "no shape")?;
        Ok(self.vm.shapes.size(shape) as usize)
    }

    fn body(&self, body: BodyId) -> Checked {
        ensure(body < self.vm.code.bodies.len(), "no body")
    }

    fn frame(&self, frame: Word) -> Checked {
        ensure(self.vm.heap.is_object(frame) && self.vm.heap.kind(frame) == Some(Kind::Frame), "no frame in the heap")
            .or_else(|problem| ensure(frame == 0, &problem))
    }

    fn cells(&self, cells: &[Word]) -> Checked {
        cells.iter().try_for_each(|&cell| self.cell(cell))
    }

    fn cell(&self, cell: Word) -> Checked {
        let known = if is_obj(cell) {
            let is_known = self.vm.heap.is_object(cell) || is_constant(cell);
            is_known && self.vm.heap.kind(cell) != Some(Kind::Frame)
        } else if is_thunk(cell) {
            self.vm.heap.is_known_thunk(cell)
        } else if is_symbol(cell) {
            (word_sym(cell) as usize) < self.vm.syms.len()
        } else if is_builtin(cell) {
            ((cell - FIRST_BUILTIN) as usize) < BUILTINS.len()
        } else {
            is_small_int(cell) || matches!(cell, NULL | FALSE | TRUE | EMPTY_LIST | EMPTY_SET)
        };
        if known { Ok(()) } else { Err(format!("wrong cell {cell:#x}")) }
    }
}

mod tests {
    use super::*;
    use crate::sys;

    /// The evaluator uses native recursion, as in `main`.
    const STACK: usize = 1 << 30;

    /// `NIXPKGS` is the source tree, and `WORKLOAD` is the absolute path of a Nix file.
    #[test]
    #[ignore = "needs nixpkgs, and a minute in a debug build"]
    fn the_heap_is_good_after_a_workload() {
        native::stack::with_stack(STACK, || {
            let variable = |name: &[u8]| sys::env(name).expect("NIXPKGS and WORKLOAD");
            let nixpkgs = (b"nixpkgs".to_vec(), variable(b"NIXPKGS"));
            let (_lock, mut vm) = vm_with(Options { search_path: vec![nixpkgs], ..Options::default() });
            let value = vm.import(&variable(b"WORKLOAD"));
            let forced = vm.forced(value);
            assert!(forced.is_ok());
            check_heap(&vm);
        });
    }
}
