//! Makes code from a tree.
//!
//! A function has one frame. The slots of a `let`, a `rec` or a `with` in its body lie in the same frame. A thunk has no
//! frame, so it starts one with `ENTER` if it needs slots. A slot is filled once: slot numbers are not used again.
//!
//! The same text and the same scope must give the same code, because `recompile` depends on it.

use crate::ahead::{Pace, for_others};
use crate::code::desc::Desc;
use crate::code::*;
use crate::depth::MAX_OPERATORS;
use crate::dynamic_function::NAMED_LATER;
use crate::error::Msg;
use crate::heap::{Heap, header};
use crate::lex::{Lexer, class, is_class};
use crate::origin::Origins;
use crate::padded::Padded;
use crate::par;
use crate::parse::*;
use crate::pos::{Lines, Pos};
use crate::set::SMALL_LITERAL;
use crate::shape::Shapes;
use crate::source::{
    DynamicName, SELECTING, Trail, UnitSource, WHOLE_SET, interpolation_of, position_of, selection_text, start_of,
};
use crate::sym::{self, Syms};
use crate::sys::NameTable;
use crate::table::{NumberMap, Spare, pair};
use crate::vm::Vm;
use crate::word::*;

/// What a name means now, in `GenState::names`.
pub(crate) mod entry {
    pub const UNKNOWN: u64 = 0;
    /// With a word in the low half.
    pub const CONSTANT: u64 = 1 << 63;
    /// A constant that Nix defines. An operator such as `-` is a call if its name does not have this bit.
    pub const BUILTIN: u64 = 1 << 62;

    /// The level of the first frame is 1, so no local is `UNKNOWN`. `ready`: the slot is surely filled.
    pub const fn local(level: u32, slot: u32, ready: bool) -> u64 {
        (level as u64) << 32 | (slot as u64) << 1 | ready as u64
    }
}

/// The level and the slot of an entry of a scope, if it is not a constant.
pub(crate) fn slot_of_name(entry: u64) -> Option<(u32, u32)> {
    if entry & entry::CONSTANT != 0 { None } else { Some(((entry >> 32) as u32, entry as u32 >> 1)) }
}

/// A literal with this many names makes its cells when somebody reads them. Of the packages in Nixpkgs, few are read.
const LARGE_LITERAL: u32 = 1024;

/// At most this many arguments go to one frame, for `a: b: c: …`.
pub(crate) const MAX_ARITY: u16 = 6;
/// A larger frame could jump over the guard at the end of the operand stack.
pub(crate) const MAX_STACK_FRAME: u32 = 0xFFFF;

/// The fields of `Vm` for this module.
pub struct GenState {
    /// By symbol.
    names: NameTable,
    /// The index in `Code::consts` of a word.
    consts: NumberMap,
    words: Vec<u32>,
    /// `names` has the names of this scope now.
    scope: u32,
    /// Their old entries, in the order of the changes.
    outer: Vec<(Sym, u64)>,
    /// The inner one last, with the byte of the `with`.
    withs: Vec<(Local, u32)>,
    sources: Vec<SourceAt>,
    /// For descriptors, and for names with their descriptors.
    descs: Spare<u32>,
    pairs: Spare<(Sym, u32)>,
    /// For the names of a `rec` or a `let`.
    bindings: Spare<(Binding, u32)>,
    /// For `push_literal`.
    literal_names: Vec<Sym>,
    /// The names of all files, with their entries.
    globals: Vec<(Sym, u64)>,
    /// See `Unit::calls_for_names`.
    calls_for_names: bool,
    /// See `Unit::operators`.
    operators: u32,
    /// The ends of the tables before the last unit.
    pub(crate) first: Ends,
}

/// What each thread has of its own for this module. See `team::Caches`.
#[derive(Default)]
pub(crate) struct Parser {
    tree: Option<Box<Tree>>,
    /// The positions of the units that somebody asked for last.
    pub known_units: Vec<UnitSource>,
}

impl Parser {
    pub fn new() -> Parser {
        Parser { tree: Some(Box::new(Tree::new())), known_units: Vec::new() }
    }
}

impl GenState {
    /// For the main thread.
    pub fn new() -> std::io::Result<GenState> {
        Ok(GenState::with(NameTable::of_thread(0)?, 1 << 14))
    }

    /// `consts` is the size of the table of constants.
    fn with(names: NameTable, consts: usize) -> GenState {
        GenState {
            names,
            consts: NumberMap::small(consts),
            words: Vec::new(),
            scope: 0,
            outer: Vec::new(),
            withs: Vec::new(),
            sources: Vec::new(),
            descs: Spare::default(),
            pairs: Spare::default(),
            bindings: Spare::default(),
            literal_names: Vec::new(),
            globals: Vec::new(),
            calls_for_names: false,
            operators: 0,
            first: Ends::default(),
        }
    }

    /// For a helper thread.
    pub fn again(&self, helper: u32) -> std::io::Result<GenState> {
        let mut state = GenState::with(NameTable::of_thread(helper)?, 1 << 10);
        state.globals.clone_from(&self.globals);
        for &(name, entry) in &self.globals {
            state.names[name] = entry;
        }
        Ok(state)
    }

    pub fn bytes(&self) -> usize {
        self.consts.bytes()
    }

    /// Defines a name for all files.
    pub fn define(&mut self, name: Sym, value: Word) {
        let entry = entry::CONSTANT | entry::BUILTIN | value as u64;
        self.names[name] = entry;
        self.globals.retain(|global| global.0 != name);
        self.globals.push((name, entry));
    }

    /// The names that `define` got, with their words.
    pub(crate) fn globals(&self) -> impl Iterator<Item = (Sym, Word)> {
        self.globals.iter().map(|&(name, entry)| (name, entry as Word))
    }

    /// The word that `define` got for this name.
    pub(crate) fn global(&self, name: Sym) -> Option<Word> {
        self.globals().find(|global| global.0 == name).map(|global| global.1)
    }

    /// The names that `define` got, by symbol.
    pub fn global_names(&self) -> Vec<Sym> {
        let mut names: Vec<Sym> = self.globals.iter().map(|global| global.0).collect();
        names.sort_unstable();
        names
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Local {
    level: u32,
    slot: u32,
}

/// Where the set of an `inherit (e)` is.
#[derive(Clone, Copy)]
enum SourceAt {
    Slot(Local),
    Constant(Word),
}

enum Meaning {
    Constant(Word),
    Local {
        at: Local,
        ready: bool,
    },
    /// Only a `with` can have it.
    With,
    Unknown,
}

/// The error is in `Gen::error`.
struct Bad;

type Result<T> = std::result::Result<T, Bad>;

struct Gen<'v> {
    syms: &'v Syms,
    heap: &'v mut Heap,
    shapes: &'v mut Shapes,
    origins: &'v mut Origins,
    code: &'v mut Code,
    state: &'v mut GenState,
    tree: &'v Tree,
    file: FileId,
    text: Padded<'static>,
    /// The path of the file, or something that is no path for the text of `-E`.
    path: &'static [u8],
    is_in_file: bool,
    /// The code of the bodies that are not complete, one after the other.
    words: Vec<u32>,
    level: u32,
    scope: u32,
    /// How many slots the frame of this body has in use.
    slots: u32,
    /// This body has a frame of its own.
    has_frame: bool,
    /// The position of the next operations. Only a trail reads it.
    at: u32,
    /// `None` when it makes new code.
    trail: Option<Box<Trail>>,
    /// How many operators are around the next operation of this body, of those that `depth.rs` counts.
    operators: u32,
    error: Option<SyntaxError>,
    /// An operation got a number above `MAX_ARG`, so nobody may run this code.
    is_too_large: bool,
    pace: Pace,
}

/// More bodies than a unit has.
const MOST_IN_UNIT: u32 = 1 << 20;

impl Vm {
    /// `extra` has the names of `scopedImport`.
    pub fn compile_file(&mut self, f: FileId, extra: &[(Sym, Word)]) -> std::result::Result<BodyId, SyntaxError> {
        let leaves_out = self.options.late && !self.is_exact(f);
        let scope = self.scope_of_names(extra);
        self.compile_unit(UnitText { file: f, late: NONE, scope, leaves_out })
    }

    /// Makes the code of a late value. The result is its address.
    #[inline(never)]
    pub fn compile_late(&mut self, late: u32) -> std::result::Result<u32, SyntaxError> {
        let Late { file, scope, .. } = self.code.lates.get(late);
        self.compile_unit(UnitText { file, late, scope, leaves_out: true })
    }

    /// The result is the body of a file, or the address of the code of a late value.
    fn compile_unit(&mut self, of: UnitText) -> std::result::Result<u32, SyntaxError> {
        let mut tree = self.parser.tree.take().expect("one compile at a time");
        let parsed = self.parse_unit(&of, &mut tree).and_then(|()| self.has_room_for_unit());
        let made = parsed.and_then(|()| match self.code_of_late(of.late) {
            Some(pc) => Ok((pc, None)),
            None => self.add_unit(&tree, of).map(|(made, unit)| (made, Some(unit))),
        });
        self.parser.tree = Some(tree);
        let (made, unit) = made?;
        if cfg!(debug_assertions)
            && let Some(unit) = unit
        {
            self.check_unit(unit, made);
        }
        Ok(if of.late == NONE { made } else { self.code.place_late(of.late, made) })
    }

    /// Whether so many bodies leave enough numbers. See `has_room_for_unit`.
    pub(crate) fn has_room_for_bodies(&self, count: u32) -> bool {
        self.code.all_ends()[table::BODIES] < par::MAX_BODIES - MOST_IN_UNIT - count.min(MOST_IN_UNIT)
    }

