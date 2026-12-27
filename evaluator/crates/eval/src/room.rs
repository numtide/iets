//! Which thread writes where in the tables of `code.rs`.
//!
//! One thread alone fills the tables from the start to the end. With several threads, each one has a block: a part of each
//! table that only it fills. So a thread needs no lock while it makes code. A unit lies in one block. If a unit does not fit,
//! it is made again, and this time it gets all that is left in the tables. No other thread can take a block then.
//!
//! The blocks have the same order in each table, and the units of a block, too. So a search for the unit that has an entry
//! looks for the block first.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::code::{Code, Ends, Unit, UnitText, table};
use crate::par::Guard;
use crate::sys::{Cursor, TABLE_COUNT};
use crate::table::NumberMap;
use crate::vm::Vm;
use crate::word::*;

/// The entries of a block in each table. In all code of nixpkgs, a body has 5 words, 1.5 descriptors, and less than half of an
/// entry in each other table. So the bodies fill a block first. What stays empty of them is lost, and `par::MAX_BODIES` is a limit.
const BLOCK: Ends = {
    let mut block = [1 << 9; TABLE_COUNT];
    block[table::BODIES] = 1 << 11;
    block[table::WORDS] = 1 << 14;
    block[table::DESCS] = 1 << 13;
    block[table::CACHES] = 1 << 11;
    block[table::SCOPE_NAMES] = 1 << 11;
    block[table::LATES] = 1 << 11;
    block[table::UNITS] = 1 << 11;
    block[table::LITS] = 1 << 10;
    block[table::CONSTS] = 1 << 10;
    block[table::OBJECTS] = 1 << 12;
    block
};

/// A thread takes a new block if less than this part of the old one is left in a table.
const LEAST_LEFT: u32 = 8;

struct Block {
    /// Its first entry in each table.
    start: Ends,
    /// The end of its units that are complete.
    units: Arc<AtomicU32>,
}

/// The blocks of all threads, in the order of their entries.
pub struct Blocks {
    all: Vec<Block>,
    /// The end of the last one.
    end: Ends,
    /// How many of the operators that `depth.rs` counts lie in each other in all code, at most.
    most_operators: AtomicU32,
    /// The last name of each function that is the value of a dynamic name, by the body of its thunk.
    pub(crate) later_names: NumberMap,
}

impl Blocks {
    /// One block, for one thread that has all tables.
    pub fn new(units: &Arc<AtomicU32>) -> Blocks {
        let first = Block { start: [0; TABLE_COUNT], units: Arc::clone(units) };
        let later_names = NumberMap::new(1 << 8);
        Blocks { all: vec![first], end: [0; TABLE_COUNT], most_operators: AtomicU32::new(0), later_names }
    }
}

/// The block that a thread has while a unit gets the rest of the tables.
struct Kept {
    cursors: [Cursor; TABLE_COUNT],
    units: Arc<AtomicU32>,
    _lock: Guard,
}

impl Code {
    /// The handle of a helper thread. It takes a block when it makes code.
    pub(crate) fn again(&self, helper: u32) -> Code {
        let mut code = Code::with(self.blocks.again(helper), Arc::default());
        code.cursors().into_iter().for_each(|cursor| cursor.end = 0);
        code.is_alone = false;
        code
    }

    /// Leaves the rest of the tables to all threads. This is for the main thread, before the first helper starts.
    pub(crate) fn share(&mut self) {
        if self.is_alone {
            let _lock = self.blocks.lock();
            self.blocks.end = self.ends();
            self.cursors().into_iter().for_each(|cursor| cursor.end = cursor.next);
            self.is_alone = false;
        }
    }

    /// The entries of all threads, with the places in their blocks that are not in use.
    pub fn all_ends(&self) -> Ends {
        if self.is_alone {
            return self.ends();
        }
        let _lock = self.blocks.lock();
        self.blocks.end
    }

    /// Takes a new block, if little is left of the old one.
    fn make_room(&mut self) {
        let is_low = |(cursor, size): (&mut Cursor, u32)| cursor.end - cursor.next < size / LEAST_LEFT;
        if !self.is_alone && self.cursors().into_iter().zip(BLOCK).any(is_low) {
            self.take_block();
        }
    }

    fn take_block(&mut self) {
        let _lock = self.blocks.lock();
        self.start_block();
        for (cursor, size) in self.cursors().into_iter().zip(BLOCK) {
            cursor.end = cursor.room.min(cursor.next + size);
        }
        self.blocks.end = self.cursors().map(|cursor| cursor.end);
    }

