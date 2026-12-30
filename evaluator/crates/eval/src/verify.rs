//! Checks code before it runs. A debug build does this for each unit, and all builds for code from another process: see `image.rs`.
//!
//! - Jumps stay inside of the body, and the operand stack has the same height on all ways to an operation.
//! - A slot is filled once, and before somebody reads it. A thunk or a function runs later than the operation that makes it.
//!   So for its body, the slots around it are those that are filled after this operation, or after the last of some `SETS`.
//! - The numbers of descriptors, sets, constants and the like exist, and a set has a cell for each name.
//! - An operation gets what it does not test itself: a value and no cell, or a set, or texts.
//!
//! It goes through the words of a body one time. All jumps go forward, so the states at their targets wait in a list. A state is a
//! place in the lists of this struct: what was there before a jump cannot change until its target.

use std::ops::Range;

use crate::code::desc::Desc;
use crate::code::*;
use crate::r#gen::{MAX_ARITY, MAX_STACK_FRAME, slot_of_name};
use crate::heap::{Heap, header};
use crate::maps::HashMap;
use crate::set::SMALL_LITERAL;
use crate::shape::Shapes;
use crate::word::*;

type Check = Result<(), &'static str>;

/// What a word can be, as a set of bits.
mod is {
    pub const NUMBER: u8 = 1;
    pub const TEXT: u8 = 2;
    pub const PATH: u8 = 4;
    pub const SET: u8 = 8;
    pub const OTHER: u8 = 16;
    /// A thunk, or any value.
    pub const CELL: u8 = 32;
    /// Nobody may use it.
    pub const NOTHING: u8 = 64;
    /// A set that gets more names. See `code::Together`.
    pub const OPEN: u8 = 128;
    /// What `PUSHS` gives with `part::FIRST`.
    pub const PART: u8 = NUMBER | TEXT | PATH;
    pub const VALUE: u8 = PART | SET | OTHER;
}

struct Frame {
    /// Its first slot in `Verifier::filled`.
    start: u32,
    slots: u32,
    in_heap: bool,
    /// No other frame has this number.
    number: u32,
}

/// The state at the target of a jump.
#[derive(Clone, Copy)]
struct Waiting {
    target: u32,
    acc: u8,
    height: u32,
    frames: u32,
    /// How many of `Verifier::fills` are done on all ways.
    fills: u32,
    /// The largest height and number of frames of this entry and all before it.
    least: (u32, u32),
}

/// What to check: the code of a file or of a late value.
pub(crate) struct Subject<'s> {
    pub root: BodyId,
    /// The address of its code. The body of a late value does not have it yet.
    pub start: u32,
    /// How many frames are around it. Nobody knows their slots here, but all of them are filled.
    pub around: u32,
    /// All other bodies, and the words of all of them.
    pub bodies: Range<BodyId>,
    pub words: Range<u32>,
    /// The late value of each of the bodies, or `NONE`. It is empty if the code of a late body says it.
    pub lates: &'s [u32],
    /// All frames together have at most so many slots.
    pub most_slots: usize,
}

/// The lists are stacks. Each body uses what comes after the entries of the bodies around it.
struct Verifier<'c> {
    code: &'c Code,
    heap: &'c Heap,
    shapes: &'c Shapes,
    subject: &'c Subject<'c>,
    ends: Ends,
    seen: Vec<bool>,
    frames: Vec<Frame>,
    filled: Vec<bool>,
    /// The places in `filled` that got a value, in the order of the code.
    fills: Vec<u32>,
    operands: Vec<u8>,
    waiting: Vec<Waiting>,
    /// The bodies that the operation makes a thunk or a function of.
    made: Vec<BodyId>,
    /// The frame that a scope was good for, and `changes` at this time.
    scopes: HashMap<u32, (u32, u32)>,
    /// How often a slot was not filled any more.
    changes: u32,
    frame_count: u32,
    slots_left: usize,
    /// The body that is checked now, and those around it.
    open: Vec<Open>,
}

