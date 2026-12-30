//! Adds the code of a tape to the tables.
//!
//! The order of a tape: the counts, the lists that the code uses by number, then the units, the one of the file first. Each unit
//! comes after the one that has its late value. `save.rs` writes the same.

use super::save::units_of;
use super::*;
use crate::code::desc::{self, Desc};
use crate::code::{self, *};
use crate::depth::MAX_OPERATORS;
use crate::dynamic_function::NAMED_LATER;
use crate::r#gen::entry;
use crate::heap::header;
use crate::pos::Pos;
use crate::sys::TABLE_COUNT;
use crate::verify::Subject;

pub(super) type Bad = &'static str;
type Result<T> = std::result::Result<T, Bad>;

pub(super) const WIDE_OBJECT: u32 = 1 << 31;
/// In place of the number of names: the scope is a `with`.
pub(super) const WITH: u32 = NONE;
/// The word of a constant that is the word of a global: its number in the list.
pub(super) const GLOBAL: Word = FIRST_THUNK;

/// The first word of a body.
pub(super) mod body {
    pub const ARITY: u32 = 7;
    pub const IN_HEAP: u32 = 1 << 3;
    pub const FORM: u32 = 1 << 4;
    pub const ELLIPSIS: u32 = 1 << 5;
    pub const NAME: u32 = 1 << 6;
    pub const LATE: u32 = 1 << 7;
}

/// Bits of a unit.
pub(super) mod unit {
    pub const LEAVES_OUT: u32 = 1;
    pub const CALLS_FOR_NAMES: u32 = 2;
    /// The first bit of `Unit::operators`.
    pub const OPERATORS: u32 = 8;
}

struct Tape<'t> {
    words: &'t [u32],
}

impl<'t> Tape<'t> {
    #[inline(always)]
    fn next(&mut self) -> Result<u32> {
        let (&first, rest) = self.words.split_first().ok_or("the tape is too short")?;
        self.words = rest;
        Ok(first)
    }

    #[inline(always)]
    fn take(&mut self, count: u32) -> Result<&'t [u32]> {
        let (taken, rest) = self.words.split_at_checked(count as usize).ok_or("the tape is too short")?;
        self.words = rest;
        Ok(taken)
    }

    /// `count` items of `size` words.
    fn items<const SIZE: usize>(&mut self, count: u32) -> Result<&'t [[u32; SIZE]]> {
        let words = count.checked_mul(SIZE as u32).ok_or("the tape is too short")?;
        Ok(self.take(words)?.as_chunks().0)
    }
}

#[inline(always)]
fn ensure(holds: bool, error: Bad) -> Result<()> {
    if holds { Ok(()) } else { Err(error) }
}

struct Loader<'v, 't> {
    vm: &'v mut Vm,
    tape: Tape<'t>,
    file: FileId,
    /// The size of the text.
    size: u32,
    /// Each symbol has a lower number.
    symbols: Sym,
    /// The ends of the tables before this file, and how many entries it adds.
    first: Ends,
    needs: Ends,
    objects: Vec<Word>,
    globals: Vec<Word>,
    shapes: Vec<ShapeId>,
    origins: Vec<OriginId>,
    wides: Range,
    caches: u32,
    units: Vec<Unit>,
    /// By body: its late value, if this has code. Else `NONE`.
    lates: Vec<u32>,
}

/// Entries of a table.
#[derive(Clone, Copy, Default)]
struct Range {
    first: u32,
    count: u32,
}

impl Range {
    #[inline(always)]
    fn at(self, number: u32) -> Result<u32> {
        if number < self.count { Ok(self.first + number) } else { Err("no such entry") }
    }
}