    /// Starts a block with all that is left. The caller has the lock.
    fn start_block(&mut self) {
        let start = self.blocks.end;
        self.units_end = Arc::new(AtomicU32::new(start[table::UNITS]));
        let units = Arc::clone(&self.units_end);
        self.blocks.all.push(Block { start, units });
        for (cursor, first) in self.cursors().into_iter().zip(start) {
            (cursor.next, cursor.end) = (first, cursor.room);
        }
    }

    fn take_rest(&mut self) -> Kept {
        let lock = self.blocks.lock();
        let kept =
            Kept { cursors: self.cursors().map(|cursor| *cursor), units: Arc::clone(&self.units_end), _lock: lock };
        self.start_block();
        kept
    }

    fn give_rest_back(&mut self, kept: Kept) {
        self.blocks.end = self.ends();
        self.cursors().into_iter().zip(kept.cursors).for_each(|(cursor, before)| *cursor = before);
        self.units_end = kept.units;
    }

    /// Whether something did not fit into the block, so nobody may use what was made since then.
    pub(crate) fn is_over(&mut self) -> bool {
        // One thread alone has the whole tables, and a full table ends the program.
        !self.is_alone && self.cursors().into_iter().any(|cursor| cursor.is_over)
    }

    /// Drops everything that was made after `ends`. Nobody may have used it.
    pub(crate) fn roll_back(&mut self, ends: &Ends) {
        for (cursor, &end) in self.cursors().into_iter().zip(ends) {
            (cursor.next, cursor.is_over) = (end, false);
        }
    }

    /// As `roll_back`, but the constants and their objects stay, because `GenState::consts` can have their numbers.
    pub(crate) fn drop_unit(&mut self, ends: &Ends) {
        let mut ends = *ends;
        ends[table::CONSTS] = self.consts.len();
        ends[table::OBJECTS] = self.objects.len();
        self.roll_back(&ends);
    }

    /// Makes a unit of all that was made since `first`. The result is its number.
    pub(crate) fn end_unit(&mut self, of: UnitText, calls_for_names: bool, operators: u32, first: &Ends) -> u32 {
        let number = self.units.push(Unit {
            pc: Code::address(first[table::WORDS]),
            body: first[table::BODIES],
            lit: first[table::LITS],
            late: first[table::LATES],
            name: first[table::NAMES],
            scope: first[table::SCOPES],
            pc_end: self.end(),
            lit_end: self.lits.len(),
            body_end: self.bodies.len(),
            late_end: self.lates.len(),
            name_end: self.names.len(),
            scope_end: self.scopes.len(),
            of,
            is_loaded: false,
            calls_for_names,
            operators,
        });
        self.units_end.store(self.units.len(), Ordering::Release);
        number
    }

    /// Lets all threads find these units, whose entries this thread has made since the last unit.
    pub(crate) fn end_units(&mut self, units: &[Unit]) {
        self.units.extend(units);
        self.units_end.store(self.units.len(), Ordering::Release);
    }

    /// The numbers of all units that are complete.
    pub(crate) fn all_units(&self) -> Vec<u32> {
        let _lock = self.blocks.lock();
        let of_block = |block: &Block| block.start[table::UNITS]..block.units.load(Ordering::Acquire);
        self.blocks.all.iter().flat_map(of_block).collect()
    }

    /// The unit with an entry of a table, which `start` gives for the start of a unit.
    fn unit_with(&self, table: usize, entry: u32, start: impl Fn(&Unit) -> u32) -> Option<u32> {
        let units = {
            let _lock = self.blocks.lock();
            let after = self.blocks.all.partition_point(|block| block.start[table] <= entry);
            let block = &self.blocks.all[after.checked_sub(1)?];
            let first = block.start[table::UNITS];
            (first, block.units.load(Ordering::Acquire) - first)
        };
        let before = self.units.part(units.0, units.1).partition_point(|unit| start(unit) <= entry) as u32;
        before.checked_sub(1).map(|last| units.0 + last)
    }

    pub(crate) fn note_operators(&self, count: u32) {
        let most = &self.blocks.most_operators;
        if count > most.load(Ordering::Relaxed) {
            most.fetch_max(count, Ordering::Relaxed);
        }
    }

    pub(crate) fn most_operators(&self) -> u32 {
        self.blocks.most_operators.load(Ordering::Relaxed)
    }

    /// How many late values have a unit of code of their own.
    pub fn late_values_made(&self) -> usize {
        let _lock = self.blocks.lock();
        let units = self.blocks.all.iter().flat_map(|block| {
            let first = block.start[table::UNITS];
            self.units.part(first, block.units.load(Ordering::Acquire) - first)
        });
        units.filter(|unit| unit.of.late != NONE).count()
    }