/// A body whose check goes on after that of the bodies inside.
struct Open {
    body: BodyId,
    start: u32,
    pc: u32,
    acc: u8,
    /// Whether the operation before `pc` leads to it.
    goes_on: bool,
    own: Own,
}

/// The parts of the lists that belong to a body.
#[derive(Clone, Copy)]
struct Own {
    slots: usize,
    made: usize,
    /// The first frame, and the first that `ENTER` made.
    frames: usize,
    entered: usize,
    fills: usize,
    operands: usize,
    waiting: usize,
}

impl Code {
    /// Checks all bodies of a new unit. `made` is the body of a file, or the address of the code of a late value, as from
    /// `compile_unit`. An error comes with its body.
    pub(crate) fn verify_unit(
        &self,
        number: u32,
        made: u32,
        heap: &Heap,
        shapes: &Shapes,
    ) -> Result<(), (BodyId, String)> {
        let unit = self.units.get(number);
        let (root, start, around) = if unit.of.late == NONE {
            (made, self.body(made).pc, 0)
        } else {
            let Late { body, level, .. } = self.lates.get(unit.of.late);
            (body, made, level)
        };
        let subject = Subject {
            root,
            start,
            around,
            bodies: unit.body..unit.body_end,
            // The block of a large unit is not that of this thread any more.
            words: unit.pc..Code::address(self.words.cursor.room),
            lates: &[],
            most_slots: usize::MAX,
        };
        self.verify(&subject, self.all_ends(), heap, shapes)
    }

    pub(crate) fn verify(
        &self,
        subject: &Subject,
        ends: Ends,
        heap: &Heap,
        shapes: &Shapes,
    ) -> Result<(), (BodyId, String)> {
        let mut verifier = Verifier {
            code: self,
            heap,
            shapes,
            subject,
            ends,
            seen: vec![false; subject.bodies.len()],
            frames: Vec::new(),
            filled: Vec::new(),
            fills: Vec::new(),
            operands: Vec::new(),
            waiting: Vec::new(),
            made: Vec::new(),
            scopes: HashMap::default(),
            changes: 0,
            frame_count: 0,
            slots_left: subject.most_slots,
            open: Vec::new(),
        };
        if let Err(error) = verifier.run() {
            let (body, word) = verifier.open.last().map_or((subject.root, 0), |open| (open.body, open.pc - open.start));
            return Err((body, format!("word {}: {error}", word / 4)));
        }
        match verifier.seen.iter().position(|seen| !seen) {
            Some(unused) => Err((subject.bodies.start + unused as u32, "nothing uses this body".into())),
            None => Ok(()),
        }
    }
}

#[inline(always)]
fn ensure(holds: bool, error: &'static str) -> Check {
    if holds { Ok(()) } else { Err(error) }
}

#[inline(always)]
fn need(what: u8, allowed: u8, error: &'static str) -> Check {
    ensure(what & !allowed == 0, error)
}

fn is_local(descriptor: u32) -> bool {
    matches!(desc::read(descriptor), Desc::Local { .. } | Desc::WideLocal(_))
}

const NO_VALUE: &str = "the operation needs a value";
const WRONG_LENGTH: &str = "the operands start before the body";