impl Vm {
    /// The body of the file. After an error, all is as before.
    pub(super) fn load(&mut self, file: FileId, tape: &[u32], symbols: Sym) -> Result<BodyId> {
        let mut tape = Tape { words: tape };
        let needs: Ends = *tape.take(TABLE_COUNT as u32)?.first_chunk().ok_or("no counts")?;
        // A descriptor of a function has 24 bits for the number of the body, and `WIDE_LOCAL` for its place.
        let is_small =
            |table: usize, most: u32| needs[table] <= most && self.code.all_ends()[table] <= most - needs[table];
        let fits = [table::BODIES, table::LITS, table::DESCS, table::LATES, table::ASSERTS]
            .map(|table| is_small(table, MAX_ARG));
        ensure(fits == [true; 5], "too many entries")?;
        ensure(self.has_room_for_bodies(needs[table::BODIES]), "too many bodies")?;
        let result = self.in_block_for(&needs, |vm, first| {
            let made = Loader::new(vm, tape, file, symbols, *first, needs).run();
            if made.is_err() {
                vm.code.roll_back(first);
            }
            made
        });
        if COMPARES.load(Relaxed)
            && let Ok(body) = result
        {
            units_of(&self.code, body).into_iter().for_each(|unit| _ = self.compile_again(unit, |_, _| {}));
        }
        result
    }
}

impl<'v, 't> Loader<'v, 't> {
    fn new(vm: &'v mut Vm, tape: Tape<'t>, file: FileId, symbols: Sym, first: Ends, needs: Ends) -> Loader<'v, 't> {
        let size = vm.files.text(file).len() as u32;
        Loader {
            vm,
            tape,
            file,
            size,
            symbols,
            first,
            needs,
            objects: Vec::new(),
            globals: Vec::new(),
            shapes: Vec::new(),
            origins: Vec::new(),
            wides: Range::default(),
            caches: 0,
            units: Vec::new(),
            lates: Vec::new(),
        }
    }

    fn run(mut self) -> Result<BodyId> {
        self.lists()?;
        ensure(self.needs[table::UNITS] != 0, "no code")?;
        for number in 0..self.needs[table::UNITS] {
            self.unit(number)?;
        }
        ensure(self.tape.words.is_empty(), "the tape is too long")?;
        let Loader { vm, first, needs, units, .. } = self;
        let ends = vm.code.ends();
        let made: Ends = std::array::from_fn(|table| ends[table] - first[table]);
        // `end_units` adds the units.
        let expected: Ends = std::array::from_fn(|table| if table == table::UNITS { 0 } else { needs[table] });
        ensure(!vm.code.is_over() && made == expected, "the counts are wrong")?;
        let root = units[0].body_end - 1;
        let subject = Subject {
            root,
            start: vm.code.body(root).pc,
            around: 0,
            bodies: first[table::BODIES]..ends[table::BODIES],
            words: Code::address(first[table::WORDS])..vm.code.end(),
            lates: &self.lates,
            // Each slot of real code has a descriptor or a name.
            most_slots: needs[table::WORDS] as usize + needs[table::DESCS] as usize + 8 * needs[table::BODIES] as usize,
        };
        vm.code.verify(&subject, ends, &vm.heap, &vm.shapes).map_err(|_| "wrong code")?;
        vm.code.end_units(&units);
        Ok(root)
    }

    fn mine(&self, table: usize) -> Range {
        Range { first: self.first[table], count: self.needs[table] }
    }

    #[inline(always)]
    fn symbol(&self, symbol: u32) -> Result<Sym> {
        if symbol < self.symbols { Ok(symbol) } else { Err("no such symbol") }
    }

    /// The name of a function, if there is one.
    fn name(&self, name: u32) -> Result<Sym> {
        if name == NONE || name == NAMED_LATER { Ok(name) } else { self.symbol(name) }
    }

    /// A place in the text.
    fn place(&self, at: u32) -> Result<u32> {
        if at < self.size { Ok(at) } else { Err("no such place in the text") }
    }

    /// The number in the table of a scope of the file. 0 is no scope.
    fn scope(&self, scope: u32) -> Result<u32> {
        if scope == 0 { Ok(0) } else { self.mine(table::SCOPES).at(scope - 1) }
    }

    // ---- The lists ----