    /// The number of the unit that a code address belongs to.
    pub fn unit_of(&self, pc: u32) -> Option<u32> {
        let number = Code::number_of_word(pc)?;
        self.unit_with(table::WORDS, number, |unit| Code::number_of_word(unit.pc).unwrap_or(0))
    }

    pub(crate) fn unit_of_body(&self, b: BodyId) -> Option<u32> {
        self.unit_with(table::BODIES, b, |unit| unit.body)
    }

    pub(crate) fn unit_of_literal(&self, literal: LitId) -> Option<u32> {
        self.unit_with(table::LITS, literal, |unit| unit.lit)
    }
}

impl Vm {
    /// Runs `make`, which adds the code of one unit to the tables. Its second argument has the ends of the tables before that.
    /// It runs a second time if the unit does not fit into the block of this thread.
    pub(crate) fn in_block<T>(&mut self, mut make: impl FnMut(&mut Vm, &Ends) -> T) -> T {
        self.code.make_room();
        let first = self.code.ends();
        let made = make(self, &first);
        if !self.code.is_over() {
            return made;
        }
        self.code.drop_unit(&first);
        let kept = self.code.take_rest();
        let first = self.code.ends();
        let made = make(self, &first);
        self.code.give_rest_back(kept);
        made
    }

    /// As `in_block`, for a known number of entries. So `make` runs one time, and it can make some units.
    pub(crate) fn in_block_for<T>(&mut self, needs: &Ends, make: impl FnOnce(&mut Vm, &Ends) -> T) -> T {
        self.code.make_room();
        let fits = |(cursor, &needed): (&mut Cursor, &u32)| cursor.end - cursor.next >= needed;
        let mut has_room = self.code.cursors().into_iter().zip(needs).all(fits);
        if !has_room && !self.code.is_alone && needs.iter().zip(BLOCK).all(|(&needed, size)| needed <= size) {
            self.code.take_block();
            has_room = self.code.cursors().into_iter().zip(needs).all(fits);
        }
        let kept = (!has_room && !self.code.is_alone).then(|| self.code.take_rest());
        let first = self.code.ends();
        let made = make(self, &first);
        if let Some(kept) = kept {
            self.code.give_rest_back(kept);
        }
        made
    }

    /// As `in_block`, for a body that comes from no file.
    pub(crate) fn add_body(&mut self, add: impl Fn(&mut Code) -> BodyId) -> BodyId {
        self.in_block(|vm, first| {
            let body = add(&mut vm.code);
            vm.code.end_unit(UnitText { file: NONE, late: NONE, scope: 0, leaves_out: false }, false, 0, first);
            body
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::vm;

    /// The bodies of all blocks. Each one is found by its number and by its address.
    fn bodies(vm: &Vm) -> Vec<BodyId> {
        let code = &vm.code;
        let units =
            code.blocks.all.iter().flat_map(|block| block.start[table::UNITS]..block.units.load(Ordering::Acquire));
        let mut found = Vec::new();
        for unit in units {
            let Unit { body, body_end, .. } = code.units.get(unit);
            for b in body..body_end {
                assert_eq!(code.unit_of_body(b), Some(unit));
                assert_eq!(code.body_of(code.body(b).pc), Some(b));
                found.push(b);
            }
        }
        found
    }

    #[test]
    fn a_unit_that_does_not_fit_gets_the_rest() {
        let (_lock, mut vm) = vm();
        let small = b"[ (a: a) (b: b) ]";
        let large = format!("[ {} ]", "(a: b: [ a b (a + b) ]) ".repeat(BLOCK[table::BODIES] as usize));
        let first = vm.code.bodies.len();
        vm.eval_text(small, b"/");
        vm.code.share();
        for text in [small, large.as_bytes(), small, large.as_bytes(), small] {
            assert_ne!(vm.eval_text(text, b"/"), ERR);
        }
        let bodies = bodies(&vm);
        assert!(bodies.windows(2).all(|two| two[0] < two[1]));
        let functions: Vec<BodyId> = bodies.into_iter().filter(|&b| b >= first && vm.code.body(b).arity > 0).collect();
        assert_eq!(functions.len(), 4 * 2 + 2 * BLOCK[table::BODIES] as usize);
        let has_new_block = |vm: &mut Vm, b: BodyId| {
            let before = vm.code.blocks.all.len();
            assert!(vm.body_source(b).is_some(), "body {b}");
            vm.code.blocks.all.len() > before
        };
        // The second compile of a large text needs a block, too.
        assert!(!has_new_block(&mut vm, functions[0]));
        assert!(!has_new_block(&mut vm, functions[7]));
        assert!(has_new_block(&mut vm, functions[8]));
    }
}
