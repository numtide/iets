//! Checks new code. A debug build does this for each unit.
//!
//! - Jumps stay inside of the body, and the operand stack has the same height on all ways to an operation.
//! - A slot is filled once, and before somebody reads it. A thunk or a function runs later than the operation that makes it.
//!   So for its body, the slots around it are those that are filled after this operation, or after the last of some `SETS`.
//! - The numbers of descriptors, sets, constants and the like exist, and a set has a cell for each name.

use std::collections::HashSet;

use crate::code::desc::Desc;
use crate::code::*;
use crate::r#gen::slot_of_name;
use crate::set::SMALL_LITERAL;
use crate::shape::Shapes;
use crate::word::*;

type Check = Result<(), String>;

/// For each slot of a frame: whether it is filled.
type Slots = Vec<bool>;

/// A frame around a body, and the frames around that one.
#[derive(Clone, Copy)]
struct Outer<'o> {
    slots: &'o Slots,
    next: Option<&'o Outer<'o>>,
}

#[derive(Clone)]
struct State {
    height: u32,
    /// The open frames that this body made. The frame of the function is the first.
    frames: Vec<(Slots, bool)>,
}

struct Unit<'c> {
    code: &'c Code,
    ends: Ends,
    /// The body that runs first, and the address of its code. The body of a late value does not have it yet.
    root: BodyId,
    start: u32,
    shapes: &'c Shapes,
    /// How many frames are around the unit. Nobody knows their slots here, but all of them are filled.
    around: u32,
    seen: HashSet<BodyId>,
    seen_scopes: HashSet<u32>,
    /// The body with the error.
    failed: Option<BodyId>,
}

struct Verifier<'v, 'c> {
    unit: &'v mut Unit<'c>,
    code: &'c Code,
    body: BodyId,
    start: u32,
    outer: Option<&'v Outer<'v>>,
    outer_count: u32,
    /// What is known at the target of a jump, by address.
    waiting: Vec<(u32, State)>,
    state: State,
    /// The bodies that the operation makes a thunk or a function of.
    made: Vec<BodyId>,
}

impl Code {
    /// Checks all bodies of a unit. `made` is the body of a file, or the address of the code of a late value, as from
    /// `compile_unit`. An error comes with its body.
    pub(crate) fn verify_unit(&self, number: u32, made: u32, shapes: &Shapes) -> Result<(), (BodyId, String)> {
        let late = self.units.get(number).of.late;
        let (root, start, around) = if late == NONE {
            (made, self.body(made).pc, 0)
        } else {
            let Late { body, level, .. } = self.lates.get(late);
            (body, made, level)
        };
        let (seen, seen_scopes) = (HashSet::new(), HashSet::new());
        let ends = self.all_ends();
        let mut unit = Unit { code: self, ends, root, start, shapes, around, seen, seen_scopes, failed: None };
        unit.body(root, None, 0).map_err(|error| (unit.failed.unwrap_or(root), error))?;
        match self.bodies_of(number).find(|body| !unit.seen.contains(body)) {
            Some(unused) => Err((unused, "nothing uses this body".into())),
            None => Ok(()),
        }
    }
}

impl<'c> Unit<'c> {
    fn body(&mut self, b: BodyId, outer: Option<&Outer>, outer_count: u32) -> Check {
        if !self.seen.insert(b) {
            return Err(format!("two places use body {b}"));
        }
        let (code, body) = (self.code, self.code.body(b));
        let mut frames = Vec::new();
        let filled = match body.form {
            NONE => body.arity as usize,
            form => 1 + code.form(form).names.len(),
        };
        if body.arity != 0 {
            let mut slots = vec![false; (body.header >> 8) as usize];
            slots[..filled].fill(true);
            frames.push((slots, body.in_heap != 0));
        }
        let state = State { height: 0, frames };
        let start = if b == self.root { self.start } else { body.pc };
        let mut verifier = Verifier {
            unit: self,
            code,
            body: b,
            start,
            outer,
            outer_count,
            waiting: Vec::new(),
            state,
            made: Vec::new(),
        };
        let result = verifier.defaults(body.form).and_then(|()| verifier.run());
        if result.is_err() {
            self.failed.get_or_insert(b);
        }
        result
    }
}