    fn lists(&mut self) -> Result<()> {
        for _ in 0..self.tape.next()? {
            let word = self.object()?;
            self.objects.push(word);
        }
        let count = self.tape.next()?;
        for &name in self.tape.take(count)? {
            let word = self.vm.generator.global(self.symbol(name)?).ok_or("no such global")?;
            self.globals.push(word);
        }
        for &word in self.tape.take(self.needs[table::CONSTS])? {
            let word = self.constant(word)?;
            self.vm.code.consts.push(word);
        }
        let count = self.tape.next()?;
        let wides = self.tape.items::<2>(count)?;
        self.wides = Range { first: self.vm.code.descs.extend(wides.as_flattened()), count };
        for _ in 0..self.tape.next()? {
            let count = self.tape.next()?;
            let names = self.tape.take(count)?;
            ensure(names.is_sorted_by(|a, b| a < b), "names that are not sorted")?;
            ensure(names.last().is_none_or(|&last| last < self.symbols), "no such symbol")?;
            self.shapes.push(self.vm.shapes.intern(names));
        }
        let count = self.tape.next()?;
        for &[at, may_be_function] in self.tape.items(count)? {
            let at = Pos { file: self.file, byte: self.place(at)? };
            let origin = self.vm.origins.dynamic(at, may_be_function != 0);
            ensure(origin <= MAX_ARG, "too many origins")?;
            self.origins.push(origin);
        }
        for &[at, scope, level] in self.tape.items(self.needs[table::ASSERTS])? {
            let (at, scope) = (self.place(at)?, self.scope(scope)?);
            self.vm.code.asserts.push(Assert { file: self.file, at, scope, level });
        }
        self.lates.resize(self.needs[table::BODIES] as usize, NONE);
        Ok(())
    }

    fn object(&mut self) -> Result<Word> {
        let first = self.tape.next()?;
        let size = first & !WIDE_OBJECT;
        if first & WIDE_OBJECT != 0 {
            let kind = if size == Kind::Float as u32 { Kind::Float } else { Kind::Big };
            let bits = self.tape.take(2)?;
            return Ok(self.vm.code.wide_constant(kind, bits[0] as u64 | (bits[1] as u64) << 32));
        }
        let kind = if self.tape.next()? == Kind::Path as u32 { Kind::Path } else { Kind::Str };
        let text = bytes_of(self.tape.take(size.div_ceil(4))?);
        Ok(self.vm.code.text_constant(kind, &text[..size as usize]))
    }

    /// The word of a constant.
    #[inline(always)]
    fn constant(&self, word: u32) -> Result<Word> {
        const LAST_BUILTIN: Word = FIRST_BUILTIN + crate::builtins::BUILTINS.len() as u32;
        match word {
            FIRST_INT.. | NULL | FALSE | TRUE | EMPTY_LIST | EMPTY_SET | FIRST_BUILTIN..LAST_BUILTIN => Ok(word),
            FIRST_SYMBOL.. => self.symbol(word_sym(word)).map(sym_word),
            GLOBAL.. => self.globals.get((word - GLOBAL) as usize).copied().ok_or("no such global"),
            _ => self.objects.get(word as usize).copied().ok_or("no such object"),
        }
    }

    // ---- The units ----

