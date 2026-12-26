//! What code can still read: the slots that a body reads of the frames around it, and what a body has on the operand stack and in
//! its own frames when it goes on at some address.

use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::code::{Arg, Code, MAX_FRAME, OPERATIONS, Operand, desc, length_of, op};
use crate::r#gen::slot_of_name;
use crate::maps::HashMap;
use crate::par;
use crate::sys::Lasting;
use crate::word::*;

/// Which slots the code of each body reads. Several threads can look at the same time.
pub(super) struct Uses {
    /// By body: a part of `groups`, the end in the high half. 0 if nobody looked yet.
    ranges: Lasting<[u32; 2]>,
    groups: Lasting<Group>,
    slots: Lasting<u32>,
    /// The large parts of `slots`. Many late values have the same scope, so they have the same part.
    known: Mutex<HashMap<Vec<u32>, u32>>,
    /// By literal: a part of `groups`.
    literals: Mutex<HashMap<LitId, (u32, u32)>>,
    /// By scope: the slots of its names. Here `Group::depth` is the level.
    scopes: Mutex<HashMap<u32, Arc<Vec<Group>>>>,
    /// By address.
    open: Mutex<HashMap<u32, Arc<Open>>>,
}

pub(super) fn locked<T>(table: &Mutex<T>) -> MutexGuard<'_, T> {
    table.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The slots of one frame: how far it is from the frame of the closure, and a part of `Uses::slots`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct Group {
    pub depth: u16,
    len: u16,
    pub start: u32,
}

/// A group with so many slots is shared by all bodies that have it.
const MANY_SLOTS: u16 = 8;

impl Group {
    pub fn is_large(self) -> bool {
        self.len >= MANY_SLOTS
    }

}

/// What a body has when it goes on at an address.
pub(super) struct Open {
    pub body: BodyId,
    /// How many words lie on the operand stack.
    pub height: u32,
    /// The slots that have a value, in each frame that the body made. The first frame is the inner one.
    pub frames: Vec<Vec<u32>>,
}

/// What a search has found: slots with the depth of their frame, and the large groups of other bodies.
#[derive(Default)]
struct Found {
    slots: Vec<(u32, u32)>,
    groups: Vec<Group>,
}

impl Found {
    fn tidy(&mut self) {
        self.slots.sort_unstable();
        self.slots.dedup();
        self.groups.sort_unstable();
        self.groups.dedup();
    }

    /// A slot of the frame at `depth`, for an operation inside of `open` more frames.
    fn add(&mut self, slot: u32, depth: u32, open: u32) {
        if depth >= open {
            self.slots.push((depth - open, slot));
        }
    }
}

impl Uses {
    pub fn new(code: &Code) -> Uses {
        const WHAT: &str = "table of what the code reads";
        Uses {
            ranges: Lasting::new(0, code.bodies.cursor.room as usize, WHAT),
            groups: Lasting::new(1, 1 << 27, WHAT),
            slots: Lasting::new(2, 1 << 28, WHAT),
            known: Mutex::default(),
            literals: Mutex::default(),
            scopes: Mutex::default(),
            open: Mutex::default(),
        }
    }

    /// What a body reads, as a part of the groups.
    #[inline(always)]
    pub fn of(&self, code: &Code, b: BodyId) -> Range<u32> {
        let range = unsafe { par::read_both(self.ranges.place(b) as *const u32) };
        if range != 0 { range as u32..(range >> 32) as u32 } else { self.look(code, b) }
    }

    #[inline(always)]
    pub fn groups(&self, groups: Range<u32>) -> &[Group] {
        self.groups.part(groups.start, groups.end - groups.start)
    }

    #[inline(always)]
    pub fn slots(&self, group: Group) -> &[u32] {
        self.slots.part(group.start, group.len as u32)
    }

    #[inline(never)]
    fn look(&self, code: &Code, b: BodyId) -> Range<u32> {
        let body = code.body(b);
        let mut found = Found::default();
        let mut open = (body.arity != 0) as u32;
        if body.form != NONE {
            for &default in code.form(body.form).defaults.iter().filter(|&&default| default != NONE) {
                self.descriptor(code, default, open, &mut found);
            }
        }
        let mut jumps: Vec<(u32, u32)> = Vec::new();
        let mut pc = body.pc;
        loop {
            let word = code.word(pc);
            self.operation(code, pc, open, &mut found);
            match word & 0xFF {
                op::ENTER => open += 1,
                op::LEAVE => open -= 1,
                kind if OPERATIONS[kind as usize].arg == Arg::Jump => jumps.push((pc + 4 * (word >> 8), open)),
                _ => {}
            }
            pc += 4 * length_of(word);
            if Code::ends_run(word) {
                let Some(jump) = jumps.iter().find(|jump| jump.0 == pc) else { break };
                open = jump.1;
            }
        }
        // Another thread can have done the same.
        let (start, end) = self.keep(found);
        unsafe { par::publish_both(self.ranges.place(b) as *mut u32, start as u64 | (end as u64) << 32) };
        start..end
    }