impl Verifier<'_> {
    fn run(&mut self) -> Check {
        self.start(self.subject.root)?;
        while let Some(open) = self.open.last() {
            let own = open.own;
            if self.made.len() > own.made {
                let inner = self.made.pop().expect("a body");
                self.start(inner)?;
            } else if self.words(own)? {
                self.open.pop();
                self.frames.truncate(own.frames);
                self.filled.truncate(own.slots);
                self.fills.truncate(own.fills);
            }
        }
        Ok(())
    }

    fn start(&mut self, b: BodyId) -> Check {
        let subject = self.subject;
        let mut late = NONE;
        if b != subject.root || subject.bodies.contains(&b) {
            let at = b.wrapping_sub(subject.bodies.start) as usize;
            let seen = self.seen.get_mut(at).ok_or("a body of another unit")?;
            ensure(!std::mem::replace(seen, true), "two places use one body")?;
            late = subject.lates.get(at).copied().unwrap_or(NONE);
        }
        let body = self.code.body(b);
        let own = Own {
            slots: self.filled.len(),
            made: self.made.len(),
            frames: self.frames.len(),
            entered: self.frames.len() + (body.arity != 0) as usize,
            fills: self.fills.len(),
            operands: self.operands.len(),
            waiting: self.waiting.len(),
        };
        let start = if b == subject.root { subject.start } else { body.pc };
        self.open.push(Open { body: b, start, pc: start, acc: is::NOTHING, goes_on: true, own });
        ensure(subject.words.contains(&start), "a body without code")?;
        self.start_of(&body)?;
        if late != NONE { self.late(late, b) } else { Ok(()) }
    }

    /// The frame of a function, and the defaults of its names.
    fn start_of(&mut self, body: &Body) -> Check {
        if body.arity == 0 {
            return ensure((body.header, body.in_heap, body.form) == (0, 0, NONE), "a thunk with a frame");
        }
        let slots = body.header >> 8;
        ensure(body.arity <= MAX_ARITY, "too many arguments")?;
        ensure(body.header == header(Kind::Frame, slots), "a header of another object")?;
        ensure(body.in_heap <= 1 && (body.in_heap == 1 || slots <= MAX_STACK_FRAME), "a frame that is too large")?;
        self.push_frame(slots, body.in_heap != 0)?;
        let first = self.filled.len() - slots as usize;
        ensure(body.arity as u32 <= slots, "a frame without room for the arguments")?;
        self.filled[first..first + body.arity as usize].fill(true);
        if body.form == NONE {
            return Ok(());
        }
        ensure(body.arity == 1 && body.form < self.ends[table::FORMS], "no such pattern")?;
        let form = self.code.form(body.form);
        ensure(form.names.len() < slots as usize, "a frame without room for the names")?;
        ensure(form.names.is_sorted_by(|a, b| a < b), "names that are not sorted")?;
        // `bind_defaults` fills the names one after the other.
        for (i, &default) in form.defaults.iter().enumerate() {
            if default != NONE {
                self.descriptor(default)?;
            }
            self.filled[first + 1 + i] = true;
        }
        Ok(())
    }

    fn push_frame(&mut self, slots: u32, in_heap: bool) -> Check {
        self.slots_left = self.slots_left.checked_sub(slots as usize).ok_or("too many slots")?;
        self.frame_count += 1;
        let start = self.filled.len() as u32;
        self.frames.push(Frame { start, slots, in_heap, number: self.frame_count });
        self.filled.resize((start + slots) as usize, false);
        Ok(())
    }

    /// Goes on in the last open body, until it ends or until an operation makes other bodies. True if it has ended.
    fn words(&mut self, own: Own) -> Result<bool, &'static str> {
        let (code, subject) = (self.code, self.subject);
        let &Open { body: b, start, mut pc, mut acc, mut goes_on, .. } = self.open.last().expect("a body");
        loop {
            if let Some(&waiting) = self.waiting[own.waiting..].last()
                && waiting.target <= pc
            {
                ensure(waiting.target == pc, "a jump into an operation")?;
                self.waiting.pop();
                acc = self.join(waiting, goes_on, acc, own)?;
                goes_on = true;
            } else if !goes_on {
                ensure(self.waiting.len() == own.waiting, "code that nothing reaches")?;
                return Ok(true);
            }
            let open = self.open.last_mut().expect("a body");
            open.pc = pc;
            ensure(pc < subject.words.end, "code without an end")?;
            let word = code.word(pc);
            let (number, a) = (word & 0xFF, word >> 8);
            ensure((number as usize) < OPERATIONS.len(), "no such operation")?;
            let next = pc as u64 + 4 * length_of(word) as u64;
            ensure(next <= subject.words.end as u64, "code without an end")?;
            let next = next as u32;
            // SAFETY: `next` is not behind the end of the words.
            let operand = |i: u32| unsafe { *at(pc + 4 * i) };
            let following = || if next < subject.words.end { code.word(next) & 0xFF } else { op::LATE };
            match number {
                op::RET => {
                    need(acc, is::VALUE, "a return without a value")?;
                    ensure(self.operands.len() == own.operands, "words stay on the operand stack")?;
                    goes_on = false;
                }
                op::K => acc = self.constant(operand(1))? & is::VALUE | self.forced(operand(1)),
                op::LOC => {
                    self.read(a, 0)?;
                    acc = is::VALUE;
                }
                op::ALIAS => {
                    ensure(following() == op::RET && pc == start, "ALIAS inside of a body")?;
                    self.read(a, 0)?;
                    acc = is::VALUE;
                }
                op::LOCD => {
                    self.read(a & 0xFFFF, a >> 16)?;
                    acc = is::VALUE;
                }
                op::WIDE => {
                    self.read(operand(1), operand(2))?;
                    acc = is::VALUE;
                }
                op::LSEL => {
                    self.read(a & 0xFFFF, a >> 16)?;
                    ensure(matches!(following(), op::SEL | op::SELOR), "LSEL before another operation")?;
                    acc = is::VALUE;
                }
                op::SEL | op::SELC | op::SELOR | op::SELCOR | op::JHAS | op::JNHAS => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    ensure(operand(2) < self.ends[table::CACHES], "no such cache")?;
                    if OPERATIONS[number as usize].arg == Arg::Jump {
                        self.jump(pc, a, acc, own)?;
                    }
                    match number {
                        op::SEL | op::SELOR => acc = is::VALUE,
                        op::SELC | op::SELCOR => {
                            ensure(following() == op::PUSH, "a cell in acc")?;
                            acc = is::CELL;
                        }
                        _ => {}
                    }
                }
                op::SELD | op::SELDC | op::SELDOR | op::SELDCOR | op::JHASD => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    self.pop(own)?;
                    if OPERATIONS[number as usize].arg == Arg::Jump {
                        self.jump(pc, a, is::NOTHING, own)?;
                    }
                    acc = match number {
                        op::SELD | op::SELDOR => is::VALUE,
                        op::JHASD => is::NOTHING,
                        _ => {
                            ensure(following() == op::PUSH, "a cell in acc")?;
                            is::CELL
                        }
                    };
                }
                op::CHKS => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    acc = is::SET;
                }
                op::JMP => {
                    self.jump(pc, a, acc, own)?;
                    goes_on = false;
                }
                op::JF | op::JT | op::JEQK | op::JNEK => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    if matches!(number, op::JEQK | op::JNEK) {
                        ensure(is_simple(operand(1)), "a comparison with another word")?;
                    }
                    acc = is::NOTHING;
                    self.jump(pc, a, acc, own)?;
                }
                op::JEQ | op::JNE | op::JLT | op::JNLT => {
                    if matches!(number, op::JLT | op::JNLT) {
                        ensure(operand(1) <= (pc - start) / 4, WRONG_LENGTH)?;
                    }
                    need(acc | self.pop(own)?, is::VALUE, NO_VALUE)?;
                    acc = is::NOTHING;
                    self.jump(pc, a, acc, own)?;
                }
                op::PUSH => {
                    need(acc, is::VALUE | is::CELL | is::OPEN, "nothing to push")?;
                    self.operands.push(acc);
                }
                op::PUSHK => {
                    let what = self.constant(operand(1))?;
                    self.operands.push(what);
                }
                op::PUSHS => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    ensure(a <= part::FIRST | part::COPY, "PUSHS with other bits")?;
                    let is_plain = acc == is::TEXT || a & part::FIRST == 0;
                    self.operands.push(if is_plain { is::TEXT } else { is::PART });
                }
                op::CALL => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    ensure(a != 0, "a call without arguments")?;
                    self.descriptors(pc + 4, a)?;
                    acc = is::VALUE;
                }
                op::SETS => self.fill(operand(1), pc + 8, a)?,
                op::ENTER => {
                    let (slots, in_heap) = (a & MAX_FRAME, a > MAX_FRAME);
                    // `LEAVE` does not lower the operand stack, and a pop would find the frame.
                    let fits = slots <= MAX_STACK_FRAME && self.operands.len() == own.operands;
                    ensure(in_heap || fits, "a frame that cannot be on the operand stack")?;
                    self.push_frame(slots, in_heap)?;
                }
                op::LEAVE => {
                    let least = self.waiting[own.waiting..].last().map_or(0, |waiting| waiting.least.1 as usize);
                    ensure(self.frames.len() > own.entered.max(least), "no frame to leave")?;
                    let frame = self.frames.pop().expect("a frame");
                    ensure(frame.in_heap, "leaves a frame on the operand stack")?;
                    self.filled.truncate(frame.start as usize);
                }
                op::SET | op::LSET => {
                    self.literal(a)?;
                    acc = is::SET;
                }
                op::UPDL | op::LUPD => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    let count = self.literal(a)?;
                    ensure((1..=SMALL_LITERAL).contains(&count), "an update with a wrong number of names")?;
                    acc = is::SET;
                }
                op::OVERRIDE => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    ensure(a < self.ends[table::LITS], "no such set")?;
                    let lit = code.lits.get(a);
                    let is_good = code.descs.part(lit.desc, lit.n).iter().all(|&descriptor| is_local(descriptor));
                    ensure(is_good, "OVERRIDE of something that is no slot")?;
                    self.literal(a)?;
                    acc = is::SET;
                }
                op::LIST => {
                    ensure(a != 0, "a list without items")?;
                    self.descriptors(pc + 4, a)?;
                    acc = is::OTHER;
                }
                op::ADYN => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    let together = Together::read(operand(2));
                    ensure(together.is_good(), "a wrong number of dynamic names")?;
                    let set = if together.index == 0 { is::SET } else { is::OPEN };
                    need(self.pop(own)?, set, "a dynamic name without a set")?;
                    self.descriptor(operand(1))?;
                    acc = if together.is_last() { is::SET } else { is::OPEN };
                }
                op::MK => {
                    acc = match desc::read(operand(1)) {
                        Desc::Constant(index) => {
                            ensure(index < self.ends[table::CONSTS], "no such constant")?;
                            self.constant(code.consts.get(index))? & is::VALUE
                        }
                        Desc::Function(_) => {
                            self.descriptor(operand(1))?;
                            is::OTHER
                        }
                        _ => return Err("MK of a cell"),
                    };
                    ensure(acc != 0, "MK of a cell")?;
                }
                op::WVAR => {
                    ensure(a != 0, "WVAR without places")?;
                    for i in 0..a {
                        ensure(is_local(operand(2 + i)), "WVAR of something that is no slot")?;
                        self.descriptor(operand(2 + i))?;
                    }
                    acc = is::VALUE;
                }
                op::UPD => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    need(self.pop(own)?, is::SET, "an update without a set")?;
                    acc = is::SET;
                }
                op::LCAT => {
                    need(acc | self.pop(own)?, is::VALUE, NO_VALUE)?;
                    acc = is::OTHER;
                }
                op::CATS | op::CATP => {
                    ensure(a != 0, "a text without parts")?;
                    for _ in 1..a {
                        need(self.pop(own)?, is::TEXT, "a part that is no text")?;
                    }
                    let first = if number == op::CATS { is::TEXT } else { is::PATH };
                    need(self.pop(own)?, first, "a first part of another kind")?;
                    acc = first;
                }
                op::ADD => {
                    need(acc, is::VALUE, NO_VALUE)?;
                    need(self.pop(own)?, is::PART, "a sum of something else")?;
                    acc = is::VALUE;
                }
                op::SUB | op::MUL | op::DIV => {
                    ensure(a <= (pc - start) / 4, WRONG_LENGTH)?;
                    need(acc | self.pop(own)?, is::VALUE, NO_VALUE)?;
                    acc = is::NUMBER;
                }
                op::FAIL => {
                    ensure(a < self.ends[table::ASSERTS], "no such assert")?;
                    let assert = code.asserts.get(a);
                    ensure(assert.level == self.level(), "an assert with another level")?;
                    self.scope(assert.scope)?;
                    goes_on = false;
                }
                op::LATE => {
                    ensure(pc == start && self.frames.len() == own.frames, "LATE inside of a body")?;
                    self.late(a, b)?;
                    goes_on = false;
                }
                _ => return Err("no such operation"),
            }
            // `SETS` forces nothing. So a thunk for `inherit (e)` can read slots that the next `SETS` fills.
            if self.made.len() > own.made && !(number == op::SETS && following() == op::SETS) {
                let open = self.open.last_mut().expect("a body");
                (open.pc, open.acc, open.goes_on) = (next, acc, goes_on);
                return Ok(false);
            }
            pc = next;
        }
    }

    /// Goes on with the state of a jump, or with what is so on both ways.
    fn join(&mut self, waiting: Waiting, goes_on: bool, acc: u8, own: Own) -> Result<u8, &'static str> {
        let (height, frames) = (waiting.height as usize, waiting.frames as usize);
        if goes_on {
            ensure((self.operands.len(), self.frames.len()) == (height, frames), "two ways with different stacks")?;
        } else {
            self.operands.truncate(height);
            if let Some(frame) = self.frames.get(frames) {
                self.filled.truncate(frame.start as usize);
            }
            self.frames.truncate(frames);
        }
        let fills = waiting.fills as usize;
        if self.fills.len() > fills {
            for place in self.fills.drain(fills..) {
                if let Some(filled) = self.filled.get_mut(place as usize) {
                    *filled = false;
                }
            }
            self.changes += 1;
            for other in &mut self.waiting[own.waiting..] {
                other.fills = other.fills.min(waiting.fills);
            }
        }
        Ok(if goes_on { acc | waiting.acc } else { waiting.acc })
    }

    fn jump(&mut self, pc: u32, distance: u32, acc: u8, own: Own) -> Check {
        /// More than any program has. It limits the time for bad code.
        const MOST: usize = 1 << 14;
        ensure(distance != 0, "a jump without a distance")?;
        let target = pc as u64 + 4 * distance as u64;
        ensure(target < self.subject.words.end as u64, "a jump out of the code")?;
        let (target, height, frames) = (target as u32, self.operands.len() as u32, self.frames.len() as u32);
        let mut place = self.waiting.len();
        ensure(place - own.waiting < MOST, "too many jumps")?;
        while place > own.waiting && self.waiting[place - 1].target < target {
            place -= 1;
        }
        let fills = self.fills.len() as u32;
        if place > own.waiting && self.waiting[place - 1].target == target {
            let other = &mut self.waiting[place - 1];
            ensure((other.height, other.frames) == (height, frames), "two ways with different stacks")?;
            other.acc |= acc;
            other.fills = other.fills.min(fills);
            return Ok(());
        }
        self.waiting.insert(place, Waiting { target, acc, height, frames, fills, least: (height, frames) });
        for at in place..self.waiting.len() {
            let before = if at == own.waiting { (0, 0) } else { self.waiting[at - 1].least };
            let this = &mut self.waiting[at];
            this.least = (this.height.max(before.0), this.frames.max(before.1));
        }
        Ok(())
    }

    /// What was there before a jump must stay until its target.
    #[inline(always)]
    fn pop(&mut self, own: Own) -> Result<u8, &'static str> {
        let least = self.waiting[own.waiting..].last().map_or(0, |waiting| waiting.least.0 as usize);
        ensure(self.operands.len() > own.operands.max(least), "the operand stack is empty")?;
        self.operands.pop().ok_or("the operand stack is empty")
    }

    fn constant(&self, w: Word) -> Result<u8, &'static str> {
        Ok(match w {
            EMPTY_SET => is::SET,
            NULL | TRUE | FALSE | EMPTY_LIST => is::OTHER,
            _ if is_symbol(w) => is::TEXT,
            _ if is_small_int(w) => is::NUMBER,
            _ if is_builtin(w) => is::OTHER,
            _ if is_obj(w) => match self.heap.kind(w) {
                Some(Kind::Str) => is::TEXT,
                Some(Kind::Path) => is::PATH,
                Some(Kind::Float | Kind::Big) => is::NUMBER,
                Some(Kind::Set | Kind::Mapped | Kind::Overlay) => is::SET,
                _ => is::OTHER,
            },
            // A name of `scopedImport`.
            _ if is_thunk(w) => is::CELL,
            _ => return Err("a word that is no value"),
        })
    }

    /// What `K` adds for a thunk.
    fn forced(&self, w: Word) -> u8 {
        if is_thunk(w) { is::VALUE } else { 0 }
    }

    /// `SETS` fills one slot after the other, so a later descriptor can read an earlier slot.
    fn fill(&mut self, first: u32, descs: u32, count: u32) -> Check {
        let frame = self.frames.last().ok_or("no frame to fill")?;
        let (start, slots) = (frame.start, frame.slots);
        ensure(first as u64 + count as u64 <= slots as u64, "no such slot")?;
        for i in 0..count {
            self.descriptor(self.code.word(descs + 4 * i))?;
            let place = start + first + i;
            ensure(!std::mem::replace(&mut self.filled[place as usize], true), "a slot is filled twice")?;
            self.fills.push(place);
        }
        Ok(())
    }

    #[inline(always)]
    fn read(&self, slot: u32, depth: u32) -> Check {
        let Some(at) = self.frames.len().checked_sub(depth as usize + 1) else {
            return ensure(depth - (self.frames.len() as u32) < self.subject.around, "no such frame");
        };
        let frame = &self.frames[at];
        ensure(slot < frame.slots, "no such slot")?;
        ensure(self.filled[(frame.start + slot) as usize], "a slot is read before it is filled")
    }

    #[inline(always)]
    fn descriptor(&mut self, descriptor: u32) -> Check {
        let code = self.code;
        let made = desc::read(descriptor);
        match made {
            Desc::Local { slot, depth } => self.read(slot, depth),
            Desc::WideLocal(index) => {
                ensure(descriptor & 0xFF == desc::WIDE_LOCAL, "a bad descriptor")?;
                ensure(index + 1 < self.ends[table::DESCS], "no such descriptor")?;
                self.read(code.descs.get(index), code.descs.get(index + 1))
            }
            Desc::Constant(index) => ensure(index < self.ends[table::CONSTS], "no such constant"),
            Desc::Thunk(body) | Desc::Function(body) => {
                ensure(body < self.ends[table::BODIES], "no such body")?;
                let is_function = matches!(made, Desc::Function(_));
                ensure((code.body(body).arity != 0) == is_function, "a body of the other kind")?;
                self.made.push(body);
                Ok(())
            }
        }
    }

    fn descriptors(&mut self, first: u32, count: u32) -> Check {
        for i in 0..count {
            // SAFETY: they are operands of an operation that is complete.
            self.descriptor(unsafe { *at(first + 4 * i) })?;
        }
        Ok(())
    }

    /// The number of its names.
    fn literal(&mut self, literal: LitId) -> Result<u32, &'static str> {
        ensure(literal < self.ends[table::LITS], "no such set")?;
        let lit = self.code.lits.get(literal);
        ensure(lit.n == self.shapes.size(lit.shape), "a set with another number of names")?;
        ensure(lit.desc as u64 + lit.n as u64 <= self.ends[table::DESCS] as u64, "no such descriptor")?;
        for &descriptor in self.code.descs.part(lit.desc, lit.n) {
            self.descriptor(descriptor)?;
        }
        Ok(lit.n)
    }

    /// The level of the frame that has depth 0.
    fn level(&self) -> u32 {
        self.subject.around + self.frames.len() as u32
    }

    fn late(&mut self, number: u32, b: BodyId) -> Check {
        ensure(number < self.ends[table::LATES], "no such late value")?;
        let late = self.code.lates.get(number);
        ensure(late.body == b, "the late value of another body")?;
        ensure(late.level == self.level(), "a late value with another level")?;
        ensure(late.start < late.end, "an empty late value")?;
        self.scope(late.scope)
    }

    /// All names that a text in this scope can use must have a filled slot.
    fn scope(&mut self, mut number: u32) -> Check {
        while number != 0 {
            ensure(number < self.ends[table::SCOPES], "no such scope")?;
            let Scope { parent, level, first, end, .. } = self.code.scopes.get(number);
            ensure(level <= self.level(), "a scope of a deeper level")?;
            let frame = level.checked_sub(self.subject.around + 1).map_or(0, |at| self.frames[at as usize].number);
            if self.scopes.insert(number, (frame, self.changes)) == Some((frame, self.changes)) {
                return Ok(());
            }
            if first == NONE {
                self.read_at(level, end)?;
            } else {
                ensure(first <= end && end <= self.ends[table::SCOPE_NAMES], "a scope without names")?;
                for (_, entry) in self.code.scope_names.part(first, end - first) {
                    if let Some((level, slot)) = slot_of_name(*entry) {
                        self.read_at(level, slot)?;
                    }
                }
            }
            number = parent;
        }
        Ok(())
    }

    fn read_at(&self, level: u32, slot: u32) -> Check {
        ensure((1..=self.level()).contains(&level), "no such level")?;
        self.read(slot, self.level() - level)
    }
}