impl Verifier<'_, '_> {
    fn run(&mut self) -> Check {
        let mut pc = self.start;
        loop {
            let word = self.code.word(pc);
            if (word & 0xFF) as usize >= OPERATIONS.len() {
                return Err(format!("unknown operation {word:#x}"));
            }
            let place = (pc - self.start) / 4;
            self.step(pc).map_err(|error| format!("word {place}: {error}"))?;
            pc += 4 * (1 + self.code.decode(pc).2.len() as u32);
            // `SETS` forces nothing. So a thunk for `inherit (e)` can read slots that the next `SETS` fills.
            let goes_on = word & 0xFF == op::SETS && self.code.word(pc) & 0xFF == op::SETS;
            if !goes_on {
                self.inner_bodies()?;
            }
            if !self.arrive(pc, Code::ends_run(word)).map_err(|error| format!("after word {place}: {error}"))? {
                return Ok(());
            }
        }
    }

    /// Joins the states of all ways that lead to `pc`. False if there is none, so the body has ended.
    fn arrive(&mut self, pc: u32, ended: bool) -> Result<bool, String> {
        if ended && !self.waiting.iter().any(|(target, _)| *target == pc) {
            return if self.waiting.is_empty() { Ok(false) } else { Err("code that nothing reaches".into()) };
        }
        let mut joined = if ended { None } else { Some(self.state.clone()) };
        for (_, state) in self.waiting.extract_if(.., |(target, _)| *target == pc) {
            joined = Some(match joined {
                None => state,
                Some(other) => join(other, state)?,
            });
        }
        self.state = joined.expect("a state");
        Ok(true)
    }

