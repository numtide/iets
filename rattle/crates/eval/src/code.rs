//! The code of the machine, and the tables beside it.
//!
//! An operation is a word `operation:8 | a:24`, then its operand words. A jump distance is in words, from the operation
//! word forward. There is one accumulator, `acc`. "Force" means that `acc` is a value word when the next operation starts.
//! `top` is the top of the operand stack. All operations that use it remove it.
//!
//! A `pc` is the address of a word. The code lies below 4 GiB, so it has 32 bits.

use crate::sym::Syms;
use crate::sys::{CODE_BYTES, CODE_START, exit_full};
use crate::table::Table;
use crate::word::*;

/// What the upper 24 bits of an operation word are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arg {
    None,
    Slot,
    /// `slot:16 | depth:8`, the depth in the highest byte. See `local`.
    Local,
    Jump,
    Count,
    Literal,
    Late,
    Assert,
    /// See `frame`.
    Frame,
    Part,
    /// The number of the dynamic name in its literal, from 0. It is for positions.
    Index,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Operand {
    Word,
    Name,
    /// Index in `caches`.
    Cache,
    Desc,
    Slot,
    Depth,
}

#[derive(Clone, Copy, Debug)]
pub struct Operation {
    pub name: &'static str,
    pub arg: Arg,
    pub operands: &'static [Operand],
    /// `a` more operands follow, all descriptors.
    pub list: bool,
    /// How many words it takes from the operand stack, and how many it adds. `CATS` and `CATP` take `a` words more.
    pub takes: u8,
    pub adds: u8,
}