    fn operation(&self, code: &Code, pc: u32, open: u32, found: &mut Found) {
        let (operation, a, operands) = code.decode(pc);
        match operation.arg {
            Arg::Slot => found.add(a, 0, open),
            Arg::Local => found.add(a & 0xFFFF, a >> 16, open),
            Arg::Literal => {
                let lit = code.lits.get(a);
                for i in 0..lit.n {
                    self.descriptor(code, code.descs.get(lit.desc + i), open, found);
                }
            }
            Arg::Late => {
                let late = code.lates.get(a);
                self.scope(code, late.scope, late.level, open, found);
            }
            // The message evaluates the text of the condition again.
            Arg::Assert => {
                let assert = code.asserts.get(a);
                self.scope(code, assert.scope, assert.level, open, found);
            }
            _ => {}
        }
        if code.word(pc) & 0xFF == op::WIDE {
            found.add(operands[0], operands[1], open);
        }
        for (i, &operand) in operands.iter().enumerate() {
            if operation.operands.get(i).copied().unwrap_or(Operand::Desc) == Operand::Desc {
                self.descriptor(code, operand, open, found);
            }
        }
    }

    fn descriptor(&self, code: &Code, descriptor: u32, open: u32, found: &mut Found) {
        match desc::read(descriptor) {
            desc::Desc::Local { slot, depth } => found.add(slot, depth, open),
            desc::Desc::WideLocal(i) => found.add(code.descs.get(i), code.descs.get(i + 1), open),
            desc::Desc::Constant(_) => {}
            desc::Desc::Thunk(b) | desc::Desc::Function(b) => {
                for &group in self.groups(self.of(code, b)) {
                    self.add_group(group, open, found);
                }
            }
        }
    }

    fn add_group(&self, group: Group, open: u32, found: &mut Found) {
        let depth = group.depth as u32;
        if depth < open {
            return;
        }
        if group.is_large() {
            found.groups.push(Group { depth: (depth - open) as u16, ..group });
        } else {
            found.slots.extend(self.slots(group).iter().map(|&slot| (depth - open, slot)));
        }
    }

    /// Code that is not made yet can read each name of its scope. `level` is the level of this code.
    fn scope(&self, code: &Code, mut number: u32, level: u32, open: u32, found: &mut Found) {
        while number != 0 {
            let scope = code.scopes.get(number);
            if scope.first == NONE {
                found.add(scope.end, level - scope.level, open);
            } else {
                let known = locked(&self.scopes).get(&number).cloned();
                let groups = known.unwrap_or_else(|| {
                    let names = (scope.first..scope.end).map(|i| code.scope_names.get(i).1);
                    let mut slots: Vec<(u32, u32)> = names.filter_map(slot_of_name).collect();
                    slots.sort_unstable();
                    slots.dedup();
                    let groups = Arc::new(self.groups_of(&slots));
                    locked(&self.scopes).insert(number, groups.clone());
                    groups
                });
                for &group in &*groups {
                    self.add_group(Group { depth: (level - group.depth as u32) as u16, ..group }, open, found);
                }
            }
            number = scope.parent;
        }
    }

    /// Makes the groups of slots that are sorted by their frame.
    fn groups_of(&self, slots: &[(u32, u32)]) -> Vec<Group> {
        let parts = slots.chunk_by(|a, b| a.0 == b.0).flat_map(|part| part.chunks(u16::MAX as usize));
        parts.map(|part| self.group_of(part[0].0, part.iter().map(|entry| entry.1).collect())).collect()
    }

    fn group_of(&self, depth: u32, slots: Vec<u32>) -> Group {
        let depth = u16::try_from(depth).expect("few frames in each other");
        let len = slots.len() as u16;
        let start = if len < MANY_SLOTS {
            self.slots.add(&slots)
        } else {
            *locked(&self.known).entry(slots).or_insert_with_key(|slots| self.slots.add(slots))
        };
        Group { depth, len, start }
    }

    fn keep(&self, mut found: Found) -> (u32, u32) {
        found.tidy();
        let mut groups = found.groups;
        groups.extend(self.groups_of(&found.slots));
        groups.sort_unstable();
        let first = self.groups.add(&groups);
        (first, first + groups.len() as u32)
    }