    fn step(&mut self, pc: u32) -> Check {
        let (operation, a, operands) = self.code.decode(pc);
        let takes = operation.takes_of(self.code.word(pc));
        let word = self.code.word(pc) & 0xFF;
        self.state.height = self.state.height.checked_sub(takes).ok_or("the operand stack is empty")?;
        self.state.height += operation.adds as u32;
        self.arg(pc, operation.arg, a)?;
        let next = || self.code.word(pc + 4 * (1 + operands.len() as u32)) & 0xFF;
        match word {
            op::RET if self.state.height != 0 => return Err("words stay on the operand stack".into()),
            op::SETS => return self.fill(operands[0], &operands[1..]),
            op::ENTER => self.state.frames.push((vec![false; (a & MAX_FRAME) as usize], a > MAX_FRAME)),
            op::LEAVE => {
                let (_, in_heap) = self.state.frames.pop().ok_or("no frame to leave")?;
                ensure(in_heap, "leaves a frame on the operand stack")?;
            }
            op::UPDL | op::LUPD => {
                ensure(
                    (1..=SMALL_LITERAL).contains(&self.code.lits.get(a).n),
                    "an update with a wrong number of names",
                )?;
            }
            op::WIDE => self.read(operands[0], operands[1])?,
            op::LSEL => ensure(matches!(next(), op::SEL | op::SELOR), "LSEL before another operation")?,
            op::SELC | op::SELDC | op::SELCOR | op::SELDCOR => ensure(next() == op::PUSH, "a cell in acc")?,
            op::LATE => ensure(pc == self.start, "LATE inside of a body")?,
            op::CALL => ensure(a != 0, "a call without arguments")?,
            op::WVAR => ensure(a != 0 && operands[1..].iter().all(is_local), "WVAR without places")?,
            _ => {}
        }
        for (i, &operand) in operands.iter().enumerate() {
            match operation.operands.get(i).copied().unwrap_or(Operand::Desc) {
                Operand::Desc => self.descriptor(operand)?,
                Operand::Cache => ensure(operand < self.unit.ends[table::CACHES], "no such cache")?,
                Operand::Length => self.operands(pc, operand)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn arg(&mut self, pc: u32, arg: Arg, a: u32) -> Check {
        match arg {
            Arg::Slot => self.read(a, 0),
            Arg::Local => self.read(a & 0xFFFF, a >> 16),
            Arg::Jump => {
                ensure(a != 0, "a jump without a distance")?;
                self.waiting.push((pc + 4 * a, self.state.clone()));
                Ok(())
            }
            Arg::Literal => {
                if self.code.word(pc) & 0xFF == op::OVERRIDE {
                    ensure(self.descriptors_of(a).iter().all(is_local), "OVERRIDE of something that is no slot")?;
                }
                self.literal(a)
            }
            Arg::Late => self.late(a),
            Arg::Assert => ensure(a < self.unit.ends[table::ASSERTS], "no such assert"),
            Arg::Length => self.operands(pc, a),
            _ => Ok(()),
        }
    }

    fn operands(&self, pc: u32, length: u32) -> Check {
        ensure(length != 0 && length <= (pc - self.start) / 4, "operands of a wrong length")
    }

    /// `SETS` fills one slot after the other, so a later descriptor can read an earlier slot.
    fn fill(&mut self, first: u32, descs: &[u32]) -> Check {
        for (slot, &descriptor) in (first as usize..).zip(descs) {
            self.descriptor(descriptor)?;
            let (frame, _) = self.state.frames.last_mut().ok_or("no frame to fill")?;
            let filled = frame.get_mut(slot).ok_or("no such slot")?;
            ensure(!std::mem::replace(filled, true), "a slot is filled twice")?;
        }
        Ok(())
    }

    /// `bind_defaults` fills the names of a set pattern one after the other.
    fn defaults(&mut self, form: u32) -> Check {
        if form == NONE {
            return Ok(());
        }
        let form = self.code.form(form);
        ensure(form.names.len() == form.defaults.len(), "a name without a place for its default")?;
        ensure(form.names.is_sorted_by(|a, b| a < b), "names that are not sorted")?;
        let all = self.state.frames[0].0.clone();
        for (i, &default) in form.defaults.iter().enumerate().filter(|(_, default)| **default != NONE) {
            self.state.frames[0].0[1 + i..].fill(false);
            self.descriptor(default)?;
            self.state.frames[0].0.clone_from(&all);
        }
        self.inner_bodies()
    }

    fn read(&self, slot: u32, depth: u32) -> Check {
        let mut depth = depth as usize;
        let own = &self.state.frames;
        let slots = if depth < own.len() {
            &own[own.len() - 1 - depth].0
        } else {
            depth -= own.len();
            let mut next = self.outer;
            while depth > 0
                && let Some(outer) = next
            {
                next = outer.next;
                depth -= 1;
            }
            match next {
                Some(outer) => outer.slots,
                None => return ensure((depth as u32) < self.unit.around, "no such frame"),
            }
        };
        match slots.get(slot as usize) {
            Some(true) => Ok(()),
            Some(false) => Err(format!("slot {slot} is read before it is filled")),
            None => Err(format!("no slot {slot}")),
        }
    }

    fn descriptor(&mut self, descriptor: u32) -> Check {
        let code = self.code;
        let made = desc::read(descriptor);
        match made {
            Desc::Local { slot, depth } => self.read(slot, depth),
            Desc::WideLocal(index) if descriptor & 0xFF == desc::WIDE_LOCAL => {
                self.read(code.descs.get(index), code.descs.get(index + 1))
            }
            Desc::WideLocal(_) => Err(format!("bad descriptor {descriptor:#x}")),
            Desc::Constant(index) => ensure(index < self.unit.ends[table::CONSTS], "no such constant"),
            Desc::Thunk(body) | Desc::Function(body) => {
                ensure(body < self.unit.ends[table::BODIES], "no such body")?;
                let is_function = matches!(made, Desc::Function(_));
                ensure((code.body(body).arity != 0) == is_function, "a body of the other kind")?;
                self.made.push(body);
                Ok(())
            }
        }
    }

    fn descriptors_of(&self, literal: LitId) -> Vec<u32> {
        let lit = self.code.lits.get(literal);
        (0..lit.n).map(|i| self.code.descs.get(lit.desc + i)).collect()
    }

    fn literal(&mut self, literal: LitId) -> Check {
        ensure(literal < self.unit.ends[table::LITS], "no such set")?;
        let lit = self.code.lits.get(literal);
        ensure(lit.n == self.unit.shapes.size(lit.shape), "a set with another number of names")?;
        self.descriptors_of(literal).into_iter().try_for_each(|descriptor| self.descriptor(descriptor))
    }

    /// The level of the frame that has depth 0.
    fn level(&self) -> u32 {
        self.unit.around + self.outer_count + self.state.frames.len() as u32
    }

    fn late(&mut self, number: u32) -> Check {
        ensure(number < self.unit.ends[table::LATES], "no such late value")?;
        let late = self.code.lates.get(number);
        ensure(late.body == self.body, "the late value of another body")?;
        ensure(late.level == self.level(), "a late value with another level")?;
        ensure(late.start < late.end, "an empty late value")?;
        self.scope(late.scope)
    }

    /// All names that the late value can use must have a filled slot.
    fn scope(&mut self, mut number: u32) -> Check {
        while number != 0 && self.unit.seen_scopes.insert(number) {
            let Scope { parent, level, first, end, .. } = self.code.scopes.get(number);
            ensure(level <= self.level(), "a scope of a deeper level")?;
            let depth = |level: u32| self.level() - level;
            if first == NONE {
                self.read(end, depth(level))?;
            } else {
                for (level, slot) in (first..end).filter_map(|i| slot_of_name(self.code.scope_names.get(i).1)) {
                    self.read(slot, depth(level))?;
                }
            }
            number = parent;
        }
        Ok(())
    }

    /// Checks the bodies that the last operation made.
    fn inner_bodies(&mut self) -> Check {
        for body in std::mem::take(&mut self.made) {
            let count = self.outer_count + self.state.frames.len() as u32;
            let unit = &mut *self.unit;
            with_frames(&self.state.frames, self.outer, &mut |outer| unit.body(body, outer, count))?;
        }
        Ok(())
    }
}

fn with_frames(frames: &[(Slots, bool)], next: Option<&Outer>, run: &mut dyn FnMut(Option<&Outer>) -> Check) -> Check {
    match frames.split_first() {
        None => run(next),
        Some(((slots, _), rest)) => with_frames(rest, Some(&Outer { slots, next }), run),
    }
}

fn ensure(holds: bool, error: &str) -> Check {
    if holds { Ok(()) } else { Err(error.to_string()) }
}

fn is_local(descriptor: &u32) -> bool {
    matches!(desc::read(*descriptor), Desc::Local { .. } | Desc::WideLocal(_))
}

fn join(mut a: State, b: State) -> Result<State, String> {
    if a.height != b.height || a.frames.len() != b.frames.len() {
        return Err("two ways with different stacks".into());
    }
    for ((left, _), (right, _)) in a.frames.iter_mut().zip(b.frames) {
        for (slot, other) in left.iter_mut().zip(right) {
            *slot &= other;
        }
    }
    Ok(a)
}

#[cfg(test)]
mod tests {
    use crate::code::{Code, op, operation};
    use crate::testing::vm;

    /// Compiles `text`, changes the first operation `from` to the result of `change`, and verifies the last unit.
    fn changed(text: &str, from: u32, change: impl Fn(&mut [u32])) -> String {
        let (_lock, mut vm) = vm();
        vm.options.late = false;
        vm.eval_text(text.as_bytes(), b"/");
        let number = vm.code.units.len() - 1;
        let bodies: Vec<_> = vm.code.bodies_of(number).collect();
        let root = *bodies.last().expect("a body");
        assert_eq!(vm.code.verify_unit(number, root, &vm.shapes), Ok(()), "{text}");
        let pc = bodies.iter().find_map(|&body| find(&vm.code, body, from)).expect("the operation");
        let length = 1 + vm.code.decode(pc).2.len() as u32;
        let mut words: Vec<u32> = (0..length).map(|i| vm.code.word(pc + 4 * i)).collect();
        change(&mut words);
        for (pc, &word) in (pc..).step_by(4).zip(&words) {
            vm.code.change_word(pc, word);
        }
        vm.code.verify_unit(number, root, &vm.shapes).expect_err(text).1
    }

    fn find(code: &Code, body: u32, wanted: u32) -> Option<u32> {
        let mut pc = code.body(body).pc;
        while code.word(pc) & 0xFF != wanted {
            if code.word(pc) & 0xFF == op::RET {
                return None;
            }
            pc += 4 * (1 + code.decode(pc).2.len() as u32);
        }
        Some(pc)
    }

    #[test]
    fn finds_wrong_code() {
        let cases: [(&str, u32, &dyn Fn(&mut [u32]), &str); 6] = [
            ("x: x", op::LOC, &|words| words[0] = operation(op::LOC, 7), "slot"),
            ("x: x - 1", op::PUSH, &|words| words[0] = operation(op::LOC, 0), "stack"),
            ("x: x + 1", op::LOC, &|words| words[0] = operation(op::PUSH, 0), "stack"),
            ("x: if x then 1 else 2", op::JF, &|words| words[0] = operation(op::JF, 2), "nothing reaches"),
            ("x: [ (x x) (x 1) ]", op::LIST, &|words| words[1] = words[2], "two places"),
            ("x: { a = x 1; b = 2; }", op::SET, &|words| words[0] = operation(op::SET, 0xFFFFFF), "set"),
        ];
        for (text, from, change, expected) in cases {
            let error = changed(text, from, change);
            assert!(error.contains(expected), "{text}: {error}");
        }
    }
}