    fn unit(&mut self, number: u32) -> Result<()> {
        let &[late, scopes, lits, bodies, flags] = self.tape.take(5)?.first_chunk().ok_or("no unit")?;
        let operators = flags >> unit::OPERATORS;
        ensure(operators <= MAX_OPERATORS, "too many operators")?;
        self.vm.code.note_operators(operators);
        let ends = self.vm.code.ends();
        let bodies = Range { first: ends[table::BODIES], count: bodies };
        let lits = Range { first: ends[table::LITS], count: lits };
        for _ in 0..scopes {
            self.add_scope()?;
        }
        for _ in 0..lits.count {
            self.literal(bodies)?;
        }
        for i in 0..bodies.count {
            self.body(bodies, i, lits)?;
        }
        let start = if number == 0 {
            // The body of a file is a thunk.
            ensure(late == NONE && bodies.count != 0, "no file")?;
            ensure(self.vm.code.body(self.vm.code.bodies.len() - 1).arity == 0, "a file that is a function")?;
            None
        } else {
            let late =
                Range { count: ends[table::LATES] - self.first[table::LATES], ..self.mine(table::LATES) }.at(late)?;
            let pc = self.code(bodies, lits)?;
            let body = self.vm.code.lates.get(late).body;
            let place = self.lates.get_mut(body.wrapping_sub(self.first[table::BODIES]) as usize);
            let place = place.filter(|place| **place == NONE).ok_or("two units for one late value")?;
            *place = late;
            // SAFETY: a body of this file, and no other thread knows it.
            unsafe { (*self.vm.code.bodies.place(body)).pc = pc };
            Some(late)
        };
        let code = &self.vm.code;
        let of = UnitText {
            file: self.file,
            late: start.unwrap_or(NONE),
            scope: start.map_or(0, |late| code.lates.get(late).scope),
            leaves_out: flags & unit::LEAVES_OUT != 0,
        };
        self.units.push(Unit {
            pc: Code::address(ends[table::WORDS]),
            body: bodies.first,
            lit: lits.first,
            late: ends[table::LATES],
            name: ends[table::NAMES],
            scope: ends[table::SCOPES],
            pc_end: code.end(),
            lit_end: code.lits.len(),
            body_end: code.bodies.len(),
            late_end: code.lates.len(),
            name_end: code.names.len(),
            scope_end: code.scopes.len(),
            of,
            is_loaded: true,
            calls_for_names: flags & unit::CALLS_FOR_NAMES != 0,
            operators,
        });
        Ok(())
    }

    fn add_scope(&mut self) -> Result<()> {
        let &[parent, level, count, at] = self.tape.take(4)?.first_chunk().ok_or("no scope")?;
        let parent = self.scope(parent)?;
        ensure(parent < self.vm.code.scopes.len(), "a scope inside of a later one")?;
        let scope = if count == WITH {
            Scope { parent, level, first: NONE, end: self.tape.next()?, at: self.place(at)? }
        } else {
            let first = self.vm.code.scope_names.len();
            for &[name, level, slot] in self.tape.items(count)? {
                ensure(level < 1 << 30 && slot <= MAX_FRAME, "no such slot")?;
                self.vm.code.scope_names.push((self.symbol(name)?, entry::local(level, slot, true)));
            }
            Scope { parent, level, first, end: self.vm.code.scope_names.len(), at: 0 }
        };
        self.vm.code.scopes.push(scope);
        Ok(())
    }

    fn literal(&mut self, bodies: Range) -> Result<()> {
        let first = self.tape.next()?;
        let shape = *self.shapes.get(first as usize >> 1).ok_or("no such shape")?;
        let n = self.vm.shapes.size(shape);
        let desc = self.vm.code.descs.len();
        for &descriptor in self.tape.take(n)? {
            let descriptor = self.descriptor(descriptor, bodies)?;
            self.vm.code.descs.push(descriptor);
        }
        let number = self.vm.code.lits.len();
        let origin = if first & 1 != 0 { self.vm.origins.literal(number) } else { 0 };
        self.vm.code.lits.push(Lit { shape, n, desc, origin });
        Ok(())
    }

    #[inline(always)]
    fn descriptor(&self, descriptor: u32, bodies: Range) -> Result<u32> {
        Ok(match desc::read(descriptor) {
            Desc::Local { .. } => descriptor,
            Desc::Thunk(body) => desc::thunk(bodies.at(body)?),
            Desc::Function(body) => desc::function(bodies.at(body)?),
            Desc::Constant(constant) => desc::constant(self.mine(table::CONSTS).at(constant)?),
            Desc::WideLocal(place) => {
                let Range { first, count } = self.wides;
                ensure(descriptor & 0xFF == desc::WIDE_LOCAL && place < count, "no such descriptor")?;
                desc::wide_local(first + 2 * place)
            }
        })
    }

