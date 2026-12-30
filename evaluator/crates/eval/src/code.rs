//! The code of the machine, and the tables beside it.
//!
//! An operation is a word `operation:8 | a:24`, then its operand words. A jump distance is in words, from the operation
//! word forward. There is one accumulator, `acc`. "Force" means that `acc` is a value word when the next operation starts.
//! `top` is the top of the operand stack. All operations that use it remove it.
//!
//! A `pc` is the address of a word, or its low 32 bits: see `whole_address`.

use crate::heap;
use crate::par::{self, Shared};
use crate::room::Blocks;
use crate::sys::{CODE_BYTES, CODE_START, Cursor, FixedTable, TABLE_COUNT, exit_full};
use crate::word::*;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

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
    /// The origin of a dynamic name.
    Origin,
    /// How many words both operands have. They end at the operation.
    Length,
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
    /// As `Arg::Length`.
    Length,
    /// See `Together`.
    Together,
}

/// Dynamic names that follow each other in one literal become one set at once. So the names of a set make one shape and not one for
/// each part of them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Together {
    /// Which of them this is.
    pub index: usize,
    pub count: usize,
}

impl Together {
    /// Each name looks at all before it, to find a double one.
    pub const MOST: usize = 64;

    pub fn word(self) -> u32 {
        (self.index << 8 | self.count) as u32
    }

    #[inline(always)]
    pub fn read(word: u32) -> Together {
        Together { index: (word >> 8) as usize, count: (word & 0xFF) as usize }
    }

    pub fn is_good(self) -> bool {
        self.index < self.count && self.count <= Together::MOST
    }