    /// The second value is the number of the unit.
    fn add_unit(&mut self, tree: &Tree, of: UnitText) -> std::result::Result<(u32, u32), SyntaxError> {
        self.in_block(|vm, first| {
            vm.generator.first = *first;
            vm.generator.calls_for_names = false;
            vm.generator.operators = 0;
            let made = vm.with_gen(tree, &of, None, |r#gen| r#gen.unit(of.late));
            match made {
                Ok((made, _)) => {
                    let GenState { calls_for_names, operators, .. } = vm.generator;
                    Ok((made, vm.code.end_unit(of, calls_for_names, operators, first)))
                }
                Err(error) => {
                    if !vm.code.is_over() {
                        vm.code.drop_unit(first);
                    }
                    Err(error)
                }
            }
        })
    }

    /// With several threads, the state of a busy thunk has no room for the numbers of very many bodies. Then the error says
    /// nothing, because the program starts again with one thread.
    fn has_room_for_unit(&mut self) -> std::result::Result<(), SyntaxError> {
        if self.code.bodies.len() < par::MAX_BODIES - MOST_IN_UNIT
            || self.need_order("too many functions for several threads").is_ok()
        {
            return Ok(());
        }
        Err(SyntaxError::nothing())
    }

    /// The address of the code of a late value, if another thread has made it.
    fn code_of_late(&self, late: u32) -> Option<u32> {
        if late == NONE || self.code.is_alone {
            return None;
        }
        let pc = self.code.body(self.code.lates.get(late).body).pc;
        (self.code.word(pc) & 0xFF != op::LATE).then_some(pc)
    }

    /// Compiles a unit again, calls `look` with the ends of the tables before the new code, then drops this code. The
    /// positions are those of the new code, and somebody reads the frames of the old one with them, so both must be the same.
    pub(crate) fn compile_again(&mut self, number: u32, look: impl FnOnce(&mut Vm, &Ends)) -> UnitSource {
        self.compile_new_again(number, |vm, second| {
            let unit = vm.code.units.get(number);
            if unit.is_loaded
                && let Err(error) = vm.compare_units(&unit, second)
            {
                panic!("the image has other code than the text: {error}");
            }
            look(vm, second)
        })
    }

    /// As `compile_again`, for a unit that this process has compiled.
    pub(crate) fn compile_new_again(&mut self, number: u32, look: impl FnOnce(&mut Vm, &Ends)) -> UnitSource {
        let unit = self.code.units.get(number);
        let mut look = Some(look);
        self.in_block(|vm, now| {
            let trail = Box::new(Trail::new(number, &unit, now));
            let made = for_others(|| vm.generate(&unit.of, Some(trail)));
            if vm.code.is_over() {
                return UnitSource::default();
            }
            let (_, trail) = made.unwrap_or_else(|error| panic!("the second compile: {error:?}"));
            look.take().expect("one compile that fits")(vm, now);
            vm.code.roll_back(now);
            trail.expect("a trail").end()
        })
    }

    /// The word offsets of the operations of a body, and their bytes in the text. `body_source` has more.
    pub fn recompile(&mut self, b: BodyId, marks: &mut Vec<(u32, u32)>) {
        if let Some((_, source)) = self.body_source(b) {
            marks.extend_from_slice(&source.marks);
        }
    }

    /// The value of a cell, if Nix has made it at this time. A late value such as a long string is not a thunk for Nix. The caller
    /// has the cell from `shared_cell`.
    ///
    /// The main thread has perhaps used another value for which a helper made this one, and nobody has noted that.
    pub(crate) fn known_value(&mut self, cell: Word) -> Option<Word> {
        self.evaluate_compared();
        if self.is_early(cell) {
            self.note_order("whether Nix has a value that a helper made");
        }
        if let Some(value) = self.heap.done(cell) {
            return Some(value);
        }
        // A helper can run it now.
        let body = self.heap.waiting_body(cell).or_else(|| self.heap.busy_body(cell))?;
        let late = self.code.late_of(body)?;
        if self.code.word(self.code.body(body).pc) & 0xFF == op::LATE {
            self.compile_late(late).ok()?;
        }
        self.constant_of(body)
    }

    /// The value of a late body that is a literal, after its compile.
    #[inline(never)]
    pub(crate) fn constant_of(&self, body: BodyId) -> Option<Word> {
        self.code.late_of(body)?;
        let pc = self.code.body(body).pc;
        let is_constant = self.code.word(pc) & 0xFF == op::K && self.code.word(pc + 8) & 0xFF == op::RET;
        is_constant.then(|| self.code.word(pc + 4)).filter(|&value| value != EMPTY_SET && !is_thunk(value))
    }

    fn generate(
        &mut self,
        of: &UnitText,
        trail: Option<Box<Trail>>,
    ) -> std::result::Result<(u32, Option<Box<Trail>>), SyntaxError> {
        let mut tree = self.parser.tree.take().expect("one compile at a time");
        let parsed = self.parse_unit(of, &mut tree);
        let made = parsed.and_then(|()| self.with_gen(&tree, of, trail, |r#gen| r#gen.unit(of.late)));
        self.parser.tree = Some(tree);
        made
    }

    fn parse_unit(&mut self, of: &UnitText, tree: &mut Tree) -> std::result::Result<(), SyntaxError> {
        let file = self.files.file(of.file);
        if of.late != NONE {
            let Late { start, end, .. } = self.code.lates.get(of.late);
            if end == file.left_of {
                return parse_part(file.text, (start, Rule::Side), &mut self.syms, file.dir, false, tree).map(|_| ());
            }
            return parse_at(file.text, start, end, &mut self.syms, file.dir, tree);
        }
        let parsed = parse(file.text, &mut self.syms, file.dir, of.leaves_out, tree);
        if let Some(map) = file.map {
            map.let_go();
        }
        parsed
    }

    fn scope_of_names(&mut self, names: &[(Sym, Word)]) -> u32 {
        if names.is_empty() {
            return 0;
        }
        let entries: Vec<(Sym, u64)> =
            names.iter().map(|&(name, word)| (name, entry::CONSTANT | word as u64)).collect();
        self.in_block(|vm, _| {
            let first = vm.code.scope_names.extend(&entries);
            let end = vm.code.scope_names.len();
            vm.code.scopes.push(Scope { parent: 0, level: 0, first, end, at: 0 })
        })
    }

    fn with_gen<T>(
        &mut self,
        tree: &Tree,
        of: &UnitText,
        trail: Option<Box<Trail>>,
        make: impl FnOnce(&mut Gen) -> Result<T>,
    ) -> std::result::Result<(T, Option<Box<Trail>>), SyntaxError> {
        self.generator.names.check_room(self.syms.len());
        self.generator.enter_scope(of.scope, &self.code);
        self.generator.sources.clear();
        self.generator.sources.resize(tree.sources.len(), SourceAt::Constant(NULL));
        let mut words = std::mem::take(&mut self.generator.words);
        words.clear();
        let file = self.files.file(of.file);
        let mut r#gen = Gen {
            syms: &self.syms,
            heap: &mut self.heap,
            shapes: &mut self.shapes,
            origins: &mut self.origins,
            level: if of.late == NONE { 0 } else { self.code.lates.get(of.late).level },
            code: &mut self.code,
            state: &mut self.generator,
            tree,
            file: of.file,
            text: file.text,
            path: file.path,
            is_in_file: file.path.starts_with(b"/"),
            words,
            scope: of.scope,
            slots: 0,
            has_frame: false,
            at: NONE,
            trail,
            operators: 0,
            error: None,
            is_too_large: false,
            pace: Pace::default(),
        };
        let made = make(&mut r#gen).and_then(|made| r#gen.check_size().map(|()| made));
        let Gen { words, error, trail, .. } = r#gen;
        self.generator.words = words;
        match made {
            Ok(made) => Ok((made, trail)),
            Err(Bad) => {
                // Some names are still those of an inner scope.
                self.generator.leave_scope();
                Err(error.expect("an error"))
            }
        }
    }

    /// Nobody uses the unit now, so no other thread gives code to its late values. `made` is as for `verify_unit`.
    fn check_unit(&mut self, number: u32, made: u32) {
        if let Err((body, error)) = self.code.verify_unit(number, made, &self.heap, &self.shapes) {
            panic!("{error}\n{}", self.show_body(body));
        }
        self.check_second_compile(number);
    }
}

impl GenState {
    fn leave_scope(&mut self) {
        while let Some((name, old)) = self.outer.pop() {
            self.names[name] = old;
        }
        self.withs.clear();
        self.scope = 0;
    }

    /// Gives `names` and `withs` the names of a scope.
    #[inline(always)]
    fn enter_scope(&mut self, scope: u32, code: &Code) {
        if self.scope == scope {
            return;
        }
        self.leave_scope();
        let mut chain = Vec::new();
        let mut next = scope;
        while next != 0 {
            chain.push(code.scopes.get(next));
            next = code.scopes.get(next).parent;
        }
        for Scope { level, first, end, at, .. } in chain.into_iter().rev() {
            if first == NONE {
                self.withs.push((Local { level, slot: end }, at));
                continue;
            }
            for i in first..end {
                let (name, new) = code.scope_names.get(i);
                self.bind(name, new);
            }
        }
        self.scope = scope;
    }

    fn bind(&mut self, name: Sym, new: u64) {
        let old = std::mem::replace(&mut self.names[name], new);
        self.outer.push((name, old));
    }

    fn unbind(&mut self, mark: usize) {
        while self.outer.len() > mark {
            let (name, old) = self.outer.pop().expect("a name");
            self.names[name] = old;
        }
    }
}

/// What Nix says about an error in a part of a string, a path or a sum, and about a part that is no text.
const IN_PART: &str = "in an operand of '+'";

/// The items that one `LIST` makes. Tests have a small number, so that they see a list of some parts.
const MAX_LIST_PART: usize = if cfg!(test) { 100 } else { MAX_ARG as usize };

/// The start of each function whose argument a body takes, and of each name of its set pattern.
fn function_positions(tree: &Tree, mut node: Node, arity: u16) -> (Vec<u32>, Vec<u32>) {
    let mut arguments = Vec::new();
    loop {
        arguments.push(node.at);
        let Lambda { formals: (first, end), body, .. } = tree.lambdas[node.a as usize];
        if first != NONE {
            return (arguments, tree.formals[first as usize..end as usize].iter().map(|formal| formal.at).collect());
        }
        if arguments.len() == arity as usize {
            return (arguments, Vec::new());
        }
        node = tree.node(body);
    }
}

/// What to put back at the end of a scope.
struct Mark {
    names: usize,
    scope: u32,
}

impl Gen<'_> {
    #[cold]
    fn fail(&mut self, at: u32, msg: impl Into<Msg>) -> Bad {
        self.error = Some(SyntaxError { byte: at, msg: msg.into(), other: None });
        Bad
    }

    /// Before part `i` of something that can be large.
    #[inline(always)]
    fn go_on(&mut self, i: usize) -> Result<()> {
        const NS: usize = 200;
        const PARTS: usize = 64;
        if !i.is_multiple_of(PARTS) || self.pace.goes_on(if i == 0 { NS } else { PARTS * NS }) {
            return Ok(());
        }
        self.give_up()
    }

    #[cold]
    fn give_up(&mut self) -> Result<()> {
        self.error = Some(SyntaxError::nothing());
        Err(Bad)
    }

    #[inline(always)]
    fn emit(&mut self, op: u32, a: u32) {
        self.is_too_large |= a > MAX_ARG;
        self.mark();
        self.words.push(operation(op, a));
    }

    #[inline(always)]
    fn mark(&mut self) {
        if let Some(trail) = &mut self.trail {
            trail.mark(self.words.len(), self.at);
        }
    }

    /// The position that Nix gives an expression. Without a trail, nobody needs it.
    #[inline(always)]
    fn position(&self, n: NodeId) -> u32 {
        if self.trail.is_some() { position_of(self.tree, self.text, n) } else { NONE }
    }

    /// Nix adds a trace with this text and this position to the errors of the operations from `first` on.
    #[inline(always)]
    fn within(&mut self, first: usize, text: &str, at: u32) {
        if let Some(trail) = &mut self.trail
            && !text.is_empty()
        {
            trail.within(first, self.words.len(), text.to_string(), at, Vec::new());
        }
    }

    #[inline(always)]
    fn operand(&mut self, word: u32) {
        self.words.push(word);
    }

    /// `op`, name, a new cache.
    fn emit_named(&mut self, op: u32, name: Sym) {
        let cache = self.code.caches.push(NEW_CACHE);
        self.emit(op, 0);
        self.words.extend_from_slice(&[name, cache]);
    }

    /// Emits a jump whose distance is not known yet.
    fn emit_jump(&mut self, op: u32, jumps: &mut Vec<usize>) {
        jumps.push(self.words.len());
        self.emit(op, 0);
    }

    /// Lets jumps lead to the next operation.
    fn land(&mut self, jumps: Vec<usize>) {
        for jump in jumps {
            let distance = self.words.len() - jump;
            self.is_too_large |= distance > MAX_ARG as usize;
            self.words[jump] |= (distance as u32) << 8;
        }
    }

    /// Ends the code of a thunk.
    fn finish(&mut self, start: usize) -> BodyId {
        let number = self.finish_function(start, Body::THUNK);
        if let Some(trail) = &mut self.trail {
            trail.end_body(start, number, Vec::new(), Vec::new());
        }
        number
    }

    /// The caller tells the trail.
    fn finish_function(&mut self, start: usize, body: Body) -> BodyId {
        let number = self.code.push_body(&self.words[start..], body);
        self.words.truncate(start);
        number
    }

    /// The code of a file or of a late value.
    fn unit(&mut self, late: u32) -> Result<u32> {
        if late == NONE {
            return self.thunk(self.tree.root, NONE);
        }
        let Late { name, body, .. } = self.code.lates.get(late);
        self.named_expr(self.tree.root, name, true)?;
        if let Some(trail) = &mut self.trail {
            trail.end_known(0, body, Vec::new(), Vec::new());
        }
        Ok(self.code.push_words(&self.words))
    }

    /// `name` is the name of a function, if the value is one.
    fn thunk(&mut self, n: NodeId, name: Sym) -> Result<BodyId> {
        self.thunk_with(|this| this.named_expr(n, name, true))
    }

    #[inline(always)]
    fn thunk_with(&mut self, make: impl FnOnce(&mut Self) -> Result<()>) -> Result<BodyId> {
        let start = self.words.len();
        let had_frame = std::mem::replace(&mut self.has_frame, false);
        let operators = std::mem::take(&mut self.operators);
        make(self)?;
        self.has_frame = had_frame;
        self.operators = operators;
        Ok(self.finish(start))
    }

    fn late(&mut self, node: Node, name: Sym) -> BodyId {
        let (start, end) = (node.a, node.b);
        self.code.push_late(Late { file: self.file, start, end, scope: self.scope, level: self.level, name, body: 0 })
    }

    // Names.

    fn new_slot(&mut self) -> u32 {
        self.slots += 1;
        self.slots - 1
    }

    fn bind(&mut self, name: Sym, slot: u32, ready: bool) {
        self.state.bind(name, entry::local(self.level, slot, ready));
    }

    fn set_ready(&mut self, name: Sym) {
        self.state.names[name] |= 1;
    }

    fn open_mark(&self) -> Mark {
        Mark { names: self.state.outer.len(), scope: self.scope }
    }

    /// Makes a scope of the names since the mark, for late values.
    fn open_scope(&mut self, mark: &Mark) {
        let first = self.code.scope_names.len();
        for i in mark.names..self.state.outer.len() {
            let name = self.state.outer[i].0;
            // A late value runs after all slots are filled.
            let entry = self.state.names[name] | 1;
            self.code.scope_names.push((name, entry));
        }
        let end = self.code.scope_names.len();
        self.scope = self.code.scopes.push(Scope { parent: self.scope, level: self.level, first, end, at: 0 });
    }

    fn close_scope(&mut self, mark: Mark) {
        self.state.unbind(mark.names);
        self.scope = mark.scope;
    }

    #[inline(always)]
    fn meaning(&self, name: Sym) -> Meaning {
        let found = self.state.names[name];
        if found & entry::CONSTANT != 0 {
            return Meaning::Constant(found as u32);
        }
        if found != entry::UNKNOWN {
            let at = Local { level: (found >> 32) as u32, slot: found as u32 >> 1 };
            // A thunk or an inner function runs after all slots of the frames around it are filled.
            let is_outer = !self.has_frame || at.level != self.level;
            return Meaning::Local { at, ready: is_outer || found & 1 != 0 };
        }
        if self.state.withs.is_empty() { Meaning::Unknown } else { Meaning::With }
    }

    /// Nix looks up the function of an operator by name, and only a `let` or the like can change it, not a `with`.
    fn is_changed(&self, operator: Sym) -> bool {
        self.state.names[operator] & entry::BUILTIN == 0
    }

    // Constants and descriptors.

    /// The value of a node that needs no code.
    fn constant(&mut self, node: Node) -> Option<Word> {
        Some(match node.kind {
            NodeKind::Int => {
                let bits = (node.b as u64) << 32 | node.a as u64;
                small_int_word(bits as i64).unwrap_or_else(|| self.code.wide_constant(Kind::Big, bits))
            }
            NodeKind::Float => self.code.wide_constant(Kind::Float, self.tree.floats[node.a as usize].to_bits()),
            NodeKind::Text => sym_word(node.a),
            NodeKind::LongText => self.code.text_constant(Kind::Str, self.tree.text(node.a)),
            NodeKind::Path | NodeKind::RawPath => self.code.text_constant(Kind::Path, self.tree.text(node.a)),
            NodeKind::Var => match self.meaning(node.a) {
                Meaning::Constant(word) => word,
                _ => return None,
            },
            NodeKind::Set if self.tree.sets[node.a as usize].count == 0 => EMPTY_SET,
            NodeKind::List if node.b == 0 => EMPTY_LIST,
            _ => return None,
        })
    }

    fn const_desc(&mut self, word: Word) -> u32 {
        let known = self.state.consts.get(word as u64);
        let index = known.unwrap_or_else(|| {
            let index = self.code.consts.push(word);
            // The table loses this entry when a second compile ends, and it has none if it is full.
            if self.trail.is_none() && !self.code.consts.cursor.is_over {
                self.state.consts.insert(word as u64, index);
            }
            index
        });
        desc::constant(index)
    }

    fn local_desc(&mut self, at: Local) -> u32 {
        let depth = self.level - at.level;
        if at.slot <= MAX_LOCAL_SLOT && depth <= desc::MAX_LOCAL_DEPTH {
            return desc::local(at.slot, depth);
        }
        desc::wide_local(self.code.descs.extend(&[at.slot, depth]))
    }

    /// How to fill a slot, an argument or an item with the value of a node. This is `maybeThunk` of Nix.
    ///
    /// `[ 1 ]`, `{ }` and `x: x` need no thunk, but `trace`, errors and output without `--strict` show that Nix makes one.
    fn desc(&mut self, n: NodeId) -> Result<u32> {
        self.named_desc(n, NONE)
    }

    /// `name` is the name of a binding. A function shows it in errors.
    fn named_desc(&mut self, n: NodeId, name: Sym) -> Result<u32> {
        let node = self.tree.node(n);
        if node.kind == NodeKind::Late {
            let known = self.only_name(node).and_then(|only| self.ready_name(only));
            return Ok(known.unwrap_or_else(|| desc::thunk(self.late(node, name))));
        }
        let known = match node.kind {
            NodeKind::Set => None,
            _ if node.is_joined_text() => None,
            NodeKind::Var => self.ready_name(node.a),
            _ => self.constant(node).map(|word| self.const_desc(word)),
        };
        if let Some(descriptor) = known {
            return Ok(descriptor);
        }
        let can_be_constant = matches!(node.kind, NodeKind::Set | NodeKind::Text | NodeKind::LongText);
        Ok(desc::thunk(self.thunk_with(|this| {
            if can_be_constant { this.expr(n, true) } else { this.named_code(n, node, name, true) }
        })?))
    }

    /// As `named_desc`, for a name of a `let`, a `rec` or a set pattern whose slots are not filled yet.
    fn new_name_desc(&mut self, n: NodeId, name: Sym, function_name: Sym) -> Result<u32> {
        let node = self.tree.node(n);
        let other = match node.kind {
            NodeKind::Var => Some(node.a),
            NodeKind::Late => self.only_name(node),
            _ => None,
        };
        if let Some(other) = other
            && let Meaning::Local { at, ready: false } = self.meaning(other)
        {
            let start = self.words.len();
            self.at = node.at;
            self.emit(op::ALIAS, at.slot);
            self.words.extend_from_slice(&[name, other]);
            self.emit(op::RET, 0);
            return Ok(desc::thunk(self.finish(start)));
        }
        self.named_desc(n, function_name)
    }

    /// The value of a name that needs no thunk.
    fn ready_name(&mut self, name: Sym) -> Option<u32> {
        match self.meaning(name) {
            Meaning::Constant(word) => Some(self.const_desc(word)),
            Meaning::Local { at, ready: true } => Some(self.local_desc(at)),
            _ => None,
        }
    }

    /// The name, if the text of a late value has only a variable, comments and parentheses.
    fn only_name(&self, node: Node) -> Option<Sym> {
        let last = self.text[..node.b as usize].trim_ascii_end().last()?;
        if !is_class(*last, class::ID) && !matches!(last, b')' | b'/') {
            return None;
        }
        let mut lexer = Lexer::new(self.text, node.a as usize);
        lexer.skip_space();
        while lexer.byte(lexer.next) == b'(' {
            lexer.next += 1;
            lexer.skip_space();
        }
        let start = lexer.next;
        lexer.next = lexer.run(start, class::ID);
        let name = &self.text[start..lexer.next];
        lexer.skip_space();
        while lexer.next < node.b as usize && lexer.byte(lexer.next) == b')' {
            lexer.next += 1;
            lexer.skip_space();
        }
        if lexer.next < node.b as usize { None } else { self.syms.find(name) }
    }

    /// Adds the descriptors of the items of a list.
    fn items(&mut self, node: Node, to: &mut Vec<u32>) -> Result<()> {
        for i in 0..node.b {
            self.go_on(i as usize)?;
            to.push(self.desc(self.tree.extra[(node.a + i) as usize])?);
        }
        Ok(())
    }

    // Functions.

    /// The functions in the body of a function have its name, too.
    fn function(&mut self, node: Node, name: Sym) -> Result<BodyId> {
        let start = self.words.len();
        let had_frame = std::mem::replace(&mut self.has_frame, true);
        let operators = std::mem::take(&mut self.operators);
        let mark = self.open_mark();
        self.level += 1;
        let outer_slots = std::mem::take(&mut self.slots);
        let lambda = self.tree.lambdas[node.a as usize];
        let (mut body, inner) =
            if lambda.formals.0 == NONE { self.arguments(lambda, &mark) } else { self.pattern(lambda, &mark)? };
        self.named_expr(inner, name, true)?;
        let slots = std::mem::replace(&mut self.slots, outer_slots);
        self.check_frame(slots, node.at)?;
        body.header = header(Kind::Frame, slots);
        body.in_heap = (slots > MAX_STACK_FRAME || self.captures_frame(start)) as u16;
        self.level -= 1;
        self.has_frame = had_frame;
        self.operators = operators;
        self.close_scope(mark);
        let number = self.finish_function(start, body);
        if let Some(trail) = &mut self.trail {
            let (arguments, formals) = function_positions(self.tree, node, body.arity);
            trail.end_body(start, number, arguments, formals);
        }
        if name != NONE {
            self.code.names.push((number, name));
        }
        Ok(number)
    }

    fn check_size(&mut self) -> Result<()> {
        if self.is_too_large { Err(self.fail(NONE, "this expression is too large for the evaluator")) } else { Ok(()) }
    }

    fn check_frame(&mut self, slots: u32, at: u32) -> Result<()> {
        if slots > MAX_FRAME { Err(self.fail(at, "too many names in one function")) } else { Ok(()) }
    }

    /// Binds the arguments of `a: b: c: …`. The result has the node after them.
    fn arguments(&mut self, first: Lambda, mark: &Mark) -> (Body, NodeId) {
        let mut arity = 0;
        let mut lambda = first;
        loop {
            let slot = self.new_slot();
            self.bind(lambda.arg, slot, true);
            arity += 1;
            let inner = self.tree.node(lambda.body);
            if arity == MAX_ARITY || inner.kind != NodeKind::Lambda {
                break;
            }
            let next = self.tree.lambdas[inner.a as usize];
            if next.formals.0 != NONE {
                break;
            }
            lambda = next;
        }
        self.open_scope(mark);
        (Body { arity, ..Body::THUNK }, lambda.body)
    }

    fn pattern(&mut self, lambda: Lambda, mark: &Mark) -> Result<(Body, NodeId)> {
        let argument = self.new_slot();
        if lambda.arg != NONE {
            self.bind(lambda.arg, argument, true);
        }
        let formals = &self.tree.formals[lambda.formals.0 as usize..lambda.formals.1 as usize];
        for formal in formals {
            let slot = self.new_slot();
            self.bind(formal.name, slot, false);
        }
        self.open_scope(mark);
        let mut defaults = self.state.descs.take();
        for formal in formals {
            defaults.push(if formal.default == NONE {
                NONE
            } else {
                self.new_name_desc(formal.default, formal.name, NONE)?
            });
        }
        for formal in formals {
            self.set_ready(formal.name);
        }
        let names = &mut self.state.literal_names;
        names.clear();
        names.extend(formals.iter().map(|formal| formal.name));
        let form = self.code.push_form(names, &defaults, lambda.ellipsis);
        self.state.descs.put(defaults);
        Ok((Body { arity: 1, form, ..Body::THUNK }, lambda.body))
    }

    /// Whether a body surely keeps its frame before the first jump. Such a frame starts in the heap, so nobody copies it.
    fn captures_frame(&self, start: usize) -> bool {
        let keeps = |&descriptor: &u32| matches!(desc::read(descriptor), Desc::Thunk(_) | Desc::Function(_));
        let mut at = start;
        loop {
            let (word, a) = (self.words[at], (self.words[at] >> 8) as usize);
            let operation = &OPERATIONS[(word & 0xFF) as usize];
            let list = at + 1 + operation.operands.len();
            let next = if operation.list { list + a } else { list };
            let is_kept = match word & 0xFF {
                op::ENTER | op::LSET => true,
                op::MK | op::ADYN => keeps(&self.words[at + 1]),
                op::SET | op::UPDL | op::LUPD => {
                    let lit = self.code.lits.get(a as u32);
                    self.code.descs.part(lit.desc, lit.n).iter().any(keeps)
                }
                // The last argument can run at once, without a thunk.
                op::CALL => self.words[list..next - 1].iter().any(keeps),
                _ => operation.list && self.words[list..next].iter().any(keeps),
            };
            if is_kept || operation.arg == Arg::Jump || Code::ends_run(word) {
                return is_kept;
            }
            at = next;
        }
    }

    // Sets.

    /// Lets `make` use slots. A thunk gets a new frame for them.
    fn framed(&mut self, tail: bool, at: u32, make: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        if self.has_frame {
            return make(self);
        }
        self.has_frame = true;
        self.level += 1;
        let outer_slots = std::mem::take(&mut self.slots);
        let enter = self.words.len();
        self.emit(op::ENTER, 0);
        make(self)?;
        let slots = std::mem::replace(&mut self.slots, outer_slots);
        self.check_frame(slots, at)?;
        // `LEAVE` does not lower the operand stack. So only a frame that the end of the body removes can be on it.
        let in_heap = !tail || slots > MAX_STACK_FRAME;
        self.words[enter] = operation(op::ENTER, frame(slots, in_heap));
        self.level -= 1;
        self.has_frame = false;
        if !tail {
            self.emit(op::LEAVE, 0);
        }
        Ok(())
    }

    fn set(&mut self, node: Node, tail: bool) -> Result<()> {
        let set = self.tree.sets[node.a as usize];
        if !set.recursive && !self.needs_slots(node.a) {
            self.literal_set(node)?;
            self.dynamic_names(node.a)?;
        } else {
            self.framed(tail, node.at, |this| {
                let mark = this.open_mark();
                if set.recursive {
                    let literal = this.recursive_set(node.a)?;
                    this.note_set(literal, node);
                } else {
                    this.fill_sources(node.a)?;
                    this.literal_set(node)?;
                }
                this.dynamic_names(node.a)?;
                this.close_scope(mark);
                Ok(())
            })?;
        }
        if tail {
            self.emit(op::RET, 0);
        }
        Ok(())
    }

    fn literal_set(&mut self, node: Node) -> Result<()> {
        let literal = self.literal(node.a)?;
        self.note_set(literal, node);
        let is_large = self.code.lits.get(literal).n >= LARGE_LITERAL;
        self.emit(if is_large { op::LSET } else { op::SET }, literal);
        Ok(())
    }

    /// Whether an `inherit (e)` needs a slot for `e`. As a side effect, the other ones get their place.
    fn needs_slots(&mut self, set: u32) -> bool {
        let mut needs = false;
        let mut next = self.tree.sets[set as usize].sources;
        while next != NONE {
            let source = self.tree.sources[next as usize];
            match self.place_of(source.value) {
                Some(place) => self.state.sources[next as usize] = place,
                None => needs = true,
            }
            next = source.next;
        }
        needs
    }

    fn place_of(&mut self, n: NodeId) -> Option<SourceAt> {
        let node = self.tree.node(n);
        if node.kind != NodeKind::Var {
            return None;
        }
        match self.meaning(node.a) {
            Meaning::Constant(word) => Some(SourceAt::Constant(word)),
            Meaning::Local { at, .. } => Some(SourceAt::Slot(at)),
            _ => None,
        }
    }

    /// Gives each `e` of an `inherit (e)` a place.
    fn fill_sources(&mut self, set: u32) -> Result<()> {
        let mut next = self.tree.sets[set as usize].sources;
        while next != NONE {
            let source = self.tree.sources[next as usize];
            let place = match self.place_of(source.value) {
                Some(place) => place,
                None => {
                    let descriptor = self.desc(source.value)?;
                    let slot = self.new_slot();
                    self.emit(op::SETS, 1);
                    self.operand(slot);
                    self.operand(descriptor);
                    SourceAt::Slot(Local { level: self.level, slot })
                }
            };
            self.state.sources[next as usize] = place;
            next = source.next;
        }
        Ok(())
    }

    /// A thunk for one name of an `inherit (e)`.
    fn inherited(&mut self, source: u32, name: Sym, at: u32) -> u32 {
        let start = self.words.len();
        self.at = self.tree.sources[source as usize].at;
        match self.state.sources[source as usize] {
            SourceAt::Constant(word) => {
                self.emit(op::K, 0);
                self.operand(word);
            }
            SourceAt::Slot(local) => self.select_local(local),
        }
        self.within(start, SELECTING, self.at);
        let selection = self.words.len();
        self.at = at;
        self.emit_named(op::SEL, name);
        self.emit(op::RET, 0);
        self.within_selection(selection, &[name], &[], at);
        desc::thunk(self.finish(start))
    }

    /// `ends` are the offsets of the operations that take the dynamic names.
    fn within_selection(&mut self, first: usize, names: &[u32], ends: &[usize], at: u32) {
        if let Some(trail) = &mut self.trail {
            let nodes = names.iter().filter(|&name| name & DYNAMIC != 0).map(|name| name & !DYNAMIC);
            let dynamic = nodes.zip(ends).map(|(n, &offset)| {
                let start = self.tree.node(n).at;
                let is_string = self.text[start as usize] == b'"';
                let byte = if is_string { start } else { interpolation_of(self.tree, self.text, n) };
                DynamicName { offset: offset as u32, byte }
            });
            trail.within(first, self.words.len(), selection_text(self.syms, names), at, dynamic.collect());
        }
    }

    /// The names of a set that is not recursive, without its dynamic names.
    #[inline(always)]
    fn literal(&mut self, set: u32) -> Result<LitId> {
        let tree = self.tree;
        let mut entries = self.state.pairs.take();
        for binding in tree.bindings_of(set).filter(|binding| binding.name & DYNAMIC == 0) {
            self.go_on(entries.len())?;
            let descriptor = match binding.kind {
                BindingKind::InheritedFrom => self.inherited(binding.value, binding.name, binding.at),
                _ => self.named_desc(binding.value, binding.name)?,
            };
            self.note_binding(descriptor, binding.name, binding.at);
            entries.push((binding.name, descriptor));
        }
        entries.sort_unstable_by_key(|&(name, descriptor)| pair(name, descriptor));
        let literal = self.push_literal(set, &entries);
        self.state.pairs.put(entries);
        Ok(literal)
    }

    /// `entries` has the static names of `set`, sorted by symbol. Without a `set`, the names have no positions.
    fn push_literal(&mut self, set: u32, entries: &[(Sym, u32)]) -> LitId {
        self.state.literal_names.clear();
        self.state.literal_names.extend(entries.iter().map(|entry| entry.0));
        let shape = self.shapes.intern(&self.state.literal_names);
        let mut descs = self.state.descs.take();
        descs.extend(entries.iter().map(|entry| entry.1));
        let desc = self.code.descs.extend(&descs);
        self.state.descs.put(descs);
        let number = self.code.lits.len();
        let has_positions = set != NONE && !entries.is_empty();
        let origin = if self.trail.is_none() && has_positions { self.origins.literal(number) } else { 0 };
        if let Some(trail) = &mut self.trail
            && has_positions
        {
            for binding in self.tree.bindings_of(set).filter(|binding| binding.name & DYNAMIC == 0) {
                trail.name(number, binding.name, binding.at);
            }
        }
        self.code.lits.push(Lit { shape, n: entries.len() as u32, desc, origin })
    }

    fn note_set(&mut self, literal: LitId, node: Node) {
        if let Some(trail) = &mut self.trail
            && self.tree.sets[node.a as usize].has_braces
        {
            trail.name(literal, WHOLE_SET, node.at);
        }
    }

    fn recursive_set(&mut self, set: u32) -> Result<LitId> {
        let has_overrides = self.tree.bindings_of(set).any(|binding| binding.name == sym::OVERRIDES);
        let slots = self.recursive_names(set, true, has_overrides)?;
        let mut entries = self.state.pairs.take();
        for &(name, slot) in &slots {
            entries.push((name, self.local_desc(Local { level: self.level, slot })));
        }
        let literal = self.push_literal(set, &entries);
        self.state.pairs.put(entries);
        let overrides = slots.iter().find(|entry| entry.0 == sym::OVERRIDES).map(|entry| entry.1);
        self.state.pairs.put(slots);
        let Some(overrides) = overrides else {
            self.emit(op::SET, literal);
            return Ok(literal);
        };
        self.at = NONE;
        self.load(Local { level: self.level, slot: overrides });
        self.emit(op::OVERRIDE, literal);
        Ok(literal)
    }

    /// Gives each name of a `rec` or a `let` a slot, and fills the slots.
    ///
    /// `__overrides` can change a slot, so with it, no other slot may have a copy of a value. The caller gives the result back to
    /// `pairs`.
    fn recursive_names(&mut self, set: u32, is_set: bool, all_thunks: bool) -> Result<Vec<(Sym, u32)>> {
        let mark = self.open_mark();
        let tree = self.tree;
        let mut names = self.state.bindings.take();
        for binding in tree.bindings_of(set).filter(|binding| binding.name & DYNAMIC == 0) {
            // `inherit x` means the `x` outside, so it comes before the new names.
            let outer = if binding.kind == BindingKind::Inherited { self.desc(binding.value)? } else { NONE };
            names.push((binding, outer));
        }
        names.sort_unstable_by_key(|(binding, _)| binding.name);
        let mut slots = self.state.pairs.take();
        for (binding, _) in &names {
            let slot = self.new_slot();
            self.bind(binding.name, slot, false);
            slots.push((binding.name, slot));
        }
        self.open_scope(&mark);
        self.fill_sources(set)?;
        if names.is_empty() {
            self.state.bindings.put(names);
            return Ok(slots);
        }
        let mut descs = self.state.descs.take();
        for &(binding, outer) in &names {
            self.go_on(descs.len())?;
            let descriptor = match binding.kind {
                BindingKind::Inherited => outer,
                BindingKind::InheritedFrom => self.inherited(binding.value, binding.name, binding.at),
                BindingKind::Plain if all_thunks => self.thunk_desc(binding.value, binding.name)?,
                BindingKind::Plain => self.new_name_desc(binding.value, binding.name, binding.name)?,
            };
            if is_set {
                self.note_binding(descriptor, binding.name, binding.at);
            }
            descs.push(descriptor);
        }
        for &(name, _) in &slots {
            self.set_ready(name);
        }
        self.emit(op::SETS, descs.len() as u32);
        self.operand(slots[0].1);
        self.words.extend_from_slice(&descs);
        self.state.descs.put(descs);
        self.state.bindings.put(names);
        Ok(slots)
    }

    fn note_binding(&mut self, descriptor: u32, name: Sym, at: u32) {
        if let Some(trail) = &mut self.trail
            && let Desc::Thunk(body) = desc::read(descriptor)
        {
            trail.binding(body, name, at);
        }
    }

    fn thunk_desc(&mut self, n: NodeId, name: Sym) -> Result<u32> {
        let node = self.tree.node(n);
        let body = if node.kind == NodeKind::Late { self.late(node, name) } else { self.thunk(n, name)? };
        Ok(desc::thunk(body))
    }

    /// A late value has no node, so this looks at its first words. `{ a` can start a set pattern.
    fn may_be_function(&self, node: Node) -> bool {
        if node.kind != NodeKind::Late {
            return node.kind == NodeKind::Lambda;
        }
        let mut lexer = Lexer::new(self.text, node.a as usize);
        lexer.skip_space();
        let is_open = lexer.byte(lexer.next) == b'{';
        lexer.next += is_open as usize;
        lexer.skip_space();
        let start = lexer.next;
        lexer.next = lexer.run(start, class::ID);
        let has_name = lexer.next > start;
        lexer.skip_space();
        match lexer.byte(lexer.next) {
            b'(' => !is_open && !has_name,
            b':' | b'@' => !is_open && has_name,
            b',' | b'?' => is_open && has_name,
            b'}' => is_open,
            b'.' => is_open && !has_name,
            _ => false,
        }
    }

    /// Adds the dynamic names to the set in `acc`, in the order of the source.
    fn dynamic_names(&mut self, set: u32) -> Result<()> {
        if self.tree.sets[set as usize].dynamic == 0 {
            return Ok(());
        }
        let tree = self.tree;
        let all = tree.sets[set as usize].dynamic as usize;
        let dynamic = tree.bindings_of(set).filter(|binding| binding.name & DYNAMIC != 0);
        for (number, binding) in dynamic.enumerate() {
            let index = number % Together::MOST;
            let together = Together { index, count: (all - (number - index)).min(Together::MOST) };
            self.emit(op::PUSH, 0);
            self.expr(binding.name & !DYNAMIC, false)?;
            let value = self.named_desc(binding.value, NAMED_LATER)?;
            self.at = binding.at;
            let at = Pos { file: self.file, byte: binding.at };
            let may_be_function = self.may_be_function(tree.node(binding.value));
            let origin = if self.trail.is_none() { self.origins.dynamic(at, may_be_function) } else { 0 };
            self.emit(op::ADYN, origin);
            self.operand(value);
            self.operand(together.word());
        }
        Ok(())
    }

    // Expressions.

    /// `acc = force(slot)`.
    fn load(&mut self, at: Local) {
        let depth = self.level - at.level;
        if depth == 0 && at.slot < 1 << 24 {
            self.emit(op::LOC, at.slot);
        } else if at.slot <= MAX_LOCAL_SLOT && depth <= MAX_LOCAL_DEPTH {
            self.emit(op::LOCD, local(at.slot, depth));
        } else {
            self.emit(op::WIDE, 0);
            self.words.extend_from_slice(&[at.slot, depth]);
        }
    }

    /// The load before a `SEL` or a `SELOR`.
    fn select_local(&mut self, at: Local) {
        let depth = self.level - at.level;
        if at.slot <= MAX_LOCAL_SLOT && depth <= MAX_LOCAL_DEPTH {
            self.emit(op::LSEL, local(at.slot, depth));
        } else {
            self.load(at);
        }
    }

    fn push_constant(&mut self, n: NodeId) -> bool {
        // A name of `scopedImport` can have a cell without a value. `PUSHK` does not force it, and `K` does.
        let Some(word) = self.constant(self.tree.node(n)).filter(|&word| !is_thunk(word)) else { return false };
        self.emit(op::PUSHK, 0);
        self.operand(word);
        true
    }

    /// Pushes the value of an operand. `text` is what Nix says about its errors.
    fn push(&mut self, n: NodeId, text: &str) -> Result<()> {
        if self.push_constant(n) {
            return Ok(());
        }
        self.operand_of(n, text)?;
        self.emit(op::PUSH, 0);
        Ok(())
    }

    /// `acc` = the value of an operand.
    fn operand_of(&mut self, n: NodeId, text: &str) -> Result<()> {
        let first = self.words.len();
        self.expr(n, false)?;
        self.within(first, text, self.position(n));
        Ok(())
    }

    /// Pushes a part of a string, a path or a sum.
    fn push_part(&mut self, n: NodeId, flags: u32, at: u32) -> Result<()> {
        if let Some(word) = self.constant(self.tree.node(n))
            && self.is_plain_part(word, flags)
        {
            self.emit(op::PUSHK, 0);
            self.operand(word);
            return Ok(());
        }
        self.operand_of(n, IN_PART)?;
        self.at = at;
        self.emit(op::PUSHS, flags);
        Ok(())
    }

    /// The `${` of a part of a string or a path.
    fn part_position(&self, n: NodeId) -> u32 {
        if self.trail.is_some() { interpolation_of(self.tree, self.text, n) } else { NONE }
    }

    /// Whether `PUSHS` leaves a constant as it is.
    fn is_plain_part(&self, word: Word, flags: u32) -> bool {
        self.heap.is_string(word)
            || flags & part::FIRST != 0 && (self.heap.as_number(word).is_some() || self.heap.as_path(word).is_some())
    }

    /// As `expr`. A function gets the name, as in `ExprLambda::setName` of N/nixexpr.cc.
    fn named_expr(&mut self, n: NodeId, name: Sym, tail: bool) -> Result<()> {
        let node = self.tree.node(n);
        if node.kind == NodeKind::Lambda { self.named_code(n, node, name, tail) } else { self.expr(n, tail) }
    }

    /// As `named_expr`, for a node that is no constant.
    #[inline(always)]
    fn named_code(&mut self, n: NodeId, node: Node, name: Sym, tail: bool) -> Result<()> {
        if node.kind != NodeKind::Lambda {
            return self.code(n, node, tail);
        }
        let body = self.function(node, name)?;
        self.at = node.at;
        self.emit(op::MK, 0);
        self.operand(desc::function(body));
        self.end(tail)
    }

    /// Emits code that makes `acc` the value of the node. With `tail`, the body ends there.
    fn expr(&mut self, n: NodeId, tail: bool) -> Result<()> {
        let node = self.tree.node(n);
        if let Some(word) = self.constant(node) {
            if node.is_joined_text() {
                // `known_value` must not see a constant here.
                self.emit(op::MK, 0);
                let descriptor = self.const_desc(word);
                self.operand(descriptor);
            } else {
                self.emit(op::K, 0);
                self.operand(word);
            }
            return self.end(tail);
        }
        self.code(n, node, tail)
    }

    fn code(&mut self, n: NodeId, node: Node, tail: bool) -> Result<()> {
        self.at = node.at;
        match node.kind {
            NodeKind::Var => self.variable(node)?,
            NodeKind::CurPos => self.current_position(node.at),
            NodeKind::Select => return self.select(node, tail),
            NodeKind::Call => self.call(node)?,
            NodeKind::SearchPath => {
                let text = self.const_desc(sym_word(node.a));
                self.call_operator(sym::FIND_FILE, node.at, |this| {
                    let path = this.operator_desc(sym::NIX_PATH, node.at)?;
                    Ok(vec![path, text])
                })?;
            }
            NodeKind::Lambda => return self.named_code(n, node, NONE, tail),
            NodeKind::If => return self.choice(node, tail),
            NodeKind::Let => return self.let_in(node, tail),
            NodeKind::With => return self.with(node, tail),
            NodeKind::Set => return self.set(node, tail),
            NodeKind::List => {
                let mut items = self.state.descs.take();
                self.items(node, &mut items)?;
                self.list(&items);
                self.state.descs.put(items);
            }
            NodeKind::Assert => {
                let mut passed = Vec::new();
                self.jump(node.a, true, &mut passed, "in the condition of the assert statement")?;
                self.at = node.at;
                let assert = Assert { file: self.file, at: node.at, scope: self.scope, level: self.level };
                let number = self.code.asserts.push(assert);
                self.emit(op::FAIL, number);
                self.land(passed);
                return self.expr(node.b, tail);
            }
            NodeKind::Interpolation => {
                for i in 0..node.b {
                    let part = self.tree.extra[(node.a + i) as usize];
                    self.push_part(part, part::COPY, self.part_position(part))?;
                }
                self.emit(op::CATS, node.b);
            }
            NodeKind::InterpolatedPath => {
                self.push(self.tree.extra[node.a as usize], "")?;
                for i in 1..node.b {
                    let part = self.tree.extra[(node.a + i) as usize];
                    self.push_part(part, 0, self.part_position(part))?;
                }
                self.at = node.at;
                self.note_used(node.at);
                self.emit(op::CATP, node.b);
            }
            NodeKind::Update => self.update(node)?,
            NodeKind::Concat => {
                self.push(node.a, "in the left operand of '++'")?;
                self.operand_of(node.b, "in the right operand of '++'")?;
                self.at = node.at;
                self.emit(op::LCAT, 0);
            }
            NodeKind::Add => {
                let (left, right) = self.sides_of_sum(node);
                self.push_part(node.a, part::FIRST, left)?;
                self.operand_of(node.b, IN_PART)?;
                self.at = right;
                self.note_used(node.at);
                self.emit(op::ADD, 0);
            }
            NodeKind::Sub => self.arithmetic(node, sym::SUB, op::SUB, "while calling the 'sub' builtin")?,
            NodeKind::Mul => self.arithmetic(node, sym::MUL, op::MUL, "while calling the 'mul' builtin")?,
            NodeKind::Div => self.arithmetic(node, sym::DIV, op::DIV, "while calling the 'div' builtin")?,
            NodeKind::Negate => self.negate(node)?,
            NodeKind::Less | NodeKind::Greater if self.is_changed(sym::LESS_THAN) => {
                // The new function can give any value. Only `<=` and `>=` negate it.
                let (left, right) = if node.kind == NodeKind::Less { (node.a, node.b) } else { (node.b, node.a) };
                self.call_operator(sym::LESS_THAN, node.at, |this| Ok(vec![this.desc(left)?, this.desc(right)?]))?;
            }
            NodeKind::Not | NodeKind::And | NodeKind::Or | NodeKind::Implies => return self.condition(n, tail),
            NodeKind::Equal | NodeKind::NotEqual | NodeKind::Has => return self.condition(n, tail),
            NodeKind::Less | NodeKind::Greater => return self.condition(n, tail),
            NodeKind::LessEqual | NodeKind::GreaterEqual => return self.condition(n, tail),
            NodeKind::Late => unreachable!("a late value outside of a lazy place"),
            NodeKind::Int | NodeKind::Float | NodeKind::Text | NodeKind::LongText => unreachable!("a constant"),
            NodeKind::Path | NodeKind::RawPath => unreachable!("a constant"),
        }
        self.end(tail)
    }

    fn list(&mut self, items: &[u32]) {
        let (first, rest) = items.split_at(items.len().min(MAX_LIST_PART));
        self.list_part(first);
        for part in rest.chunks(MAX_LIST_PART) {
            self.emit(op::PUSH, 0);
            self.list_part(part);
            self.emit(op::LCAT, 0);
        }
    }

    fn list_part(&mut self, items: &[u32]) {
        self.emit(op::LIST, items.len() as u32);
        self.words.extend_from_slice(items);
    }

    #[inline(always)]
    fn end(&mut self, tail: bool) -> Result<()> {
        if tail {
            self.emit(op::RET, 0);
        }
        Ok(())
    }

    fn variable(&mut self, node: Node) -> Result<()> {
        match self.meaning(node.a) {
            Meaning::Local { at, .. } => self.load(at),
            Meaning::With => {
                let withs = std::mem::take(&mut self.state.withs);
                self.emit(op::WVAR, withs.len() as u32);
                self.operand(node.a);
                for &(place, byte) in withs.iter().rev() {
                    if let Some(trail) = &mut self.trail {
                        trail.used(self.words.len(), byte);
                    }
                    let descriptor = self.local_desc(place);
                    self.operand(descriptor);
                }
                self.state.withs = withs;
            }
            _ => {
                let msg = Msg::new("undefined variable '").bytes(self.syms.text(node.a)).text("'");
                return Err(self.fail(node.at, msg));
            }
        }
        Ok(())
    }

    /// `EvalState::mkPos` of N/eval.cc.
    fn current_position(&mut self, at: u32) {
        if !self.is_in_file {
            self.emit(op::K, 0);
            self.operand(NULL);
            return;
        }
        let (line, column) = {
            let mut known = self.origins.lines.borrow_mut();
            known.entry(self.file).or_insert_with(|| Lines::of_file(self.origins, self.path, &self.text)).line_col(at)
        };
        let path = self.code.text_constant(Kind::Str, self.path);
        let mut entries = [
            (sym::COLUMN, self.number_desc(column)),
            (sym::FILE, self.const_desc(path)),
            (sym::LINE, self.number_desc(line)),
        ];
        entries.sort_unstable_by_key(|entry| entry.0);
        let literal = self.push_literal(NONE, &entries);
        self.emit(op::SET, literal);
    }

    /// Nix makes the line and the column when somebody reads them, so they are thunks.
    fn number_desc(&mut self, number: u32) -> u32 {
        let word = self.heap.int(number as i64);
        let start = self.words.len();
        self.emit(op::K, 0);
        self.operand(word);
        self.emit(op::RET, 0);
        desc::thunk(self.finish(start))
    }

    fn call(&mut self, node: Node) -> Result<()> {
        let first = self.words.len();
        self.expr(node.a, false)?;
        if let Some(trail) = &mut self.trail {
            trail.function(first, self.words.len());
        }
        self.at = node.at;
        let count = self.tree.extra[node.b as usize];
        let mut args = self.state.descs.take();
        for i in 1..=count {
            args.push(self.desc(self.tree.extra[(node.b + i) as usize])?);
        }
        self.at = node.at;
        self.emit(op::CALL, count);
        self.words.extend_from_slice(&args);
        self.state.descs.put(args);
        Ok(())
    }

    /// Calls the function that the name of an operator has now.
    fn call_operator(&mut self, name: Sym, at: u32, args: impl FnOnce(&mut Self) -> Result<Vec<u32>>) -> Result<()> {
        // The variable that Nix makes for an operator has no position.
        self.at = NONE;
        match self.meaning(name) {
            Meaning::Local { at, .. } => self.load(at),
            Meaning::Constant(word) => {
                self.emit(op::K, 0);
                self.operand(word);
            }
            _ => unreachable!("no builtin for an operator"),
        }
        let args = args(self)?;
        self.at = at;
        self.emit(op::CALL, args.len() as u32);
        self.words.extend_from_slice(&args);
        Ok(())
    }

    fn operator_desc(&mut self, name: Sym, at: u32) -> Result<u32> {
        if let Some(known) = self.ready_name(name) {
            return Ok(known);
        }
        let start = self.words.len();
        self.variable(Node { kind: NodeKind::Var, at, a: name, b: 0 })?;
        self.emit(op::RET, 0);
        Ok(desc::thunk(self.finish(start)))
    }

    /// The right side comes first, as in `ExprOpUpdate::evalForUpdate` of N/eval.cc. An error about a side that is no set has
    /// no position.
    fn update(&mut self, node: Node) -> Result<()> {
        let (left, right) = ("in the left operand of '//'", "in the right operand of '//'");
        if self.is_small_literal(node.b) {
            let literal = self.side_literal(node.b)?;
            return self.side_of_update(node.a, left, |_| Ok((op::UPDL, literal)));
        }
        if self.is_small_literal(node.a) {
            return self.side_of_update(node.b, right, |this| Ok((op::LUPD, this.side_literal(node.a)?)));
        }
        self.side_of_update(node.b, right, |_| Ok((op::CHKS, 0)))?;
        self.emit(op::PUSH, 0);
        self.side_of_update(node.a, left, |_| Ok((op::UPD, 0)))
    }

    /// Whether this is a literal for `UPDL` and `LUPD`: `SET` would be the only operation for it.
    fn is_small_literal(&mut self, n: NodeId) -> bool {
        let node = self.tree.node(n);
        if node.kind != NodeKind::Set {
            return false;
        }
        let set = self.tree.sets[node.a as usize];
        !set.recursive && set.dynamic == 0 && (1..=SMALL_LITERAL).contains(&set.count) && !self.needs_slots(node.a)
    }

    fn side_literal(&mut self, n: NodeId) -> Result<LitId> {
        let node = self.tree.node(n);
        let literal = self.literal(node.a)?;
        self.note_set(literal, node);
        Ok(literal)
    }

    /// The operation that `last` gives checks the value.
    fn side_of_update(
        &mut self,
        n: NodeId,
        text: &str,
        last: impl FnOnce(&mut Self) -> Result<(u32, u32)>,
    ) -> Result<()> {
        let first = self.words.len();
        self.expr(n, false)?;
        let (op, a) = last(self)?;
        self.at = NONE;
        self.emit(op, a);
        if self.tree.node(n).kind != NodeKind::Update {
            self.within(first, text, self.position(n));
        }
        Ok(())
    }

    /// The positions of both operands of a `+`.
    fn sides_of_sum(&self, node: Node) -> (u32, u32) {
        if self.trail.is_none() {
            return (NONE, NONE);
        }
        let mut lexer = Lexer::new(self.text, node.at as usize + 1);
        lexer.skip_space();
        (start_of(self.tree, self.text, node.a, node.at), lexer.next as u32)
    }

    /// `acc` = the value of an argument of a builtin that an operator stands for. The builtin forces a variable, and it has
    /// no position for this.
    fn argument(&mut self, n: NodeId) -> Result<()> {
        let node = self.tree.node(n);
        if node.kind == NodeKind::Var
            && let Meaning::Local { at, .. } = self.meaning(node.a)
        {
            self.at = NONE;
            self.load(at);
            return Ok(());
        }
        self.expr(n, false)
    }

    fn push_argument(&mut self, n: NodeId) -> Result<()> {
        if self.push_constant(n) {
            return Ok(());
        }
        self.argument(n)?;
        self.emit(op::PUSH, 0);
        Ok(())
    }

    /// Code for the operands of an operator that Nix counts as a call. The result is their length.
    fn operands(&mut self, make: impl FnOnce(&mut Self) -> Result<()>) -> Result<u32> {
        let first = self.words.len();
        self.operators += 1;
        self.state.operators = self.state.operators.max(self.operators);
        self.code.note_operators(self.operators);
        make(self)?;
        self.operators -= 1;
        Ok((self.words.len() - first) as u32)
    }

    /// Whether an operator must be a call: it is another function, or there are too many operators around it.
    fn is_call(&self, operator: Sym) -> bool {
        self.operators == MAX_OPERATORS || self.is_changed(operator)
    }

    fn arithmetic(&mut self, node: Node, name: Sym, op: u32, text: &str) -> Result<()> {
        if self.is_call(name) {
            return self.call_operator(name, node.at, |this| Ok(vec![this.desc(node.a)?, this.desc(node.b)?]));
        }
        let first = self.words.len();
        let length = self.operands(|this| {
            this.push_argument(node.a)?;
            this.argument(node.b)
        })?;
        self.at = node.at;
        self.emit(op, length);
        self.within(first, text, node.at);
        Ok(())
    }

    fn negate(&mut self, node: Node) -> Result<()> {
        let zero = small_int_word(0).expect("a small integer");
        if self.is_call(sym::SUB) {
            return self.call_operator(sym::SUB, node.at, |this| Ok(vec![this.const_desc(zero), this.desc(node.a)?]));
        }
        let first = self.words.len();
        let length = self.operands(|this| {
            this.emit(op::PUSHK, 0);
            this.operand(zero);
            this.argument(node.a)
        })?;
        self.at = node.at;
        self.emit(op::SUB, length);
        self.within(first, "while calling the 'sub' builtin", node.at);
        Ok(())
    }

    fn choice(&mut self, node: Node, tail: bool) -> Result<()> {
        let (yes, no) = (self.tree.extra[node.b as usize], self.tree.extra[node.b as usize + 1]);
        let mut otherwise = Vec::new();
        self.jump(node.a, false, &mut otherwise, "while evaluating a branch condition")?;
        self.two_ways(tail, otherwise, |this| this.expr(yes, tail), |this| this.expr(no, tail))
    }

    /// `first`, then a jump over `second`. The jumps in `to_second` lead to `second`.
    fn two_ways(
        &mut self,
        tail: bool,
        to_second: Vec<usize>,
        first: impl FnOnce(&mut Self) -> Result<()>,
        second: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        first(self)?;
        let mut done = Vec::new();
        if !tail {
            self.emit_jump(op::JMP, &mut done);
        }
        self.land(to_second);
        second(self)?;
        self.land(done);
        Ok(())
    }

    fn let_in(&mut self, node: Node, tail: bool) -> Result<()> {
        self.framed(tail, node.at, |this| {
            let mark = this.open_mark();
            let slots = this.recursive_names(node.a, false, false)?;
            this.state.pairs.put(slots);
            this.expr(node.b, tail)?;
            this.close_scope(mark);
            Ok(())
        })
    }

    fn with(&mut self, node: Node, tail: bool) -> Result<()> {
        self.framed(tail, node.at, |this| {
            let set = this.desc(node.a)?;
            let slot = this.new_slot();
            this.emit(op::SETS, 1);
            this.operand(slot);
            this.operand(set);
            let mark = this.open_mark();
            this.state.withs.push((Local { level: this.level, slot }, node.at));
            let (parent, level) = (this.scope, this.level);
            this.scope = this.code.scopes.push(Scope { parent, level, first: NONE, end: slot, at: node.at });
            this.expr(node.b, tail)?;
            this.state.withs.pop();
            this.close_scope(mark);
            Ok(())
        })
    }

    /// `a.b.c or d`.
    fn select(&mut self, node: Node, tail: bool) -> Result<()> {
        let (path, default) = (self.tree.extra[node.b as usize], self.tree.extra[node.b as usize + 1]);
        let tree = self.tree;
        let names = tree.path(path);
        let is_dynamic = |i: usize| names.get(i).is_some_and(|name| name & DYNAMIC != 0);
        let start = match self.place_of(node.a) {
            Some(SourceAt::Slot(at)) if !is_dynamic(0) && !is_dynamic(1) => Some(at),
            _ => None,
        };
        match start {
            Some(at) => {
                let first = self.words.len();
                self.at = self.position(node.a);
                self.select_local(at);
                self.within(first, SELECTING, self.at);
            }
            None => self.operand_of(node.a, SELECTING)?,
        }
        let first = self.words.len();
        self.at = node.at;
        let has_default = default != NONE;
        let (mut absent, mut ends) = (Vec::new(), Vec::new());
        for (i, &name) in names.iter().enumerate() {
            // A dynamic name is evaluated before the value that has it, so `acc` stays a cell until then.
            let keep_cell = is_dynamic(i + 1);
            if name & DYNAMIC != 0 {
                self.dynamic_part(name)?;
                ends.push(self.words.len());
                self.at = node.at;
                match (has_default, keep_cell) {
                    (false, false) => self.emit(op::SELD, 0),
                    (false, true) => self.emit(op::SELDC, 0),
                    (true, false) => self.emit_jump(op::SELDOR, &mut absent),
                    (true, true) => self.emit_jump(op::SELDCOR, &mut absent),
                }
                continue;
            }
            if has_default {
                absent.push(self.words.len());
            }
            self.emit_named(
                match (has_default, keep_cell) {
                    (false, false) => op::SEL,
                    (false, true) => op::SELC,
                    (true, false) => op::SELOR,
                    (true, true) => op::SELCOR,
                },
                name,
            );
        }
        if !has_default {
            self.end(tail)?;
        } else {
            self.two_ways(tail, absent, |this| this.end(tail), |this| this.expr(default, tail))?;
        }
        self.within_selection(first, names, &ends, node.at);
        Ok(())
    }

    fn has_call(&self, mut at: usize) -> bool {
        while let Some(&word) = self.words.get(at) {
            if word & 0xFF == op::CALL {
                return true;
            }
            at += length_of(word) as usize;
        }
        false
    }

    /// For `Vm::used_pos` of the next operation.
    fn note_used(&mut self, at: u32) {
        if let Some(trail) = &mut self.trail {
            trail.used(self.words.len(), at);
        }
    }

    /// Pushes the set in `acc`, then `acc` = the name for the next operation.
    fn dynamic_part(&mut self, name: u32) -> Result<()> {
        self.emit(op::PUSH, 0);
        let first = self.words.len();
        self.expr(name & !DYNAMIC, false)?;
        self.note_used(self.position(name & !DYNAMIC));
        if self.trail.is_none() && self.has_call(first) {
            self.state.calls_for_names = true;
        }
        Ok(())
    }

    // Conditions.

    /// The value of an operator that gives a Boolean.
    fn condition(&mut self, n: NodeId, tail: bool) -> Result<()> {
        let mut is_false = Vec::new();
        self.jump(n, false, &mut is_false, "")?;
        let constant = |this: &mut Self, word: Word| {
            this.emit(op::K, 0);
            this.operand(word);
            this.end(tail)
        };
        self.two_ways(tail, is_false, |this| constant(this, TRUE), |this| constant(this, FALSE))
    }

    /// Adds jumps for the case that the value of the node is `when`. In the other case, the next operation runs. `text` is
    /// what Nix says about errors of the condition.
    fn jump(&mut self, n: NodeId, when: bool, jumps: &mut Vec<usize>, text: &str) -> Result<()> {
        use NodeKind::*;
        let node = self.tree.node(n);
        let first = self.words.len();
        self.at = node.at;
        match node.kind {
            Not => self.jump(node.a, !when, jumps, "in the argument of '!'"),
            And => self.jump_on_both(node, (false, false), when, jumps, "&&"),
            Or => self.jump_on_both(node, (true, true), when, jumps, "||"),
            Implies => self.jump_on_both(node, (false, true), when, jumps, "->"),
            Equal => self.jump_if_equal(node, when, jumps, "=="),
            NotEqual => self.jump_if_equal(node, !when, jumps, "!="),
            Has => self.jump_if_has(node, when, jumps),
            Less => self.jump_if_less((node.a, node.b), node.at, when, jumps),
            Greater => self.jump_if_less((node.b, node.a), node.at, when, jumps),
            LessEqual => self.jump_if_not_less((node.b, node.a), node.at, when, jumps),
            GreaterEqual => self.jump_if_not_less((node.a, node.b), node.at, when, jumps),
            Int | Float | Text | LongText | Path | RawPath | SearchPath | Var | CurPos | Select | Call | Lambda
            | Let | Set | List | If | Assert | With | Negate | Add | Sub | Mul | Div | Update | Concat
            | Interpolation | InterpolatedPath | Late => self.expr(n, false).map(|()| {
                self.at = self.position(n);
                self.emit_jump(if when { op::JT } else { op::JF }, jumps);
            }),
        }?;
        self.within(first, text, self.position(n));
        Ok(())
    }

    /// `&&`, `||` and `->`. If the left side is `short.0`, the result is `short.1` and the right side is not evaluated.
    fn jump_on_both(
        &mut self,
        node: Node,
        short: (bool, bool),
        when: bool,
        jumps: &mut Vec<usize>,
        operator: &str,
    ) -> Result<()> {
        let (left, right) = self.operand_texts(operator);
        if short.1 == when {
            self.jump(node.a, short.0, jumps, &left)?;
            return self.jump(node.b, when, jumps, &right);
        }
        let mut other = Vec::new();
        self.jump(node.a, short.0, &mut other, &left)?;
        self.jump(node.b, when, jumps, &right)?;
        self.land(other);
        Ok(())
    }

    /// What Nix says about an error in the left or the right operand.
    fn operand_texts(&self, operator: &str) -> (String, String) {
        if self.trail.is_none() {
            return (String::new(), String::new());
        }
        (format!("in the left operand of '{operator}'"), format!("in the right operand of '{operator}'"))
    }

    fn jump_if_equal(&mut self, node: Node, when: bool, jumps: &mut Vec<usize>, operator: &str) -> Result<()> {
        let (left, right) = self.operand_texts(operator);
        let sides = (self.simple_constant(node.b), self.simple_constant(node.a));
        let (other, text, word) = match sides {
            (Some(word), _) => (node.a, left, word),
            (None, Some(word)) => (node.b, right, word),
            (None, None) => {
                self.push(node.a, &left)?;
                self.operand_of(node.b, &right)?;
                self.at = node.at;
                self.emit_jump(if when { op::JEQ } else { op::JNE }, jumps);
                return Ok(());
            }
        };
        self.operand_of(other, &text)?;
        self.at = node.at;
        self.emit_jump(if when { op::JEQK } else { op::JNEK }, jumps);
        self.operand(word);
        Ok(())
    }

    /// A constant that `JEQK` can compare. It is no set, because `==` can force the `type` of the other side then.
    fn simple_constant(&mut self, n: NodeId) -> Option<Word> {
        let node = self.tree.node(n);
        if !matches!(node.kind, NodeKind::Int | NodeKind::Text | NodeKind::Var | NodeKind::List) {
            return None;
        }
        let word = self.constant(node)?;
        let is_simple = matches!(word, NULL | TRUE | FALSE | EMPTY_LIST) || is_symbol(word) || is_small_int(word);
        if is_simple { Some(word) } else { None }
    }

    /// `sides.0 < sides.1`, evaluated in this order. `at` is the operator.
    fn jump_if_less(
        &mut self,
        (left, right): (NodeId, NodeId),
        at: u32,
        when: bool,
        jumps: &mut Vec<usize>,
    ) -> Result<()> {
        if self.is_call(sym::LESS_THAN) {
            self.call_operator(sym::LESS_THAN, at, |this| Ok(vec![this.desc(left)?, this.desc(right)?]))?;
            self.emit_jump(if when { op::JT } else { op::JF }, jumps);
            return Ok(());
        }
        let first = self.words.len();
        let length = self.operands(|this| {
            this.push_argument(left)?;
            this.argument(right)
        })?;
        self.at = at;
        self.emit_jump(if when { op::JLT } else { op::JNLT }, jumps);
        self.operand(length);
        self.within(first, "while calling the 'lessThan' builtin", at);
        Ok(())
    }

    /// `<=` and `>=` are `!` and a `<` for Nix.
    fn jump_if_not_less(&mut self, sides: (NodeId, NodeId), at: u32, when: bool, jumps: &mut Vec<usize>) -> Result<()> {
        let first = self.words.len();
        self.jump_if_less(sides, at, !when, jumps)?;
        self.within(first, "in the argument of '!'", at);
        Ok(())
    }

    fn jump_if_has(&mut self, node: Node, when: bool, jumps: &mut Vec<usize>) -> Result<()> {
        let tree = self.tree;
        let (last, first) = tree.path(node.b).split_last().expect("a name");
        let mut absent = Vec::new();
        self.operand_of(node.a, "in the argument of '?'")?;
        let at = self.position(node.a);
        self.at = at;
        for &name in first {
            if name & DYNAMIC != 0 {
                self.dynamic_part(name)?;
                self.at = at;
                self.emit_jump(op::SELDOR, &mut absent);
            } else {
                absent.push(self.words.len());
                self.emit_named(op::SELOR, name);
            }
        }
        if last & DYNAMIC != 0 {
            self.dynamic_part(*last)?;
            self.at = at;
            if when {
                self.emit_jump(op::JHASD, jumps);
            } else {
                let mut has = Vec::new();
                self.emit_jump(op::JHASD, &mut has);
                self.emit_jump(op::JMP, jumps);
                self.land(has);
            }
        } else {
            jumps.push(self.words.len());
            self.emit_named(if when { op::JHAS } else { op::JNHAS }, *last);
        }
        if when {
            self.land(absent);
        } else {
            jumps.append(&mut absent);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::code::OPERATIONS;
    use crate::testing::{eval, vm};

    /// Together they need each operation of `code.rs`.
    const CASES: [(&str, &str); 26] = [
        ("let a = 1; f = x: a + x; in f 2", "3"),
        ("let a = b; b = c; c = 1; in [ a b ]", "[ 1 1 ]"),
        ("let s = { a.b = 1; }; in (x: x.a.b) s", "1"),
        ("let s = { a = 1; }; in [ (s.b or 2) ((x: x.a or 3) s) ]", "[ 2 1 ]"),
        ("let s = { a.b = 1; }; f = m: n: [ s.a.${n} s.${m}.${n} (s.${m}.${n} or 2) ]; in f \"a\" \"b\"", "[ 1 1 1 ]"),
        ("let s = { a.b = 1; }; n = \"c\"; in s.a.${n} or (s.${n}.${n} or 5)", "5"),
        ("let s = { a = 1; }; n = \"b\"; in [ (s ? a) (s ? b) (s ? ${n}) (!(s ? a)) ]", "[ true false false false ]"),
        (
            "let f = s: if s ? a then 1 else if !(s ? b) then 2 else 3; in [ (f { a = 1; }) (f { }) (f { b = 1; }) ]",
            "[ 1 2 3 ]",
        ),
        (
            "let f = a: b: if a && b then 1 else if a || b then 2 else 3; in [ (f true true) (f true false) (f false false) ]",
            "[ 1 2 3 ]",
        ),
        (
            "let f = x: if x == null then 1 else if x != \"a\" then 2 else 3; in [ (f null) (f 1) (f \"a\") ]",
            "[ 1 2 3 ]",
        ),
        ("let f = a: b: if a == b then 1 else if a != 4 && a != b then 2 else 3; in [ (f 1 1) (f 1 2) ]", "[ 1 2 ]"),
        ("let f = a: b: if a < b then 1 else if a <= b then 2 else 3; in [ (f 1 2) (f 2 2) (f 3 2) ]", "[ 1 2 3 ]"),
        ("let f = a: b: [ (a + b) (a - b) (a * b) (a / b) (-a) ]; in f 7 2", "[ 9 5 14 3 -7 ]"),
        ("let f = a: \"x${a}y\" + a; in f \"1\"", "\"x1y1\""),
        ("let f = a: /. + \"/b/${a}\"; in [ (f \"c\") (/b/${\"c\"}/d) ]", "[ /b/c /b/c/d ]"),
        ("let f = a: b: a // b; in f { a = 1; c = 3; } { a = 2; }", "{ a = 2; c = 3; }"),
        (
            "let f = a: [ (a // { b = a; }) ({ b = 2; } // a) ]; in map f [ { } { a = 1; } { a = 1; b = 1; } ]",
            "[ [ { b = { }; } { b = 2; } ] [ { a = 1; b = { a = 1; }; } { a = 1; b = 2; } ] \
             [ { a = 1; b = { a = 1; b = 1; }; } { a = 1; b = 1; } ] ]",
        ),
        ("let f = a: b: a ++ b ++ [ 3 ]; in f [ 1 ] [ 2 ]", "[ 1 2 3 ]"),
        ("let f = n: { a = 1; ${n} = 2; ${null} = 3; }; in f \"b\"", "{ a = 1; b = 2; }"),
        ("let f = s: with s; let g = y: a + y; in g 1; in f { a = 1; }", "2"),
        ("let f = x: (let y = x + 1; in y * 2) + 1; in f 1", "5"),
        ("let f = x: assert x > 1; x; in f 2", "2"),
        ("let f = x: { a = y: x; }; in (f 1).a 2", "1"),
        ("(x: y: z: if x then (a: a) else y) false (b: b + 1) 0 4", "5"),
        ("rec { a = b; b = 1; __overrides = { b = 2; }; }.a", "2"),
        ("let f = x: x; in f (rec { a = 1; c = a; }).c", "1"),
    ];

    /// A variable so many frames up that its depth does not fit in `LOCD`.
    fn deep() -> String {
        let mut text = "x: ".to_string();
        (0..300).for_each(|i| text += &format!("(y{i}: "));
        text += "x";
        (0..300).for_each(|_| text += ") 0");
        format!("({text}) 7")
    }

    #[test]
    fn large_list() {
        for n in [99, 100, 101, 200, 201, 350] {
            let items: String = (0..n).map(|i| format!("(f {i}) ")).collect();
            let text =
                format!("let f = x: x + 1; l = [ {items}]; in [ (builtins.length l) (l == builtins.genList f {n}) ]");
            assert_eq!(eval(&text), format!("[ {n} true ]"));
        }
    }

    /// A literal that makes its cells late.
    fn large() -> String {
        let names: String = (0..2000).map(|i| format!("n{i} = x + {i}; ")).collect();
        let parts = "s.n7 (s // { n7 = 0; }).n7 (s ? n1999) (length (attrValues s)) (length (attrNames s))";
        format!("with builtins; let f = x: {{ {names}}}; s = f 1; in [ {parts} (mapAttrs (n: v: v) s).n8 ]")
    }

    #[test]
    fn each_operation_runs() {
        for (expression, expected) in CASES {
            assert_eq!(eval(expression), expected, "{expression}");
        }
        assert_eq!(eval(&deep()), "7");
        assert_eq!(eval(&large()), "[ 8 0 true 2000 2000 9 ]");
    }

    #[test]
    fn each_operation_is_made() {
        let (_lock, mut vm) = vm();
        // The code of a late value replaces its `LATE`, so nobody may need `b`.
        let list = "1 ".repeat(100);
        let long = format!("{{ a = [ {list} ]; b = [ {list} ]; }}.a");
        for text in CASES.map(|case| case.0.to_string()).into_iter().chain([deep(), large(), long]) {
            let value = vm.eval_text(text.as_bytes(), b"/");
            assert!(vm.deep(value).is_ok(), "{text}");
        }
        let code: String = (0..vm.code.bodies.len()).map(|body| vm.show_body(body)).collect();
        let made = |name: &str| code.lines().any(|line| line.split_whitespace().nth(1) == Some(name));
        let absent: Vec<&str> = OPERATIONS.iter().map(|operation| operation.name).filter(|name| !made(name)).collect();
        assert_eq!(absent, [""; 0]);
    }

    /// The results are from Nix 2.36.0.
    #[test]
    fn names_and_operators() {
        let cases = [
            ("let __lessThan = a: b: 5; in 1 < 2", "5"),
            ("let __lessThan = a: b: 5; in 1 > 2", "5"),
            ("let __lessThan = a: b: a == 2; in [ (1 > 2) (1 >= 2) (1 <= 2) ]", "[ true true false ]"),
            (
                "let __lessThan = a: b: 5; in if 1 >= 2 then 1 else 2",
                "error: expected a Boolean but found an integer: 5",
            ),
            ("let __sub = a: b: [ a b ]; in [ (1 - 2) (-3) ]", "[ [ 1 2 ] [ 0 3 ] ]"),
            (r#"let __mul = a: b: "m"; __div = a: b: "d"; in [ (1 * 2) (1 / 2) ]"#, r#"[ "m" "d" ]"#),
            ("let __findFile = a: b: b; __nixPath = 1; in <a/b>", r#""a/b""#),
            ("let a = [ b ]; b = x: x; in a == [ b ]", "true"),
            ("({ a ? [ b ], b ? (x: x) }: a == [ b ]) { }", "true"),
            ("let a = b; b = x: x; in [ a ] == [ b ]", "false"),
            ("let s = rec { b = a; a = x: x; }; in { x = s.a; } == { x = s.b; }", "false"),
            ("let f = x: y: { a }: a; in f 1 2 { b = 1; }", "error: function 'f' called without required argument 'a'"),
            (r#"{ ${"f"} = { a }: a; }.f { }"#, "error: function 'f' called without required argument 'a'"),
            (
                "({ f ? ({ a }: a) }: f { }) { }",
                "error: function 'anonymous lambda' called without required argument 'a'",
            ),
            (
                r#"{ a = 1; b = [ 1 ]; c = { }; d = x: x; e = "${"x"}"; f = [ ]; g = -1; } + 1"#,
                "error: cannot coerce a set to a string: { a = 1; b = «thunk»; c = «thunk»; d = «thunk»; e = «thunk»; f = [ ]; g = «thunk»; }",
            ),
            (
                r#""" + { a = [ 1 ]; b = { }; c = x: x; d = [ ]; e = null; f = 1.5; g = /a; i = "x"; }"#,
                r#"error: cannot coerce a set to a string: { a = «thunk»; b = «thunk»; c = «thunk»; d = [ ]; e = null; f = 1.5; g = /a; i = "x"; }"#,
            ),
            (
                "rec { a = 1; b = a; __overrides = { a = 2; c = 3; }; }",
                "{ __overrides = { a = 2; c = 3; }; a = 2; b = 2; c = 3; }",
            ),
            ("rec { __overrides = { a = b; }; a = 1; b = 5; }.a", "5"),
            (
                "let a = 1; in rec { inherit a; b = a; __overrides.a = 3; }",
                "{ __overrides = { a = 3; }; a = 3; b = 3; }",
            ),
            (r#"rec { a = 1; ${"b" + ""} = a; }"#, "{ a = 1; b = 1; }"),
            (r#"let s = "x"; in rec { ${s} = 1; y = s; s = 2; }"#, "error: expected a string but found an integer: 2"),
            ("({ a ? b, b ? 1, ... }@s: [ a b (s ? a) ]) { c = 1; }", "[ 1 1 false ]"),
            ("({ a, b ? a }@s: s) { a = 1; }", "{ a = 1; }"),
            ("with { a = 1; b = 2; }; with { a = 3; }; [ a b ]", "[ 3 2 ]"),
            ("let a = 1; in with { a = 2; }; a", "1"),
            ("with { a = 1; }; let a = 2; in a", "2"),
            ("with { a = 1; }; rec { b = a; a = 3; }", "{ a = 3; b = 3; }"),
            ("with { a = 1; }; { inherit a; b = { inherit a; }; }", "{ a = 1; b = { a = 1; }; }"),
            ("let inherit ({ a = 1; }) a; b = a; in b", "1"),
            ("let a = 1; in { inherit a; } // (let a = 2; in { inherit a; })", "{ a = 2; }"),
            ("{ a.b = 1; a.c = 2; a = { d = 3; }; }", "{ a = { b = 1; c = 2; d = 3; }; }"),
            ("let x = 1; in { x = { inherit x; y.x = x; }; }", "{ x = { x = 1; y = { x = 1; }; }; }"),
        ];
        for (expression, expected) in cases {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }
}
