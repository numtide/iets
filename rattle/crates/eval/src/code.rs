//! The code of the machine, and the tables beside it.
//!
//! An operation is a word `operation:8 | a:24`, then its operand words. A jump distance is in words, from the operation
//! word forward. There is one accumulator, `acc`. "Force" means that `acc` is a value word when the next operation starts.
//! `top` is the top of the operand stack. All operations that use it remove it.
//!
//! A `pc` is the address of a word. The code lies below 4 GiB, so it has 32 bits.

use crate::heap;
use crate::par;
use crate::sys::{CODE_BYTES, CODE_START, FixedTable, exit_full};
use crate::table::{NumberMap, Table};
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
    ADYN(Origin, Desc) 1 0,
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
#[derive(Clone, Debug)]
pub struct Form {
    /// Sorted by symbol.
    pub names: Vec<Sym>,
    /// A descriptor for each name, or `NONE`.
    pub defaults: Vec<u32>,
    pub ellipsis: bool,
}

/// The code of one file or of one late value. Its code, bodies and sets are those from here to the next unit. A late value
/// has the body `Late::body`, too.
#[derive(Clone, Copy, Debug)]
pub struct Unit {
    pub pc: u32,
    pub body: BodyId,
    pub lit: LitId,
    pub file: FileId,
    /// `NONE` for a file.
    pub late: u32,
    /// The scope around it. `Late` has the level of a late value, and a file has level 0.
    pub scope: u32,
    /// Whether the parser could leave long values out.
    pub leaves_out: bool,
    /// Whether a dynamic name in a selection can call a function.
    pub calls_for_names: bool,
}

/// The number of entries in each table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ends {
    pub pc: u32,
    pub body: BodyId,
    pub desc: u32,
    pub lit: LitId,
    pub cache: u32,
    pub constant: u32,
    pub scope: u32,
    pub scope_name: u32,
    pub late: u32,
    pub form: u32,
    pub assert: u32,
    pub name: u32,
    /// See `Code::first_constant`.
    pub object: u32,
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

#[cfg(feature = "stats")]
pub const NO_OPERATION: u8 = u8::MAX;

/// No set has this shape.
pub const NEW_CACHE: u64 = u64::MAX;

pub struct Code {
    next: usize,
    /// The first address of the constants. They fill the area from its end.
    first_constant: usize,
    pub bodies: FixedTable<Body, 0>,
    pub lits: FixedTable<Lit, 1>,
    pub caches: FixedTable<u64, 2>,
    pub descs: FixedTable<u32, 3>,
    pub consts: FixedTable<Word, 4>,
    pub scopes: Table<Scope>,
    /// A symbol and its entry in `GenState::names`.
    pub scope_names: Table<(Sym, u64)>,
    pub lates: Table<Late>,
    pub forms: Table<Form>,
    pub units: Table<Unit>,
    pub asserts: Table<Assert>,
    /// By body number, only for functions with a name. `DYNAMIC` and an origin stand for the name that the attribute with
    /// this origin got last.
    pub names: Table<(BodyId, Sym)>,
    /// The last name of each function that is the value of a dynamic name, by the body of its thunk.
    pub(crate) later_names: NumberMap,
}

impl Code {
    /// The address of a `RET`. A control record can continue there.
    pub const RETURN: u32 = CODE_START as u32;