macro_rules! operations {
    ($($(#[$doc:meta])* $name:ident($arg:ident $(, $operand:ident)* $(; $list:ident)?) $takes:literal $adds:literal,)*) => {
        #[allow(clippy::upper_case_acronyms)]
        #[repr(u8)]
        enum Number { $($name),* }

        pub mod op {
            $($(#[$doc])* pub const $name: u32 = super::Number::$name as u32;)*
        }

        pub const OPERATIONS: &[Operation] = &[$(Operation {
            name: stringify!($name),
            arg: Arg::$arg,
            operands: &[$(Operand::$operand),*],
            list: operations!(@list $($list)?),
            takes: $takes,
            adds: $adds,
        }),*];
    };
    (@list) => { false };
    (@list list) => { true };
}

// The numbers after the operands: words taken from the operand stack, words added.
operations! {
    /// Returns `acc` to the control record on top.
    RET(None) 0 0,
    /// `acc = force(word)`.
    K(None, Word) 0 0,
    /// `acc = force(slot)` of this frame.
    LOC(Slot) 0 0,
    /// The same, some frames up.
    LOCD(Local) 0 0,
    /// The same for a slot or a depth that does not fit in `LOCD`.
    WIDE(None, Slot, Depth) 0 0,
    /// Before a `SEL` or `SELOR`: loads a local as `LOCD`. If the cache of the next operation fits, does that one too.
    LSEL(Local) 0 0,
    /// `acc = force(acc.name)`. Fails if it is absent or if `acc` is not a set.
    SEL(None, Name, Cache) 0 0,
    /// `acc` = the cell of `acc.name`, without a force. It comes before a dynamic name.
    SELC(None, Name, Cache) 0 0,
    /// As `SEL`, but jumps if the name is absent or `acc` is not a set.
    SELOR(Jump, Name, Cache) 0 0,
    /// As `SELC`, but jumps as `SELOR`.
    SELCOR(Jump, Name, Cache) 0 0,
    /// `acc` is a name and `top` the cell of a set. Checks the name, forces the set, then `acc = force(top.name)`.
    SELD(None) 1 0,
    /// As `SELD`, but `acc` = the cell.
    SELDC(None) 1 0,
    SELDOR(Jump) 1 0,
    SELDCOR(Jump) 1 0,
    /// Jumps if `acc` is a set that has the name.
    JHAS(Jump, Name, Cache) 0 0,
    /// Jumps if not.
    JNHAS(Jump, Name, Cache) 0 0,
    /// `acc` is a name and `top` a value. Jumps if `top` is a set that has the name.
    JHASD(Jump) 1 0,
    /// Fails if `acc` is not a set. It comes after the right side of `//`.
    CHKS(None) 0 0,
    JMP(Jump) 0 0,
    /// Jumps if `acc` is false. Fails if it is not a Boolean.
    JF(Jump) 0 0,
    JT(Jump) 0 0,
    /// Jumps if `acc` equals the word: null, a Boolean, a small integer, a symbol or the empty list.
    JEQK(Jump, Word) 0 0,
    JNEK(Jump, Word) 0 0,
    /// Jumps if `top == acc`.
    JEQ(Jump) 1 0,
    JNE(Jump) 1 0,
    /// Jumps if `top < acc`.
    JLT(Jump) 1 0,
    JNLT(Jump) 1 0,
    PUSH(None) 0 1,
    PUSHK(None, Word) 0 1,
    /// Coerces `acc` to a part of a string, path or sum, then pushes it. See `part`.
    PUSHS(Part) 0 1,
    /// Applies `acc` to `a` arguments. The result is forced.
    CALL(Count; list) 0 0,
    /// Fills `a` slots of this frame, one after the other.
    SETS(Count, Slot; list) 0 0,
    /// Starts a frame inside of this one.
    ENTER(Frame) 0 0,
    /// Goes back to the outer frame.
    LEAVE(None) 0 0,
    /// `acc` = a set.
    SET(Literal) 0 0,
    /// `acc` = a list of `a` items.
    LIST(Count; list) 0 0,
    /// `acc` is a name and `top` a set. `acc` = the set with one more name. A null name adds nothing.
    ADYN(Index, Desc) 1 0,
    /// `acc` = what the descriptor makes.
    MK(None, Desc) 0 0,
    /// Finds a name in `a` sets of `with`, the inner one first. The descriptors are `LOCAL` or `WIDE_LOCAL`.
    WVAR(Count, Name; list) 0 0,
    /// `acc // top`. The right side comes first, because Nix evaluates it first.
    UPD(None) 1 0,
    /// `top ++ acc`.
    LCAT(None) 1 0,
    /// Joins `a` parts to a string.
    CATS(Count) 0 0,
    /// Joins `a` parts to a path. The first one is a path.
    CATP(Count) 0 0,
    /// `top + acc`. `top` comes from `PUSHS` with `part::FIRST`, or it is a constant.
    ADD(None) 1 0,
    SUB(None) 1 0,
    MUL(None) 1 0,
    DIV(None) 1 0,
    /// Fails with "assertion … failed".
    FAIL(Assert) 0 0,
    /// Makes the code of a late body, then continues there.
    LATE(Late) 0 0,
    /// `acc` is `__overrides` of a `rec`, forced. Writes its values to the slots of the literal, whose descriptors are all
    /// `LOCAL`. `acc` = the set of the literal `// __overrides`.
    OVERRIDE(Literal) 0 0,
}

/// The bits in `PUSHS`.
pub mod part {
    /// The first operand of `+`: a number, a string or a path stays as it is.
    pub const FIRST: u32 = 1;
    /// A path goes to the store. This is so in a string, and not in a path.
    pub const COPY: u32 = 2;
}

#[inline(always)]
pub const fn operation(op: u32, a: u32) -> u32 {
    op | a << 8
}

pub const MAX_LOCAL_SLOT: u32 = 0xFFFF;
pub const MAX_LOCAL_DEPTH: u32 = 0xFF;

/// The `a` of an operation with `Arg::Local`.
pub const fn local(slot: u32, depth: u32) -> u32 {
    slot | depth << 16
}

/// The `a` of `ENTER`. With `in_heap`, the frame does not start on the operand stack.
pub const fn frame(slots: u32, in_heap: bool) -> u32 {
    slots | (in_heap as u32) << 23
}

pub const MAX_FRAME: u32 = (1 << 23) - 1;

/// How to fill a slot, an item or an argument. A descriptor is `payload:29 | kind:3`.
pub mod desc {
    /// The cell of a slot: `depth:13 | slot:16`.
    pub const LOCAL: u32 = 0;
    /// Index in `consts`.
    pub const CONST: u32 = 1;
    /// A new thunk of a body.
    pub const THUNK: u32 = 2;
    /// A new function of a body.
    pub const FUNCTION: u32 = 3;
    /// A set by literal number, all of whose parts are ready: constants, filled slots, and sets and lists of them.
    pub const READY_SET: u32 = 4;
    /// A list of ready parts: index in `descs` of the number of items, then their descriptors.
    pub const READY_LIST: u32 = 5;
    /// A `LOCAL` that does not fit: index in `descs` of the slot and the depth.
    pub const WIDE_LOCAL: u32 = 6;

    pub const MAX_LOCAL_DEPTH: u32 = (1 << 13) - 1;

    #[inline(always)]
    pub const fn make(kind: u32, payload: u32) -> u32 {
        kind | payload << 3
    }

    #[inline(always)]
    pub const fn local(slot: u32, depth: u32) -> u32 {
        make(LOCAL, slot | depth << 16)
    }
}

/// The code of a thunk, or of a function.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Body {
    pub pc: u32,
    /// The header of its frame: `Kind::Frame | slots << 8`. A thunk has no frame of its own.
    pub header: u32,
    pub arity: u16,
    /// 1 if the frame starts in the heap.
    pub in_heap: u16,
    /// Index in `forms`, or `NONE` if the argument is not a set pattern.
    pub form: u32,
}

impl Body {
    pub const THUNK: Body = Body { pc: 0, header: 0, arity: 0, in_heap: 0, form: NONE };
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Lit {
    pub shape: ShapeId,
    pub n: u32,
    /// The first of its `n` descriptors, in the order of the shape.
    pub desc: u32,
    pub origin: OriginId,
}

/// A value whose code is made at the first use.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Late {
    pub file: FileId,
    pub start: u32,
    pub end: u32,
    pub scope: u32,
    pub level: u32,
    pub body: BodyId,
}

/// The names that a late value can use, beside those of its parent.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Scope {
    pub parent: u32,
    pub level: u32,
    /// The names are `scope_names[first..end]`. `NONE` marks a `with`; then `end` is the slot of its set.
    pub first: u32,
    pub end: u32,
}

/// A set pattern. Slot 0 of the frame is the argument, and slot `i + 1` has the name `names[i]`.
#[derive(Clone, Debug)]
pub struct Form {
    /// Sorted by symbol.
    pub names: Vec<Sym>,
    /// A descriptor for each name, or `NONE`.
    pub defaults: Vec<u32>,
    pub ellipsis: bool,
}

/// What an error about a function says.
#[derive(Clone, Copy, Debug)]
pub struct FunctionName {
    /// `NONE` for a function without a name.
    pub name: Sym,
}

/// The code of one file or of one late value. Its bodies are those from `body` to the next unit, and for a late value also
/// `Late::body`.
#[derive(Clone, Copy, Debug)]
pub struct Unit {
    pub pc: u32,
    pub body: BodyId,
    pub file: FileId,
    /// `NONE` for a file.
    pub late: u32,
}

/// An `assert`. For the message of a failed `assert a == b`, Nix evaluates `a` and `b` again.
#[derive(Clone, Copy, Debug)]
pub struct Assert {
    pub file: FileId,
    /// The byte of the keyword.
    pub at: u32,
    pub scope: u32,
    pub level: u32,
}

/// Shape and slot of the last set that an operation met. The slot is `NONE` if the set does not have the name.
#[inline(always)]
pub const fn cache(shape: ShapeId, slot: u32) -> u64 {
    (slot as u64) << 32 | shape as u64
}

/// No set has this shape.
pub const NEW_CACHE: u64 = u64::MAX;

pub struct Code {
    next: usize,
    pub bodies: Table<Body>,
    pub descs: Table<u32>,
    pub lits: Table<Lit>,
    pub caches: Table<u64>,
    pub consts: Table<Word>,
    pub scopes: Table<Scope>,
    /// A symbol and its entry in `GenState::names`.
    pub scope_names: Table<(Sym, u64)>,
    pub lates: Table<Late>,
    pub forms: Vec<Form>,
    pub units: Vec<Unit>,
    pub asserts: Vec<Assert>,
    /// By body number, only for functions with a name.
    pub names: Vec<(BodyId, FunctionName)>,
}

impl Code {
    /// The address of a `RET`. A control record can continue there.
    pub const RETURN: u32 = CODE_START as u32;

    /// `Region` keeps the memory for the words.
    pub fn new() -> Code {
        let mut code = Code {
            next: CODE_START,
            bodies: Table::new("table of functions", 1 << 24),
            descs: Table::new("table of descriptors", 1 << 27),
            lits: Table::new("table of sets", 1 << 24),
            caches: Table::new("table of selections", 1 << 26),
            consts: Table::new("table of constants", 1 << 24),
            scopes: Table::new("table of scopes", 1 << 24),
            scope_names: Table::new("table of names", 1 << 26),
            lates: Table::new("table of late values", 1 << 24),
            forms: Vec::new(),
            units: Vec::new(),
            asserts: Vec::new(),
            names: Vec::new(),
        };
        code.push_words(&[operation(op::RET, 0)]);
        code.scopes.push(Scope { parent: 0, level: 0, first: 0, end: 0 });
        code
    }

    /// The address of the first of the new words.
    pub fn push_words(&mut self, words: &[u32]) -> u32 {
        let pc = self.next;
        if CODE_START + CODE_BYTES - pc < words.len() * 4 {
            exit_full("code area");
        }
        self.next += words.len() * 4;
        unsafe { std::slice::from_raw_parts_mut(at(pc as u32) as *mut u32, words.len()) }.copy_from_slice(words);
        pc as u32
    }

    /// The address of the next word.
    pub fn end(&self) -> u32 {
        self.next as u32
    }

    /// The number of words.
    pub fn len(&self) -> usize {
        (self.next - CODE_START) / 4
    }

    pub fn word(&self, pc: u32) -> u32 {
        assert!((CODE_START..self.next).contains(&(pc as usize)) && pc & 3 == 0);
        unsafe { *at(pc) }
    }

    #[inline(always)]
    pub fn body(&self, b: BodyId) -> Body {
        self.bodies.get(b)
    }

    pub fn push_body(&mut self, words: &[u32], body: Body) -> BodyId {
        let pc = self.push_words(words);
        self.bodies.push(Body { pc, ..body })
    }

    /// Gives a late body its code.
    pub fn place_late(&mut self, late: u32, words: &[u32]) -> u32 {
        let pc = self.push_words(words);
        let number = self.lates.get(late).body;
        self.bodies.set(number, Body { pc, ..self.body(number) });
        pc
    }

    pub fn push_late(&mut self, late: Late) -> BodyId {
        let body = self.bodies.len();
        let number = self.lates.push(Late { body, ..late });
        self.push_body(&[operation(op::LATE, number)], Body::THUNK)
    }

    /// The unit that a code address belongs to.
    pub fn unit_of(&self, pc: u32) -> Option<Unit> {
        let after = self.units.partition_point(|unit| unit.pc <= pc);
        if after == 0 { None } else { Some(self.units[after - 1]) }
    }

    /// The body that a code address belongs to.
    pub fn body_of(&self, pc: u32) -> Option<BodyId> {
        let after = self.units.partition_point(|unit| unit.pc <= pc);
        let unit = self.units.get(after.checked_sub(1)?)?;
        let end = self.units.get(after).map_or(self.bodies.len(), |next| next.body);
        let own = if unit.late == NONE { None } else { Some(self.lates.get(unit.late).body) };
        let found = (unit.body..end).chain(own).filter(|&body| (unit.pc..=pc).contains(&self.body(body).pc));
        found.max_by_key(|&body| self.body(body).pc)
    }

    pub fn name_of(&self, b: BodyId) -> Option<Sym> {
        let at = self.names.binary_search_by_key(&b, |entry| entry.0).ok()?;
        Some(self.names[at].1.name)
    }

    /// The code of a body in words. The number of words of the last operation is not checked.
    fn decode(&self, pc: u32) -> (Operation, u32, Vec<u32>) {
        let word = self.word(pc);
        let operation = OPERATIONS[(word & 0xFF) as usize];
        let list = if operation.list { (word >> 8) as usize } else { 0 };
        let count = (operation.operands.len() + list) as u32;
        (operation, word >> 8, (1..=count).map(|i| self.word(pc + 4 * i)).collect())
    }

    /// Whether the operation at `pc` is the last one of a straight run.
    fn ends_run(word: u32) -> bool {
        matches!(word & 0xFF, op::RET | op::FAIL | op::LATE | op::JMP)
    }

    /// Checks a new body: jumps stay inside, the operand stack has the same height on all ways, and each slot of its own
    /// frames is filled before somebody reads it, and filled once.
    pub fn verify(&self, b: BodyId) -> Result<(), String> {
        verify::Verifier::new(self, b).run()
    }

    /// The code of a body as text.
    pub fn show(&self, b: BodyId, y: &Syms) -> String {
        let body = self.body(b);
        let mut out = format!("body {b}: arity {}, slots {}\n", body.arity, body.header >> 8);
        let mut pc = body.pc;
        let mut end = pc;
        loop {
            let word = self.word(pc);
            let (operation, a, operands) = self.decode(pc);
            let at = (pc - body.pc) / 4;
            out += &format!("{at:5} {}{}", operation.name, self.show_arg(operation.arg, a, at));
            if operation.arg == Arg::Jump {
                end = end.max(pc + 4 * a);
            }
            for (i, &operand) in operands.iter().enumerate() {
                let kind = operation.operands.get(i).copied().unwrap_or(Operand::Desc);
                out += &match kind {
                    Operand::Name => format!(" {}", y.show(operand)),
                    Operand::Desc => format!(" {}", show_desc(operand)),
                    Operand::Word => format!(" {operand:#x}"),
                    Operand::Cache | Operand::Slot | Operand::Depth => format!(" {operand}"),
                };
            }
            out.push('\n');
            pc += 4 * (1 + operands.len() as u32);
            if Code::ends_run(word) && pc > end {
                return out;
            }
        }
    }

    fn show_arg(&self, arg: Arg, a: u32, at: u32) -> String {
        match arg {
            Arg::None => String::new(),
            Arg::Local => format!(" {}^{}", a & 0xFFFF, a >> 16),
            Arg::Jump => format!(" ->{}", at + a),
            Arg::Frame => format!(" {}{}", a & MAX_FRAME, if a > MAX_FRAME { " heap" } else { "" }),
            Arg::Literal => {
                let lit = self.lits.get(a);
                let descs: Vec<String> = (0..lit.n).map(|i| show_desc(self.descs.get(lit.desc + i))).collect();
                format!(" shape {} [{}]", lit.shape, descs.join(" "))
            }
            _ => format!(" {a}"),
        }
    }
}

fn show_desc(descriptor: u32) -> String {
    let payload = descriptor >> 3;
    match descriptor & 7 {
        desc::LOCAL => format!("{}^{}", payload & 0xFFFF, payload >> 16),
        desc::CONST => format!("const:{payload}"),
        desc::THUNK => format!("thunk:{payload}"),
        desc::FUNCTION => format!("function:{payload}"),
        desc::READY_SET => format!("set:{payload}"),
        desc::READY_LIST => format!("list:{payload}"),
        _ => format!("wide:{payload}"),
    }
}

#[cfg(feature = "rattle")]
#[inline(always)]
pub(crate) fn at(pc: u32) -> *const u32 {
    std::ptr::without_provenance(pc as usize)
}

/// See `heap::at`.
#[cfg(not(feature = "rattle"))]
#[inline(always)]
pub(crate) fn at(pc: u32) -> *const u32 {
    pc as usize as *const u32
}

mod verify {
    use super::*;

    #[derive(Clone, PartialEq)]
    struct State {
        height: u32,
        /// For each open frame that this body made: which slots are filled. The frame of the function is the first.
        frames: Vec<Vec<bool>>,
    }

    pub struct Verifier<'c> {
        code: &'c Code,
        start: u32,
        /// What is known at the target of a jump, by address.
        waiting: Vec<(u32, State)>,
        state: State,
    }

    type Check = Result<(), String>;

    impl<'c> Verifier<'c> {
        pub fn new(code: &'c Code, b: BodyId) -> Verifier<'c> {
            let body = code.body(b);
            let mut frames = Vec::new();
            if body.header != 0 {
                let mut slots = vec![false; (body.header >> 8) as usize];
                let filled = if body.form == NONE {
                    body.arity as usize
                } else {
                    1 + code.forms[body.form as usize].names.len()
                };
                slots[..filled].fill(true);
                frames.push(slots);
            }
            Verifier { code, start: body.pc, waiting: Vec::new(), state: State { height: 0, frames } }
        }

        pub fn run(mut self) -> Check {
            let mut pc = self.start;
            loop {
                let word = self.code.word(pc);
                if (word & 0xFF) as usize >= OPERATIONS.len() {
                    return Err(format!("unknown operation {word:#x}"));
                }
                self.step(pc).map_err(|error| format!("at {}: {error}", (pc - self.start) / 4))?;
                let length = 1 + self.code.decode(pc).2.len() as u32;
                pc += 4 * length;
                if !self.arrive(pc, Code::ends_run(word))? {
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
            let word = self.code.word(pc) & 0xFF;
            let takes = operation.takes as u32 + if matches!(word, op::CATS | op::CATP) { a } else { 0 };
            self.state.height = self.state.height.checked_sub(takes).ok_or("the operand stack is empty")?;
            self.state.height += operation.adds as u32;
            self.check_arg(pc, operation.arg, a)?;
            match word {
                op::RET if self.state.height != 0 => return Err("words stay on the operand stack".into()),
                op::SETS => return self.fill(operands[0], &operands[1..]),
                op::ENTER => {
                    self.state.frames.push(vec![false; (a & MAX_FRAME) as usize]);
                    return Ok(());
                }
                op::LEAVE => {
                    self.state.frames.pop().ok_or("no frame to leave")?;
                }
                op::WIDE => self.read(operands[0], operands[1])?,
                op::LSEL if !matches!(self.code.word(pc + 4) & 0xFF, op::SEL | op::SELOR) => {
                    return Err("LSEL before another operation".into());
                }
                _ => {}
            }
            for (i, &operand) in operands.iter().enumerate() {
                match operation.operands.get(i).copied().unwrap_or(Operand::Desc) {
                    Operand::Desc => self.check_desc(operand)?,
                    Operand::Cache if operand >= self.code.caches.len() => return Err("no such cache".into()),
                    _ => {}
                }
            }
            Ok(())
        }

        fn check_arg(&mut self, pc: u32, arg: Arg, a: u32) -> Check {
            match arg {
                Arg::Slot => self.read(a, 0),
                Arg::Local => self.read(a & 0xFFFF, a >> 16),
                Arg::Jump => {
                    if a == 0 {
                        return Err("a jump without a distance".into());
                    }
                    self.waiting.push((pc + 4 * a, self.state.clone()));
                    Ok(())
                }
                Arg::Literal => self.check_literal(a),
                _ => Ok(()),
            }
        }

        /// `SETS` fills one slot after the other, so a later descriptor can read an earlier slot.
        fn fill(&mut self, first: u32, descs: &[u32]) -> Check {
            for (slot, &descriptor) in (first as usize..).zip(descs) {
                self.check_desc(descriptor)?;
                let frame = self.state.frames.last_mut().ok_or("no frame to fill")?;
                let filled = frame.get_mut(slot).ok_or("no such slot")?;
                if std::mem::replace(filled, true) {
                    return Err(format!("slot {slot} is filled twice"));
                }
            }
            Ok(())
        }

        fn read(&self, slot: u32, depth: u32) -> Check {
            let frames = &self.state.frames;
            // Frames outside of this body are complete, or a thunk could not read them.
            let Some(frame) = frames.len().checked_sub(1 + depth as usize) else { return Ok(()) };
            match frames[frame].get(slot as usize) {
                Some(true) => Ok(()),
                Some(false) => Err(format!("slot {slot} of frame {depth} is read before it is filled")),
                None => Err(format!("no slot {slot} in frame {depth}")),
            }
        }

        fn check_desc(&self, descriptor: u32) -> Check {
            let (kind, payload) = (descriptor & 7, descriptor >> 3);
            match kind {
                desc::LOCAL => self.read(payload & 0xFFFF, payload >> 16),
                desc::WIDE_LOCAL => self.read(self.code.descs.get(payload), self.code.descs.get(payload + 1)),
                desc::CONST if payload < self.code.consts.len() => Ok(()),
                desc::THUNK if payload < self.code.bodies.len() && self.code.body(payload).arity == 0 => Ok(()),
                desc::FUNCTION if payload < self.code.bodies.len() && self.code.body(payload).arity != 0 => Ok(()),
                desc::READY_SET => self.check_ready(payload),
                desc::READY_LIST => self.check_items(payload),
                _ => Err(format!("bad descriptor {descriptor:#x}")),
            }
        }

        fn check_literal(&self, literal: LitId) -> Check {
            let lit = self.code.lits.get(literal);
            (0..lit.n).try_for_each(|i| self.check_desc(self.code.descs.get(lit.desc + i)))
        }

        fn check_ready(&self, literal: LitId) -> Check {
            let lit = self.code.lits.get(literal);
            let is_ready = |i| !matches!(self.code.descs.get(lit.desc + i) & 7, desc::THUNK | desc::FUNCTION);
            if !(0..lit.n).all(is_ready) {
                return Err("a ready set with a thunk".into());
            }
            self.check_literal(literal)
        }

        fn check_items(&self, first: u32) -> Check {
            (0..self.code.descs.get(first)).try_for_each(|i| self.check_desc(self.code.descs.get(first + 1 + i)))
        }
    }

    fn join(mut a: State, b: State) -> Result<State, String> {
        if a.height != b.height || a.frames.len() != b.frames.len() {
            return Err("two ways with different stacks".into());
        }
        for (left, right) in a.frames.iter_mut().zip(b.frames) {
            for (slot, other) in left.iter_mut().zip(right) {
                *slot &= other;
            }
        }
        Ok(a)
    }
}