    #[inline(always)]
    pub fn is_last(self) -> bool {
        self.index + 1 == self.count
    }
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

impl Operation {
    /// How many words the operation `word` takes from the operand stack.
    pub(crate) fn takes_of(&self, word: u32) -> u32 {
        self.takes as u32 + if matches!(word & 0xFF, op::CATS | op::CATP) { word >> 8 } else { 0 }
    }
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
    /// As `LOC`, for a name that has only another name of the same `let`, `rec` or set pattern as its value. The first name is
    /// that of the thunk that runs, the second one that of the slot. See `alias.rs`.
    ALIAS(Slot, Name, Name) 0 0,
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
    JLT(Jump, Length) 1 0,
    JNLT(Jump, Length) 1 0,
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
    /// The same for a large set. Each slot is made when somebody reads it.
    LSET(Literal) 0 0,
    /// `acc` = a list of `a` items.
    LIST(Count; list) 0 0,
    /// `acc` is a name and `top` a set. `acc` = the set with one more name, which has the origin `a`. A null name adds nothing.
    ADYN(Origin, Desc, Together) 1 0,
    /// `acc` = what the descriptor makes.
    MK(None, Desc) 0 0,
    /// Finds a name in `a` sets of `with`, the inner one first. The descriptors are `LOCAL` or `WIDE_LOCAL`.
    WVAR(Count, Name; list) 0 0,
    /// `acc // top`. The right side comes first, because Nix evaluates it first.
    UPD(None) 1 0,
    /// `acc // {..}`, without an object for the right side.
    UPDL(Literal) 0 0,
    /// `{..} // acc`, without an object for the left side.
    LUPD(Literal) 0 0,
    /// `top ++ acc`.
    LCAT(None) 1 0,
    /// Joins `a` parts to a string.
    CATS(Count) 0 0,
    /// Joins `a` parts to a path. The first one is a path.
    CATP(Count) 0 0,
    /// `top + acc`. `top` comes from `PUSHS` with `part::FIRST`, or it is a constant.
    ADD(None) 1 0,
    SUB(Length) 1 0,
    MUL(Length) 1 0,
    DIV(Length) 1 0,
    /// Fails with "assertion … failed".
    FAIL(Assert) 0 0,
    /// Makes the code of a late body, then continues there.
    LATE(Late) 0 0,
    /// `acc` is `__overrides` of a `rec`, forced. Writes its values to the slots of the literal, whose descriptors are all
    /// `LOCAL`. `acc` = the set of the literal `// __overrides`.
    OVERRIDE(Literal) 0 0,
}

/// The words of an operation, from its first one.
#[inline]
pub(crate) fn length_of(word: u32) -> u32 {
    let operation = OPERATIONS[(word & 0xFF) as usize];
    1 + operation.operands.len() as u32 + if operation.list { word >> 8 } else { 0 }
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

/// The largest `a`.
pub const MAX_ARG: u32 = (1 << 24) - 1;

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

/// How to fill a slot, an item or an argument. The two low bits of a descriptor are its kind. `run` makes a thunk or a
/// function by a copy of the descriptor.
pub mod desc {
    use crate::heap::state;
    use crate::word::Kind;

    /// The cell of a slot: `slot:16 | depth:14 | LOCAL`.
    pub const LOCAL: u32 = 0;
    /// A new thunk. This is its state word.
    pub const THUNK: u32 = state::CODE;
    /// `index in consts:30 | CONST`.
    pub const CONST: u32 = 2;
    /// A new function. This is its header, `body:24 | FUNCTION:8`.
    pub const FUNCTION: u32 = Kind::Lambda as u32;
    /// The low byte of `index in descs:24 | WIDE_LOCAL:8`. The slot and the depth are there, because they do not fit in here.
    pub const WIDE_LOCAL: u32 = FUNCTION | 1 << 2;

    const _: () = assert!(THUNK == 1 && FUNCTION == 3);

    pub const MAX_LOCAL_DEPTH: u32 = (1 << 14) - 1;

    pub const fn local(slot: u32, depth: u32) -> u32 {
        slot << 16 | depth << 2 | LOCAL
    }

    pub const fn thunk(body: u32) -> u32 {
        body << 2 | THUNK
    }

    pub const fn constant(index: u32) -> u32 {
        index << 2 | CONST
    }

    pub const fn function(body: u32) -> u32 {
        body << 8 | FUNCTION
    }

    pub const fn wide_local(index: u32) -> u32 {
        index << 8 | WIDE_LOCAL
    }

    #[inline(always)]
    pub const fn is_thunk(descriptor: u32) -> bool {
        descriptor & 3 == THUNK
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Desc {
        Local { slot: u32, depth: u32 },
        WideLocal(u32),
        Constant(u32),
        Thunk(u32),
        Function(u32),
    }

    pub const fn read(descriptor: u32) -> Desc {
        match descriptor & 3 {
            LOCAL => Desc::Local { slot: descriptor >> 16, depth: (descriptor & 0xFFFF) >> 2 },
            THUNK => Desc::Thunk(descriptor >> 2),
            CONST => Desc::Constant(descriptor >> 2),
            _ if descriptor & 0xFF == FUNCTION => Desc::Function(descriptor >> 8),
            _ => Desc::WideLocal(descriptor >> 8),
        }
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
    /// The name that a function gets if the value is one, or `NONE`.
    pub name: Sym,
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
    /// The byte of the `with` in the text.
    pub at: u32,
}

/// A set pattern. Slot 0 of the frame is the argument, and slot `i + 1` has the name `names[i]`.
#[derive(Clone, Copy, Debug)]
pub struct Form {
    /// Sorted by symbol.
    pub names: &'static [Sym],
    /// A descriptor for each name, or `NONE`.
    pub defaults: &'static [u32],
    pub ellipsis: bool,
}

/// Where the names and the defaults of a `Form` lie in `Code::descs`.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct FormAt {
    names: u32,
    count: u32,
    ellipsis: bool,
}

/// The text that a unit comes from.
#[derive(Clone, Copy, Debug)]
pub struct UnitText {
    /// `NONE` for a body that the evaluator made itself. It has no positions.
    pub file: FileId,
    /// `NONE` for a file.
    pub late: u32,
    /// The scope around it. `Late` has the level of a late value, and a file has level 0.
    pub scope: u32,
    /// Whether the parser could leave long values out.
    pub leaves_out: bool,
}

/// The code of one file or of one late value. A late value has the body `Late::body`, too.
#[derive(Clone, Copy, Debug)]
pub struct Unit {
    /// The first of its words, bodies and sets, and of its entries in `lates`, `names` and `scopes`.
    pub pc: u32,
    pub body: BodyId,
    pub lit: LitId,
    pub late: u32,
    pub name: u32,
    pub scope: u32,
    pub pc_end: u32,
    pub lit_end: LitId,
    pub body_end: BodyId,
    pub late_end: u32,
    pub name_end: u32,
    pub scope_end: u32,
    pub of: UnitText,
    /// Another process has made it: see `image.rs`.
    pub is_loaded: bool,
    /// Whether a dynamic name in a selection can call a function.
    pub calls_for_names: bool,
    /// How many of the operators that `depth.rs` counts lie in each other, at most.
    pub operators: u32,
}

/// The numbers of the tables. `sys.rs` has their addresses.
pub mod table {
    pub use crate::sys::WORDS;
    pub const BODIES: usize = 0;
    pub const LITS: usize = 1;
    pub const CACHES: usize = 2;
    pub const DESCS: usize = 3;
    pub const CONSTS: usize = 4;
    pub const SCOPE_NAMES: usize = 6;
    pub const SCOPES: usize = 7;
    pub const LATES: usize = 8;
    pub const UNITS: usize = 9;
    pub const FORMS: usize = 10;
    pub const ASSERTS: usize = 11;
    pub const NAMES: usize = 12;
    pub const OBJECTS: usize = 13;
}

/// The number of the next entry in each table.
pub type Ends = [u32; TABLE_COUNT];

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

#[cfg(feature = "stats")]
pub const NO_OPERATION: u8 = u8::MAX;

/// No set has this shape.
pub const NEW_CACHE: u64 = u64::MAX;

/// The handle of one thread for the tables. See `room.rs`.
pub struct Code {
    pub words: FixedTable<u32, { table::WORDS }>,
    pub bodies: FixedTable<Body, { table::BODIES }>,
    pub lits: FixedTable<Lit, { table::LITS }>,
    pub caches: FixedTable<u64, { table::CACHES }>,
    pub descs: FixedTable<u32, { table::DESCS }>,
    pub consts: FixedTable<Word, { table::CONSTS }>,
    /// A symbol and its entry in `GenState::names`.
    pub scope_names: FixedTable<(Sym, u64), { table::SCOPE_NAMES }>,
    pub scopes: FixedTable<Scope, { table::SCOPES }>,
    pub lates: FixedTable<Late, { table::LATES }>,
    pub units: FixedTable<Unit, { table::UNITS }>,
    pub forms: FixedTable<FormAt, { table::FORMS }>,
    pub asserts: FixedTable<Assert, { table::ASSERTS }>,
    /// Only for functions with a name. `DYNAMIC` and an origin stand for the name that the attribute with this origin got last.
    pub names: FixedTable<(BodyId, Sym), { table::NAMES }>,
    /// The objects of `consts`. They lie outside of the heap, so their words can be in the code: a collection does not change them.
    pub objects: FixedTable<[u32; 2], { table::OBJECTS }>,
    pub(crate) blocks: Shared<Blocks>,
    /// The end of the units that are complete in the block of this thread.
    pub(crate) units_end: Arc<AtomicU32>,
    /// Whether there was never another thread, so all tables are for this one.
    pub(crate) is_alone: bool,
}

impl Code {
    /// The address of a `RET`. A control record can continue there.
    pub const RETURN: u32 = CODE_START as u32;

    /// `Region` keeps the memory for the tables.
    pub fn new() -> Code {
        let units_end = Arc::default();
        let mut code = Code::with(Shared::new(Blocks::new(&units_end)), units_end);
        let pc = code.push_words(&[operation(op::RET, 0)]);
        // The number 0 is for `state::FAILED`.
        code.bodies.push(Body { pc, ..Body::THUNK });
        code.scopes.push(Scope { parent: 0, level: 0, first: 0, end: 0, at: 0 });
        code
    }

    pub(crate) fn with(blocks: Shared<Blocks>, units_end: Arc<AtomicU32>) -> Code {
        Code {
            words: FixedTable::new("code area"),
            bodies: FixedTable::new("table of functions"),
            lits: FixedTable::new("table of sets"),
            caches: FixedTable::new("table of selections"),
            descs: FixedTable::new("table of descriptors"),
            consts: FixedTable::new("table of constants"),
            scope_names: FixedTable::new("table of names"),
            scopes: FixedTable::new("table of scopes"),
            lates: FixedTable::new("table of late values"),
            units: FixedTable::new("table of units"),
            forms: FixedTable::new("table of patterns"),
            asserts: FixedTable::new("table of asserts"),
            names: FixedTable::new("table of function names"),
            objects: FixedTable::new("table of texts and numbers"),
            blocks,
            units_end,
            is_alone: true,
        }
    }

    /// By the number of the table.
    pub(crate) fn cursors(&mut self) -> [&mut Cursor; TABLE_COUNT] {
        [
            &mut self.bodies.cursor,
            &mut self.lits.cursor,
            &mut self.caches.cursor,
            &mut self.descs.cursor,
            &mut self.consts.cursor,
            &mut self.words.cursor,
            &mut self.scope_names.cursor,
            &mut self.scopes.cursor,
            &mut self.lates.cursor,
            &mut self.units.cursor,
            &mut self.forms.cursor,
            &mut self.asserts.cursor,
            &mut self.names.cursor,
            &mut self.objects.cursor,
        ]
    }

    /// The number of the next entry in each table.
    pub fn ends(&self) -> Ends {
        [
            self.bodies.len(),
            self.lits.len(),
            self.caches.len(),
            self.descs.len(),
            self.consts.len(),
            self.words.len(),
            self.scope_names.len(),
            self.scopes.len(),
            self.lates.len(),
            self.units.len(),
            self.forms.len(),
            self.asserts.len(),
            self.names.len(),
            self.objects.len(),
        ]
    }

    /// The memory of all tables beside the code.
    pub fn table_bytes(&self) -> usize {
        let ends = self.all_ends();
        let read = self.bodies.bytes(ends[table::BODIES])
            + self.lits.bytes(ends[table::LITS])
            + self.caches.bytes(ends[table::CACHES])
            + self.descs.bytes(ends[table::DESCS])
            + self.consts.bytes(ends[table::CONSTS]);
        let scopes = self.scope_names.bytes(ends[table::SCOPE_NAMES]) + self.scopes.bytes(ends[table::SCOPES]);
        let units = self.lates.bytes(ends[table::LATES]) + self.units.bytes(ends[table::UNITS]);
        let others = self.forms.bytes(ends[table::FORMS]) + self.asserts.bytes(ends[table::ASSERTS]);
        let names = self.names.bytes(ends[table::NAMES]);
        read + scopes + units + others + names + self.objects.bytes(ends[table::OBJECTS])
    }

    /// The address of a word.
    pub(crate) fn address(number: u32) -> u32 {
        Code::RETURN + 4 * number
    }

    pub(crate) fn number_of_word(pc: u32) -> Option<u32> {
        pc.checked_sub(Code::RETURN).map(|bytes| bytes / 4)
    }

    /// The address of the next word.
    pub fn end(&self) -> u32 {
        Code::address(self.words.len())
    }

    /// The address of the first of the new words.
    pub fn push_words(&mut self, words: &[u32]) -> u32 {
        Code::address(self.words.extend(words))
    }

    /// The address comes from a thread that has written the word.
    pub fn word(&self, pc: u32) -> u32 {
        assert!((CODE_START..CODE_START + CODE_BYTES).contains(&whole_address(pc)) && pc & 3 == 0);
        unsafe { *at(pc) }
    }

    #[cfg(test)]
    pub(crate) fn change_word(&mut self, pc: u32, word: u32) {
        unsafe { *self.words.place((pc - Code::RETURN) / 4) = word };
    }

    #[inline(always)]
    pub fn body(&self, b: BodyId) -> Body {
        // SAFETY: a number of a body. Only `pc` can change.
        unsafe {
            let body = self.bodies.place(b);
            Body { pc: par::read(&raw const (*body).pc), ..*body }
        }
    }

    /// A string without a context or a path. If it does not fit, the unit is made again: see `is_over`.
    pub(crate) fn text_constant(&mut self, kind: Kind, bytes: &[u8]) -> Word {
        let Some(object) = self.objects.room(heap::text_words(bytes.len() as u32).div_ceil(2)) else { return NULL };
        unsafe { heap::fill_text(object.cast(), heap::header(kind, 0), bytes.len(), 0) }.copy_from_slice(bytes);
        heap::word_of(object.cast())
    }

    /// The same for an integer that needs 64 bits, or a float.
    pub(crate) fn wide_constant(&mut self, kind: Kind, bits: u64) -> Word {
        let Some(object) = self.objects.room(2) else { return NULL };
        unsafe { heap::fill_wide(object.cast(), kind, bits) };
        heap::word_of(object.cast())
    }

    pub fn push_body(&mut self, words: &[u32], body: Body) -> BodyId {
        let pc = self.push_words(words);
        let number = self.bodies.push(Body { pc, ..body });
        if par::is_on() && number >= par::MAX_BODIES {
            exit_full("table of functions");
        }
        number
    }

    /// Gives a late body its code, if no other thread was faster. The result is the code that it has then.
    pub fn place_late(&mut self, late: u32, pc: u32) -> u32 {
        let body = self.lates.get(late).body;
        let before = self.body(body).pc;
        if self.word(before) & 0xFF != op::LATE {
            return before;
        }
        // SAFETY: a field of the body. A reader that sees the address finds the code.
        unsafe { par::replace(&raw mut (*self.bodies.place(body)).pc, before, pc) }
    }

    pub fn push_late(&mut self, late: Late) -> BodyId {
        let body = self.bodies.len();
        let number = self.lates.push(Late { body, ..late });
        self.push_body(&[operation(op::LATE, number)], Body::THUNK)
    }

    pub fn push_form(&mut self, names: &[Sym], defaults: &[u32], ellipsis: bool) -> u32 {
        let first = self.descs.extend(names);
        self.descs.extend(defaults);
        self.forms.push(FormAt { names: first, count: names.len() as u32, ellipsis })
    }

    #[inline(always)]
    pub fn form(&self, number: u32) -> Form {
        let FormAt { names, count, ellipsis } = self.forms.get(number);
        Form { names: self.descs.part(names, count), defaults: self.descs.part(names + count, count), ellipsis }
    }

    // Searches for what a unit has.

    /// The bodies of a unit. The body of a late value comes last.
    pub(crate) fn bodies_of(&self, unit: u32) -> impl Iterator<Item = BodyId> {
        let Unit { body, body_end, of, .. } = self.units.get(unit);
        let own = if of.late == NONE { None } else { Some(self.lates.get(of.late).body) };
        (body..body_end).chain(own)
    }

    /// The values that the parser left out when it read the whole file, in the order of the text. None is inside of another one.
    /// There is an answer only for one thread alone.
    pub(crate) fn left_out_of(&self, file: FileId) -> &[Late] {
        let units = if self.is_alone { self.units.part(0, self.units.len()) } else { &[] };
        let whole = units.iter().find(|unit| unit.of.file == file && unit.of.late == NONE && unit.of.leaves_out);
        whole.map_or(&[], |unit| self.lates.part(unit.late, unit.late_end - unit.late))
    }

    /// The body that a code address belongs to.
    pub fn body_of(&self, pc: u32) -> Option<BodyId> {
        let unit = self.unit_of(pc)?;
        let start = self.units.get(unit).pc;
        let found = self.bodies_of(unit).filter(|&body| (start..=pc).contains(&self.body(body).pc));
        found.max_by_key(|&body| self.body(body).pc)
    }

    /// The late value that has this body.
    pub(crate) fn late_of(&self, b: BodyId) -> Option<u32> {
        let Unit { late, late_end, .. } = self.units.get(self.unit_of_body(b)?);
        let lates = self.lates.part(late, late_end - late);
        lates.binary_search_by_key(&b, |late| late.body).ok().map(|at| late + at as u32)
    }

    /// The code of a body in words. The number of words of the last operation is not checked.
    pub(crate) fn decode(&self, pc: u32) -> (Operation, u32, Vec<u32>) {
        let word = self.word(pc);
        let operation = OPERATIONS[(word & 0xFF) as usize];
        let list = if operation.list { (word >> 8) as usize } else { 0 };
        let count = (operation.operands.len() + list) as u32;
        (operation, word >> 8, (1..=count).map(|i| self.word(pc + 4 * i)).collect())
    }

    /// The operation at `pc` and the two that follow it in the code. `NO_OPERATION` stands for what lies after the end.
    #[cfg(feature = "stats")]
    pub fn operations_at(&self, mut pc: u32) -> [u8; 3] {
        let mut found = [NO_OPERATION; 3];
        for operation in &mut found {
            let (_, _, operands) = self.decode(pc);
            let word = self.word(pc);
            *operation = word as u8;
            pc += 4 * (1 + operands.len() as u32);
            if Code::ends_run(word) {
                break;
            }
        }
        found
    }

    /// Whether the operation at `pc` is the last one of a straight run.
    pub(crate) fn ends_run(word: u32) -> bool {
        matches!(word & 0xFF, op::RET | op::FAIL | op::LATE | op::JMP)
    }
}

/// See `heap::at`.
#[inline(always)]
pub(crate) fn at(pc: u32) -> *const u32 {
    whole_address(pc) as *const u32
}
