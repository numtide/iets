//! For a debug build: after a collection, each word in the heap is the word of something that exists.

use super::mark::size_of_object;
use crate::heap::views::{items_in_buffer, items_in_list, owner_of_view};
use crate::heap::{FIRST_OBJECT, NO_THUNKS, SLOTS, at, state};
use crate::par;
use crate::vm::Vm;
use crate::word::*;

pub(super) fn check_words(vm: &mut Vm) {
    let of_tables = vm.words_of_tables();
    let vm = &*vm;
    if vm.collector.is_mixed {
        return check_mixed(vm, &of_tables);
    }
    for word in of_tables {
        assert!(is_known(vm, word), "a table has the word {word:#x}");
    }
    for (word, words) in vm.heap.all_objects() {
        let size = unsafe { size_of_object(&vm.shapes, at(word)) };
        assert_eq!(size.next_multiple_of(2), words.len(), "the size of the object {word:#x} {words:x?}");
        check(vm, word, words, cells_of(&words[..size]));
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

/// All cells of an object without the filler at its end.
fn cells_of(words: &[u32]) -> &[Word] {
    match unsafe { std::mem::transmute::<u8, Kind>(words[0] as u8) } {
        Kind::Set | Kind::Frame | Kind::Overlay => &words[SLOTS..],
        Kind::Lambda | Kind::Pap => &words[1..],
        Kind::List if owner_of(words).is_none() => &words[items_in_list(words[0] >> 8, words[1])],
        Kind::List | Kind::Str => owner_of(words).map_or(&[], std::slice::from_ref),
        Kind::Buffer => &words[unsafe { items_in_buffer(words.as_ptr().cast_mut()) }],
        _ => &[],
    }
}

fn owner_of(words: &[u32]) -> Option<&Word> {
    // SAFETY: the place is one of these words.
    unsafe { owner_of_view(words.as_ptr().cast_mut()).map(|place| &*place) }
}

/// The same after an evaluation with several threads. A thread notes only its own objects, so this goes from one object to the
/// next, and it checks only the area of a thunk.
fn check_mixed(vm: &Vm, of_tables: &[Word]) {
    let ends = vm.heap.end_words();
    let mut starts = vec![false; (ends.objects - FIRST_OBJECT) as usize];
    let objects = |look: &mut dyn FnMut(Word, &[u32])| {
        let mut word = FIRST_OBJECT;
        while word < ends.objects {
            let size = unsafe { size_of_object(&vm.shapes, at(word)) };
            look(word, unsafe { std::slice::from_raw_parts(at(word), size) });
            word += size.div_ceil(2) as u32;
        }
        assert_eq!(word, ends.objects, "the end of the last object");
    };
    objects(&mut |word, _| starts[(word - FIRST_OBJECT) as usize] = true);
    let is_known = |cell: Word| {
        if is_obj(cell) {
            cell < FIRST_OBJECT || cell < ends.objects && starts[(cell - FIRST_OBJECT) as usize]
        } else {
            !is_thunk(cell) || cell < ends.thunks
        }
    };
    objects(&mut |word, words| {
        for &cell in cells_of(words) {
            assert!(is_known(cell), "{word:#x} {words:x?} has the word {cell:#x}");
        }
    });
    for &word in of_tables {
        assert!(is_known(word), "a table has the word {word:#x}");
    }
}

fn check(vm: &Vm, word: Word, words: &[u32], cells: &[Word]) {
    for &cell in cells {
        assert!(is_known(vm, cell), "{word:#x} {words:x?} has the word {cell:#x}");
    }
}

fn is_known(vm: &Vm, word: Word) -> bool {
    if is_obj(word) {
        word < FIRST_OBJECT || vm.heap.is_object(word)
    } else {
        !is_thunk(word) || word < FIRST_THUNK + NO_THUNKS || vm.heap.is_known_thunk(word)
    }
}