/// What `JEQK` can compare.
fn is_simple(w: Word) -> bool {
    matches!(w, NULL | TRUE | FALSE | EMPTY_LIST) || is_symbol(w) || is_small_int(w)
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
        assert_eq!(vm.code.verify_unit(number, root, &vm.heap, &vm.shapes), Ok(()), "{text}");
        let pc = bodies.iter().find_map(|&body| find(&vm.code, body, from)).expect("the operation");
        let length = 1 + vm.code.decode(pc).2.len() as u32;
        let mut words: Vec<u32> = (0..length).map(|i| vm.code.word(pc + 4 * i)).collect();
        change(&mut words);
        for (pc, &word) in (pc..).step_by(4).zip(&words) {
            vm.code.change_word(pc, word);
        }
        vm.code.verify_unit(number, root, &vm.heap, &vm.shapes).expect_err(text).1
    }

    #[test]
    fn finds_the_assert_of_another_function() {
        let error = changed("x: [ (assert x; 1) (y: assert y; x) ]", op::FAIL, |words| {
            words[0] = operation(op::FAIL, (words[0] >> 8) ^ 1);
        });
        assert!(error.contains("an assert with another level"), "{error}");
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
            ("x: x + 1", op::LOC, &|words| words[0] = operation(op::PUSH, 0), "nothing to push"),
            ("x: if x then 1 else 2", op::JF, &|words| words[0] = operation(op::JF, 2), "into an operation"),
            ("x: [ (x x) (x 1) ]", op::LIST, &|words| words[1] = words[2], "two places"),
            ("x: { a = x 1; b = 2; }", op::SET, &|words| words[0] = operation(op::SET, 0xFFFFFF), "set"),
        ];
        for (text, from, change, expected) in cases {
            let error = changed(text, from, change);
            assert!(error.contains(expected), "{text}: {error}");
        }
    }
}