    /// `Region` keeps the memory for the words.
    pub fn new() -> Code {
        let mut code = Code {
            next: CODE_START,
            first_constant: CODE_START + CODE_BYTES,
            bodies: FixedTable::new("table of functions"),
            lits: FixedTable::new("table of sets"),
            caches: FixedTable::new("table of selections"),
            descs: FixedTable::new("table of descriptors"),
            consts: FixedTable::new("table of constants"),
            scopes: Table::new("table of scopes", 1 << 24),
            scope_names: Table::new("table of names", 1 << 26),
            lates: Table::new("table of late values", 1 << 24),
            forms: Table::shared("table of patterns", 1 << 22, 1 << 8),
            units: Table::shared("table of units", 1 << 24, 1 << 8),
            asserts: Table::shared("table of asserts", 1 << 24, 1 << 8),
            names: Table::shared("table of function names", 1 << 24, 1 << 8),
            later_names: NumberMap::new(1 << 8),
        };
        let pc = code.push_words(&[operation(op::RET, 0)]);
        // The number 0 is for `state::FAILED`.
        code.bodies.push(Body { pc, ..Body::THUNK });
        code.scopes.push(Scope { parent: 0, level: 0, first: 0, end: 0, at: 0 });
        code
    }

    /// The address of the first of the new words.
    pub fn push_words(&mut self, words: &[u32]) -> u32 {
        let pc = self.next;
        if self.first_constant - pc < words.len() * 4 {
            exit_full("code area");
        }
        self.next += words.len() * 4;
        unsafe { std::slice::from_raw_parts_mut(at(pc as u32) as *mut u32, words.len()) }.copy_from_slice(words);
        pc as u32
    }

    /// Room for an object that is a constant. It lies outside of the heap, so its word can be in the code: a collection does not
    /// change that.
    fn new_constant(&mut self, words: usize) -> *mut u32 {
        let bytes = words.next_multiple_of(2) * 4;
        if self.first_constant - self.next < bytes {
            exit_full("code area");
        }
        self.first_constant -= bytes;
        at(self.first_constant as u32) as *mut u32
    }

    #[cfg(test)]
    pub(crate) fn is_constant(&self, w: Word) -> bool {
        (self.first_constant..CODE_START + CODE_BYTES).contains(&heap::at(w).addr())
    }

    /// A string without a context or a path.
    pub(crate) fn text_constant(&mut self, kind: Kind, bytes: &[u8]) -> Word {
        assert!(bytes.len() < CODE_BYTES, "a text of a file");
        let object = self.new_constant(heap::text_words(bytes.len() as u32));
        unsafe { heap::fill_text(object, heap::header(kind, 0), bytes.len(), 0) }.copy_from_slice(bytes);
        heap::word_of(object)
    }

    /// An integer that needs 64 bits, or a float.
    pub(crate) fn wide_constant(&mut self, kind: Kind, bits: u64) -> Word {
        let object = self.new_constant(4);
        unsafe { heap::fill_wide(object, kind, bits) };
        heap::word_of(object)
    }

    /// The address of the next word.
    pub fn end(&self) -> u32 {
        self.next as u32
    }

    /// The number of words.
    pub fn len(&self) -> usize {
        (self.next - CODE_START) / 4
    }

    /// The address comes from a thread that has written the word.
    pub fn word(&self, pc: u32) -> u32 {
        assert!((CODE_START..CODE_START + CODE_BYTES).contains(&(pc as usize)) && pc & 3 == 0);
        unsafe { *at(pc) }
    }

    #[cfg(test)]
    pub(crate) fn change_word(&mut self, pc: u32, word: u32) {
        assert!((CODE_START..self.next).contains(&(pc as usize)) && pc & 3 == 0);
        unsafe { *(at(pc) as *mut u32) = word };
    }

    #[inline(always)]
    pub fn body(&self, b: BodyId) -> Body {
        // SAFETY: a number of a body. Only `pc` can change.
        unsafe {
            let body = self.bodies.place(b);
            Body { pc: par::read(&raw const (*body).pc), ..*body }
        }
    }

    pub fn push_body(&mut self, words: &[u32], body: Body) -> BodyId {
        let pc = self.push_words(words);
        let number = self.bodies.push(Body { pc, ..body });
        if par::is_on() && number >= par::MAX_BODIES {
            exit_full("table of functions");
        }
        number
    }

