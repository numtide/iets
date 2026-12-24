//! For a debug build: after a collection, each word in the heap is the word of something that exists.

use super::mark::size_of_object;
use crate::heap::{FIRST_OBJECT, NO_THUNKS, SLOTS, at, state};
use crate::par;
use crate::vm::Vm;
use crate::word::*;

pub(super) fn check_words(vm: &Vm) {
    for (word, words) in vm.heap.all_objects() {
        let kind = words[0] as u8;
        let size = unsafe { size_of_object(&vm.shapes, at(word)) };
        assert_eq!(size.next_multiple_of(2), words.len(), "the size of the object {word:#x} {words:x?}");
        let cells = match unsafe { std::mem::transmute::<u8, Kind>(kind) } {
            Kind::Set | Kind::Frame | Kind::Overlay => &words[SLOTS..size],
            Kind::List | Kind::Lambda | Kind::Pap => &words[1..size],
            _ => &[],
        };
        check(vm, word, words, cells);
    }
    for (word, words) in vm.heap.all_thunks() {
        let state = words[0];
        let cells = if state & 3 == state::APPLY || state & state::BUSY_APPLY != 0 {
            &words[1..par::argument_count(state) as usize + SLOTS]
        } else if state == state::FAILED {
            &[]
        } else {
            &words[1..2]
        };
        check(vm, word, words, cells);
    }
}

fn check(vm: &Vm, word: Word, words: &[u32], cells: &[Word]) {
    for &cell in cells {
        let is_known = if is_obj(cell) {
            cell < FIRST_OBJECT || vm.heap.is_object(cell)
        } else {
            !is_thunk(cell) || cell < FIRST_THUNK + NO_THUNKS || vm.heap.is_known_thunk(cell)
        };
        assert!(is_known, "{word:#x} {words:x?} has the word {cell:#x}");
    }
}