    /// What all cells of a large literal need of its frame.
    pub fn of_literal(&self, code: &Code, literal: LitId) -> Range<u32> {
        /// So many entries are tidied, because most of them are there many times.
        const FULL: usize = 1 << 16;
        if let Some(&(start, end)) = locked(&self.literals).get(&literal) {
            return start..end;
        }
        let (lit, mut found) = (code.lits.get(literal), Found::default());
        for i in 0..lit.n {
            self.descriptor(code, code.descs.get(lit.desc + i), 0, &mut found);
            if found.slots.len() > FULL || found.groups.len() > FULL {
                found.tidy();
            }
        }
        let range = self.keep(found);
        locked(&self.literals).insert(literal, range);
        range.0..range.1
    }

    /// What the body that has the operation at `pc` has before this operation.
    pub fn open_at(&self, code: &Code, pc: u32) -> Arc<Open> {
        locked(&self.open).entry(pc).or_insert_with(|| Arc::new(open_at(code, pc))).clone()
    }
}

/// The operand stack and the own frames of a body. The verifier knows that all ways to an operation agree about the heights.
#[derive(Clone)]
struct State {
    height: u32,
    /// For each slot: whether it has a value. The last frame is the inner one. There is none for the frame that the body gets,
    /// even if the body fills slots there: `Vm::run_part` makes such a body from a part of a function.
    frames: Vec<Vec<bool>>,
}

impl State {
    fn new(code: &Code, b: BodyId) -> State {
        let body = code.body(b);
        let mut frames = Vec::new();
        if body.arity != 0 {
            let filled = match body.form {
                NONE => body.arity as usize,
                form => 1 + code.form(form).names.len(),
            };
            let mut slots = vec![false; (body.header >> 8) as usize];
            slots[..filled].fill(true);
            frames.push(slots);
        }
        State { height: 0, frames }
    }

    /// The state for all ways that lead to an operation.
    fn join(&mut self, other: State) {
        for (slots, others) in self.frames.iter_mut().zip(other.frames) {
            slots.iter_mut().zip(others).for_each(|(slot, other)| *slot &= other);
        }
    }

    fn step(&mut self, code: &Code, pc: u32) {
        let word = code.word(pc);
        let (operation, a) = (&OPERATIONS[(word & 0xFF) as usize], word >> 8);
        self.height = self.height - operation.takes_of(word) + operation.adds as u32;
        match word & 0xFF {
            op::ENTER => self.frames.push(vec![false; (a & MAX_FRAME) as usize]),
            op::LEAVE => {
                self.frames.pop();
            }
            op::SETS => {
                let first = code.word(pc + 4) as usize;
                if let Some(slots) = self.frames.last_mut() {
                    slots[first..first + a as usize].fill(true);
                }
            }
            _ => {}
        }
    }
}

fn open_at(code: &Code, wanted: u32) -> Open {
    let body = code.body_of(wanted).expect("the code of a body");
    let mut pc = code.body(body).pc;
    let mut state = Some(State::new(code, body));
    let mut jumps: Vec<(u32, State)> = Vec::new();
    loop {
        for (_, other) in jumps.extract_if(.., |jump| jump.0 == pc) {
            match &mut state {
                Some(state) => state.join(other),
                None => state = Some(other),
            }
        }
        let now = state.as_mut().expect("code that something reaches");
        if pc == wanted {
            let filled = |slots: &Vec<bool>| (0..slots.len() as u32).filter(|&i| slots[i as usize]).collect();
            return Open { body, height: now.height, frames: now.frames.iter().rev().map(filled).collect() };
        }
        now.step(code, pc);
        let word = code.word(pc);
        if OPERATIONS[(word & 0xFF) as usize].arg == Arg::Jump {
            jumps.push((pc + 4 * (word >> 8), now.clone()));
        }
        pc += 4 * length_of(word);
        if Code::ends_run(word) {
            state = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::vm;

    #[test]
    fn a_slot_with_a_large_number_counts() {
        let (_lock, mut vm) = vm();
        let names: String = (0..70_000).map(|i| format!("a{i} = {i};")).collect();
        let cell = vm.eval_text(format!("(let {names} in x: a69999 + x) 1").as_bytes(), b"/");
        vm.forced(cell).expect("a number");
        let code = &vm.code;
        let uses = Uses::new(code);
        let wide = (0..code.bodies.len() as u32).filter(|&b| code.word(code.body(b).pc) & 0xFF == op::WIDE);
        let wide: Vec<_> = wide.map(|b| (b, code.word(code.body(b).pc + 4))).collect();
        assert!(!wide.is_empty());
        for (b, slot) in wide {
            assert!(uses.groups(uses.of(code, b)).iter().any(|&group| uses.slots(group).contains(&slot)), "{slot}");
        }
    }
}