    /// Gives a late body its code.
    pub fn place_late(&mut self, late: u32, words: &[u32]) -> u32 {
        let pc = self.push_words(words);
        let body = self.bodies.place(self.lates.get(late).body);
        // SAFETY: a field of the body. A reader that sees the address finds the code.
        unsafe { par::publish(&raw mut (*body).pc, pc) };
        pc
    }

    pub fn push_late(&mut self, late: Late) -> BodyId {
        let body = self.bodies.len();
        let number = self.lates.push(Late { body, ..late });
        self.push_body(&[operation(op::LATE, number)], Body::THUNK)
    }

    /// The memory of the tables beside the code.
    pub fn table_bytes(&self) -> usize {
        let forms =
            self.forms.all().iter().map(|form| (form.names.len() + form.defaults.len()) * 4 + size_of::<Form>());
        let lists = self.units.bytes() + self.asserts.bytes() + self.names.bytes();
        let code = self.bodies.bytes() + self.descs.bytes() + self.lits.bytes() + self.caches.bytes();
        let scopes = self.consts.bytes() + self.scopes.bytes() + self.scope_names.bytes() + self.lates.bytes();
        forms.sum::<usize>() + lists + code + scopes
    }

    // The next functions search in a table, so they are for a thread that has the lock.

    /// The number of the unit that a code address belongs to.
    pub fn unit_of(&self, pc: u32) -> Option<u32> {
        self.last_unit(|unit| unit.pc <= pc)
    }

    /// The last unit that starts before something. `is_before` is false from some unit on.
    pub(crate) fn last_unit(&self, is_before: impl Fn(&Unit) -> bool) -> Option<u32> {
        (self.units.all().partition_point(is_before) as u32).checked_sub(1)
    }

    /// The bodies of a unit. The body of a late value comes last.
    pub(crate) fn bodies_of(&self, unit: u32) -> impl Iterator<Item = BodyId> {
        let Unit { body, late, .. } = self.units[unit as usize];
        let end = self.units.all().get(unit as usize + 1).map_or(self.bodies.len(), |next| next.body);
        let own = if late == NONE { None } else { Some(self.lates.get(late).body) };
        (body..end).chain(own)
    }

    /// The late value that has this body.
    pub(crate) fn late_of(&self, b: BodyId) -> Option<u32> {
        self.lates.all().binary_search_by_key(&b, |late| late.body).ok().map(|at| at as u32)
    }

    /// The body that a code address belongs to.
    pub fn body_of(&self, pc: u32) -> Option<BodyId> {
        let unit = self.unit_of(pc)?;
        let start = self.units[unit as usize].pc;
        let found = self.bodies_of(unit).filter(|&body| (start..=pc).contains(&self.body(body).pc));
        found.max_by_key(|&body| self.body(body).pc)
    }

    pub fn ends(&self) -> Ends {
        Ends {
            pc: self.end(),
            body: self.bodies.len(),
            desc: self.descs.len(),
            lit: self.lits.len(),
            cache: self.caches.len(),
            constant: self.consts.len(),
            scope: self.scopes.len(),
            scope_name: self.scope_names.len(),
            late: self.lates.len(),
            form: self.forms.len(),
            assert: self.asserts.len(),
            name: self.names.len(),
            object: (CODE_START + CODE_BYTES - self.first_constant) as u32,
        }
    }

    /// Drops everything that was made after `ends`. Nobody may have run it.
    pub(crate) fn roll_back(&mut self, ends: &Ends) {
        self.next = ends.pc as usize;
        self.bodies.truncate(ends.body);
        self.descs.truncate(ends.desc);
        self.lits.truncate(ends.lit);
        self.caches.truncate(ends.cache);
        self.consts.truncate(ends.constant);
        self.scopes.truncate(ends.scope);
        self.scope_names.truncate(ends.scope_name);
        self.lates.truncate(ends.late);
        self.forms.truncate(ends.form);
        self.asserts.truncate(ends.assert);
        self.names.truncate(ends.name);
        self.first_constant = CODE_START + CODE_BYTES - ends.object as usize;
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