    fn body(&mut self, bodies: Range, i: u32, lits: Range) -> Result<()> {
        let bits = self.tape.next()?;
        ensure(self.vm.code.bodies.len() == bodies.first + i, "the counts are wrong")?;
        if bits == body::LATE {
            let &[start, end, scope, level, name] = self.tape.take(5)?.first_chunk().ok_or("no late value")?;
            ensure(start < end && end <= self.size, "no such place in the text")?;
            let (scope, name) = (self.scope(scope)?, self.name(name)?);
            self.vm.code.push_late(Late { file: self.file, start, end, scope, level, name, body: 0 });
            return Ok(());
        }
        let arity = (bits & body::ARITY) as u16;
        let mut made = Body { arity, in_heap: (bits & body::IN_HEAP != 0) as u16, ..Body::THUNK };
        if arity != 0 {
            let slots = self.tape.next()?;
            ensure(slots <= MAX_FRAME, "a frame that is too large")?;
            made.header = header(Kind::Frame, slots);
        }
        let name = if bits & body::NAME != 0 { self.tape.next()? } else { NONE };
        let name = self.name(name)?;
        ensure(name == NONE || arity != 0, "a thunk with a name")?;
        if bits & body::FORM != 0 {
            made.form = self.form(bits & body::ELLIPSIS != 0, bodies)?;
        }
        made.pc = self.code(bodies, lits)?;
        let number = self.vm.code.bodies.push(made);
        if name != NONE {
            self.vm.code.names.push((number, name));
        }
        Ok(())
    }

    fn form(&mut self, ellipsis: bool, bodies: Range) -> Result<u32> {
        let count = self.tape.next()?;
        let names = self.tape.take(count)?;
        // `verify.rs` checks the order.
        ensure(names.iter().all(|&name| name < self.symbols), "no such symbol")?;
        let mut defaults = self.tape.take(count)?.to_vec();
        for default in defaults.iter_mut().filter(|default| **default != NONE) {
            *default = self.descriptor(*default, bodies)?;
        }
        Ok(self.vm.code.push_form(names, &defaults, ellipsis))
    }

    /// The address of the code. `verify.rs` checks its last operation.
    fn code(&mut self, bodies: Range, lits: Range) -> Result<u32> {
        let count = self.tape.next()?;
        let from = self.tape.take(count)?;
        let pc = self.vm.code.end();
        let to = self.vm.code.words.room(from.len()).ok_or("the counts are wrong")?;
        // SAFETY: new words, which nobody else knows.
        let to = unsafe { std::slice::from_raw_parts_mut(to, from.len()) };
        let mut at = 0;
        while let Some(&word) = from.get(at) {
            let (number, a) = (word & 0xFF, word >> 8);
            let operation = OPERATIONS.get(number as usize).ok_or("no such operation")?;
            let fixed = 1 + operation.operands.len();
            let length = fixed + if operation.list { a as usize } else { 0 };
            ensure(length <= from.len() - at, "an operation without its operands")?;
            let a = match operation.arg {
                Arg::Literal => lits.at(a)?,
                Arg::Assert => self.mine(table::ASSERTS).at(a)?,
                Arg::Origin => *self.origins.get(a as usize).ok_or("no such origin")?,
                Arg::Late => return Err("LATE inside of a body"),
                _ => a,
            };
            to[at] = code::operation(number, a);
            for (i, operand) in operation.operands.iter().enumerate() {
                let word = from[at + 1 + i];
                to[at + 1 + i] = match operand {
                    Operand::Word => self.constant(word)?,
                    Operand::Name => self.symbol(word)?,
                    Operand::Cache => self.cache()?,
                    Operand::Desc => self.descriptor(word, bodies)?,
                    Operand::Slot | Operand::Depth | Operand::Length | Operand::Together => word,
                };
            }
            for i in at + fixed..at + length {
                to[i] = self.descriptor(from[i], bodies)?;
            }
            at += length;
        }
        Ok(pc)
    }

    fn cache(&mut self) -> Result<u32> {
        let cache = self.mine(table::CACHES).at(self.caches)?;
        self.caches += 1;
        self.vm.code.caches.push(NEW_CACHE);
        Ok(cache)
    }
}
