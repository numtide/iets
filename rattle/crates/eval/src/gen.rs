//! Makes code from a tree.
//!
//! A function has one frame. The slots of a `let`, a `rec` or a `with` in its body lie in the same frame. A thunk has no
//! frame, so it starts one with `ENTER` if it needs slots. A slot is filled once: slot numbers are not used again.
//!
//! The same text and the same scope must give the same code, because `recompile` depends on it.

use crate::code::*;
use crate::error::Msg;
use crate::heap::{Heap, header};
use crate::origin::Origins;
use crate::parse::*;
use crate::shape::Shapes;
use crate::sym::{self, Syms};
use crate::table::{NumberMap, pair};
use crate::vm::Vm;
use crate::word::*;

/// What a name means now, in `GenState::names`.
mod entry {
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

/// At most this many arguments go to one frame, for `a: b: c: …`.
const MAX_ARITY: u16 = 6;
/// A ready literal has at most so many items, and nests at most so deep.
const READY_ITEMS: u32 = 8;
const READY_DEPTH: u32 = 2;
/// A larger frame could jump over the guard at the end of the operand stack.
const MAX_STACK_FRAME: u32 = 0xFFFF;

/// The fields of `Vm` for this module.
pub struct GenState {
    /// By symbol.
    names: Vec<u64>,
    /// The index in `Code::consts` of a word.
    consts: NumberMap,
    tree: Option<Box<Tree>>,
    words: Vec<u32>,
    /// `names` has the names of this scope now.
    scope: u32,
    /// Their old entries, in the order of the changes.
    outer: Vec<(Sym, u64)>,
    withs: Vec<Local>,
    sources: Vec<SourceAt>,
}

impl GenState {
    pub fn new() -> GenState {
        GenState {
            names: Vec::new(),
            consts: NumberMap::new(1 << 14),
            tree: Some(Box::new(Tree::new())),
            words: Vec::new(),
            scope: 0,
            outer: Vec::new(),
            withs: Vec::new(),
            sources: Vec::new(),
        }
    }

    /// Defines a name for all files.
    pub fn define(&mut self, name: Sym, value: Word) {
        self.make_room(name as usize + 1);
        self.names[name as usize] = entry::CONSTANT | entry::BUILTIN | value as u64;
    }

    /// The names that `define` got, by symbol.
    pub fn global_names(&self) -> impl Iterator<Item = Sym> + '_ {
        let is_global = |entry: &u64| entry & entry::BUILTIN != 0 && entry & entry::CONSTANT != 0;
        self.names.iter().enumerate().filter(move |(_, entry)| is_global(entry)).map(|(name, _)| name as Sym)
    }

    fn make_room(&mut self, symbols: usize) {
        if self.names.len() < symbols {
            self.names.resize(symbols + 1024, entry::UNKNOWN);
        }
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

/// The slots of a frame: how many are in use.
struct Frame {
    slots: u32,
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
    /// Show values as Nix does without `--strict`: some that could be ready must be thunks.
    lazy_print: bool,
    file: FileId,
    /// The code of the bodies that are not complete, one after the other.
    words: Vec<u32>,
    level: u32,
    scope: u32,
    frames: Vec<Frame>,
    /// This body has a frame of its own.
    has_frame: bool,
    error: Option<SyntaxError>,
}

impl Vm {
    /// `extra` has the names of `scopedImport`.
    pub fn compile_file(&mut self, f: FileId, extra: &[(Sym, Word)]) -> std::result::Result<BodyId, SyntaxError> {
        let mut tree = self.generator.tree.take().expect("one compile at a time");
        let file = self.files.file(f);
        let late = self.options.late && !self.checks.is_exact(f);
        let parsed = parse(file.text, &mut self.syms, file.dir, late, &mut tree);
        let scope = self.scope_of_names(extra);
        let made = parsed.and_then(|()| {
            self.code.units.push(Unit { pc: self.code.end(), body: self.code.bodies.len(), file: f, late: NONE });
            self.with_gen(&tree, f, scope, 0, |r#gen| r#gen.thunk(tree.root))
        });
        self.generator.tree = Some(tree);
        self.verify_new_bodies();
        made
    }

    /// Makes the code of a late value. The result is its address.
    #[inline(never)]
    pub fn compile_late(&mut self, late: u32) -> std::result::Result<u32, SyntaxError> {
        let Late { file: f, start, end, scope, level, .. } = self.code.lates.get(late);
        let mut tree = self.generator.tree.take().expect("one compile at a time");
        let file = self.files.file(f);
        let parsed = parse_at(file.text, start, end, &mut self.syms, file.dir, &mut tree);
        let made = parsed.and_then(|()| {
            self.code.units.push(Unit { pc: self.code.end(), body: self.code.bodies.len(), file: f, late });
            self.with_gen(&tree, f, scope, level, |r#gen| {
                r#gen.expr(tree.root, true)?;
                Ok(r#gen.code.place_late(late, &r#gen.words))
            })
        });
        self.generator.tree = Some(tree);
        self.verify_new_bodies();
        made
    }

    /// Compiles a body again and gives `(word offset, byte)` for its operations. It makes no code.
    ///
    /// NOT DONE (team C). `Unit` and `Late` have what it needs.
    pub fn recompile(&mut self, _b: BodyId, _marks: &mut Vec<(u32, u32)>) {}

    fn scope_of_names(&mut self, names: &[(Sym, Word)]) -> u32 {
        if names.is_empty() {
            return 0;
        }
        let entries: Vec<(Sym, u64)> =
            names.iter().map(|&(name, word)| (name, entry::CONSTANT | word as u64)).collect();
        let first = self.code.scope_names.extend(&entries);
        let end = self.code.scope_names.len();
        self.code.scopes.push(Scope { parent: 0, level: 0, first, end })
    }

    fn with_gen<T>(
        &mut self,
        tree: &Tree,
        file: FileId,
        scope: u32,
        level: u32,
        make: impl FnOnce(&mut Gen) -> Result<T>,
    ) -> std::result::Result<T, SyntaxError> {
        self.generator.make_room(self.syms.len());
        self.generator.enter_scope(scope, &self.code);
        self.generator.sources.clear();
        self.generator.sources.resize(tree.sources.len(), SourceAt::Constant(NULL));
        let mut words = std::mem::take(&mut self.generator.words);
        words.clear();
        let mut r#gen = Gen {
            syms: &self.syms,
            heap: &mut self.heap,
            shapes: &mut self.shapes,
            origins: &mut self.origins,
            code: &mut self.code,
            state: &mut self.generator,
            tree,
            lazy_print: self.options.lazy_print,
            file,
            words,
            level,
            scope,
            frames: Vec::new(),
            has_frame: false,
            error: None,
        };
        let made = make(&mut r#gen);
        let Gen { words, error, .. } = r#gen;
        self.generator.words = words;
        made.map_err(|Bad| {
            // Some names are still those of an inner scope.
            self.generator.leave_scope();
            error.expect("an error")
        })
    }

    fn verify_new_bodies(&mut self) {
        if !cfg!(debug_assertions) {
            return;
        }
        let Some(&unit) = self.code.units.last() else { return };
        let own = if unit.late == NONE { None } else { Some(self.code.lates.get(unit.late).body) };
        for body in (unit.body..self.code.bodies.len()).chain(own) {
            if let Err(error) = self.code.verify(body) {
                panic!("{error}\n{}", self.code.show(body, &self.syms));
            }
        }
    }
}

impl GenState {
    fn leave_scope(&mut self) {
        while let Some((name, old)) = self.outer.pop() {
            self.names[name as usize] = old;
        }
        self.withs.clear();
        self.scope = 0;
    }

    /// Gives `names` and `withs` the names of a scope.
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
        for Scope { level, first, end, .. } in chain.into_iter().rev() {
            if first == NONE {
                self.withs.push(Local { level, slot: end });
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
        let old = std::mem::replace(&mut self.names[name as usize], new);
        self.outer.push((name, old));
    }

    fn unbind(&mut self, mark: usize) {
        while self.outer.len() > mark {
            let (name, old) = self.outer.pop().expect("a name");
            self.names[name as usize] = old;
        }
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

    #[inline(always)]
    fn emit(&mut self, op: u32, a: u32) {
        debug_assert!(a < 1 << 24);
        self.words.push(operation(op, a));
    }

    #[inline(always)]
    fn operand(&mut self, word: u32) {
        self.words.push(word);
    }

    /// `op`, name, a new cache.
    fn emit_named(&mut self, op: u32, name: Sym) {
        let cache = self.code.caches.push(NEW_CACHE);
        self.words.extend_from_slice(&[operation(op, 0), name, cache]);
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
            assert!(distance < 1 << 24, "a jump that is too long");
            self.words[jump] |= (distance as u32) << 8;
        }
    }

    fn finish(&mut self, start: usize, body: Body) -> BodyId {
        let number = self.code.push_body(&self.words[start..], body);
        self.words.truncate(start);
        number
    }

    fn thunk(&mut self, n: NodeId) -> Result<BodyId> {
        let start = self.words.len();
        let had_frame = std::mem::replace(&mut self.has_frame, false);
        self.expr(n, true)?;
        self.has_frame = had_frame;
        Ok(self.finish(start, Body::THUNK))
    }

    fn late(&mut self, node: Node) -> BodyId {
        let (start, end) = (node.a, node.b);
        self.code.push_late(Late { file: self.file, start, end, scope: self.scope, level: self.level, body: 0 })
    }

    // Names.

    fn new_slot(&mut self) -> u32 {
        let frame = self.frames.last_mut().expect("a frame");
        frame.slots += 1;
        frame.slots - 1
    }

    fn bind(&mut self, name: Sym, slot: u32, ready: bool) {
        self.state.bind(name, entry::local(self.level, slot, ready));
    }

    fn set_ready(&mut self, name: Sym) {
        self.state.names[name as usize] |= 1;
    }

    fn mark(&self) -> Mark {
        Mark { names: self.state.outer.len(), scope: self.scope }
    }

    /// Makes a scope of the names since the mark, for late values.
    fn open_scope(&mut self, mark: &Mark) {
        let first = self.code.scope_names.len();
        for i in mark.names..self.state.outer.len() {
            let name = self.state.outer[i].0;
            // A late value runs after all slots are filled.
            let entry = self.state.names[name as usize] | 1;
            self.code.scope_names.push((name, entry));
        }
        let end = self.code.scope_names.len();
        self.scope = self.code.scopes.push(Scope { parent: self.scope, level: self.level, first, end });
    }

    fn close_scope(&mut self, mark: Mark) {
        self.state.unbind(mark.names);
        self.scope = mark.scope;
    }

    #[inline(always)]
    fn meaning(&self, name: Sym) -> Meaning {
        let found = self.state.names[name as usize];
        if found & entry::CONSTANT != 0 {
            return Meaning::Constant(found as u32);
        }
        if found != entry::UNKNOWN {
            let at = Local { level: (found >> 32) as u32, slot: found as u32 >> 1 };
            return Meaning::Local { at, ready: found & 1 != 0 };
        }
        if self.state.withs.is_empty() { Meaning::Unknown } else { Meaning::With }
    }

    /// Nix looks up the function of an operator by name, and only a `let` or the like can change it, not a `with`.
    fn is_changed(&self, operator: Sym) -> bool {
        self.state.names[operator as usize] & entry::BUILTIN == 0
    }

    // Constants and descriptors.

    /// The value of a node that needs no code.
    fn constant(&mut self, node: Node) -> Option<Word> {
        Some(match node.kind {
            NodeKind::Int => self.heap.int(((node.b as u64) << 32 | node.a as u64) as i64),
            NodeKind::Float => self.heap.float(self.tree.floats[node.a as usize]),
            NodeKind::Text => sym_word(node.a),
            NodeKind::LongText => self.heap.string(self.tree.text(node.a), 0),
            NodeKind::Path | NodeKind::RawPath => self.heap.path(self.tree.text(node.a)),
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
            self.state.consts.insert(word as u64, index);
            index
        });
        desc::make(desc::CONST, index)
    }

    fn local_desc(&mut self, at: Local) -> u32 {
        let depth = self.level - at.level;
        if at.slot <= MAX_LOCAL_SLOT && depth <= desc::MAX_LOCAL_DEPTH {
            return desc::local(at.slot, depth);
        }
        desc::make(desc::WIDE_LOCAL, self.code.descs.extend(&[at.slot, depth]))
    }

    /// How to fill a slot, an argument or an item with the value of a node.
    fn desc(&mut self, n: NodeId) -> Result<u32> {
        self.named_desc(n, NONE)
    }

    /// `name` is the name of a binding. A function shows it in errors.
    fn named_desc(&mut self, n: NodeId, name: Sym) -> Result<u32> {
        let node = self.tree.node(n);
        if self.lazy_print && matches!(node.kind, NodeKind::Set | NodeKind::Lambda) {
            return Ok(desc::make(desc::THUNK, self.thunk(n)?));
        }
        if let Some(word) = self.constant(node) {
            return Ok(self.const_desc(word));
        }
        match node.kind {
            NodeKind::Var => {
                if let Meaning::Local { at, ready: true } = self.meaning(node.a) {
                    return Ok(self.local_desc(at));
                }
            }
            NodeKind::Late => return Ok(desc::make(desc::THUNK, self.late(node))),
            NodeKind::Lambda => return Ok(desc::make(desc::FUNCTION, self.function(node, name)?)),
            NodeKind::Set if self.is_ready(n, READY_DEPTH) => {
                return Ok(desc::make(desc::READY_SET, self.literal(node.a)?));
            }
            NodeKind::List if !self.lazy_print && self.is_ready(n, READY_DEPTH) => {
                let mut items = vec![node.b];
                self.items(node, &mut items)?;
                return Ok(desc::make(desc::READY_LIST, self.code.descs.extend(&items)));
            }
            _ => {}
        }
        Ok(desc::make(desc::THUNK, self.thunk(n)?))
    }

    /// Whether the value can be made at once: only constants and filled slots are in it.
    fn is_ready(&self, n: NodeId, depth: u32) -> bool {
        let node = self.tree.node(n);
        match node.kind {
            NodeKind::Int | NodeKind::Float | NodeKind::Text | NodeKind::LongText | NodeKind::Path => true,
            NodeKind::Var => matches!(self.meaning(node.a), Meaning::Constant(_) | Meaning::Local { ready: true, .. }),
            NodeKind::Set => {
                let set = self.tree.sets[node.a as usize];
                let is_plain = !set.recursive && set.dynamic == 0 && set.sources == NONE;
                set.count == 0
                    || depth > 0
                        && is_plain
                        && set.count <= READY_ITEMS
                        && self.tree.bindings_of(node.a).all(|binding| self.is_ready(binding.value, depth - 1))
            }
            NodeKind::List => {
                node.b == 0
                    || depth > 0
                        && node.b <= READY_ITEMS
                        && self.list_items(node).iter().all(|&item| self.is_ready(item, depth - 1))
            }
            _ => false,
        }
    }

    fn list_items(&self, node: Node) -> &[NodeId] {
        &self.tree.extra[node.a as usize..][..node.b as usize]
    }

    /// Adds the descriptors of the items of a list.
    fn items(&mut self, node: Node, to: &mut Vec<u32>) -> Result<()> {
        for i in 0..node.b {
            to.push(self.desc(self.tree.extra[(node.a + i) as usize])?);
        }
        Ok(())
    }

    // Functions.

    fn function(&mut self, node: Node, name: Sym) -> Result<BodyId> {
        let start = self.words.len();
        let had_frame = std::mem::replace(&mut self.has_frame, true);
        let mark = self.mark();
        self.level += 1;
        self.frames.push(Frame { slots: 0 });
        let lambda = self.tree.lambdas[node.a as usize];
        let (mut body, inner) =
            if lambda.formals.0 == NONE { self.arguments(lambda, &mark) } else { self.pattern(lambda, &mark)? };
        self.expr(inner, true)?;
        let slots = self.frames.pop().expect("a frame").slots;
        self.check_frame(slots, node.at)?;
        body.header = header(Kind::Frame, slots);
        body.in_heap = (slots > MAX_STACK_FRAME || self.captures_frame(start)) as u16;
        self.level -= 1;
        self.has_frame = had_frame;
        self.close_scope(mark);
        let number = self.finish(start, body);
        if name != NONE {
            self.code.names.push((number, FunctionName { name }));
        }
        Ok(number)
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
        let mut defaults = Vec::with_capacity(formals.len());
        for formal in formals {
            defaults.push(if formal.default == NONE { NONE } else { self.named_desc(formal.default, formal.name)? });
            self.set_ready(formal.name);
        }
        let names = formals.iter().map(|formal| formal.name).collect();
        self.code.forms.push(Form { names, defaults, ellipsis: lambda.ellipsis });
        let form = self.code.forms.len() as u32 - 1;
        Ok((Body { arity: 1, form, ..Body::THUNK }, lambda.body))
    }

    /// Whether the first operation of a body surely keeps its frame. Such a frame starts in the heap, so nobody copies it.
    fn captures_frame(&self, start: usize) -> bool {
        let keeps = |&descriptor: &u32| matches!(descriptor & 7, desc::THUNK | desc::FUNCTION);
        let (op, a) = (self.words[start] & 0xFF, (self.words[start] >> 8) as usize);
        match op {
            op::SETS => self.words[start + 2..][..a].iter().any(keeps),
            op::LIST => self.words[start + 1..][..a].iter().any(keeps),
            op::SET => {
                let lit = self.code.lits.get(a as u32);
                self.code.descs.all()[lit.desc as usize..][..lit.n as usize].iter().any(keeps)
            }
            _ => false,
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
        self.frames.push(Frame { slots: 0 });
        let enter = self.words.len();
        self.emit(op::ENTER, 0);
        make(self)?;
        let slots = self.frames.pop().expect("a frame").slots;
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
            let literal = self.literal(node.a)?;
            self.emit(op::SET, literal);
            self.dynamic_names(node.a)?;
        } else {
            self.framed(tail, node.at, |this| {
                let mark = this.mark();
                if set.recursive {
                    this.recursive_set(node.a)?;
                } else {
                    this.fill_sources(node.a)?;
                    let literal = this.literal(node.a)?;
                    this.emit(op::SET, literal);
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
    fn inherited(&mut self, source: u32, name: Sym) -> u32 {
        let start = self.words.len();
        match self.state.sources[source as usize] {
            SourceAt::Constant(word) => {
                self.emit(op::K, 0);
                self.operand(word);
            }
            SourceAt::Slot(at) => self.select_local(at),
        }
        self.emit_named(op::SEL, name);
        self.emit(op::RET, 0);
        desc::make(desc::THUNK, self.finish(start, Body::THUNK))
    }

    /// The names of a set that is not recursive, without its dynamic names.
    fn literal(&mut self, set: u32) -> Result<LitId> {
        let tree = self.tree;
        let mut entries = Vec::with_capacity(tree.sets[set as usize].count as usize);
        for binding in tree.bindings_of(set).filter(|binding| binding.name & DYNAMIC == 0) {
            let descriptor = match binding.kind {
                BindingKind::InheritedFrom => self.inherited(binding.value, binding.name),
                _ => self.named_desc(binding.value, binding.name)?,
            };
            entries.push((binding.name, descriptor));
        }
        entries.sort_unstable_by_key(|&(name, descriptor)| pair(name, descriptor));
        Ok(self.push_literal(&entries))
    }

    fn push_literal(&mut self, entries: &[(Sym, u32)]) -> LitId {
        let names: Vec<Sym> = entries.iter().map(|entry| entry.0).collect();
        let descs: Vec<u32> = entries.iter().map(|entry| entry.1).collect();
        let shape = self.shapes.intern(&names);
        let desc = self.code.descs.extend(&descs);
        let origin = self.origins.literal(self.code.lits.len());
        self.code.lits.push(Lit { shape, n: names.len() as u32, desc, origin })
    }

    fn recursive_set(&mut self, set: u32) -> Result<()> {
        let has_overrides = self.tree.bindings_of(set).any(|binding| binding.name == sym::OVERRIDES);
        let slots = self.recursive_names(set, has_overrides)?;
        let entries: Vec<(Sym, u32)> =
            slots.iter().map(|&(name, slot)| (name, self.local_desc(Local { level: self.level, slot }))).collect();
        let literal = self.push_literal(&entries);
        if !has_overrides {
            self.emit(op::SET, literal);
            return Ok(());
        }
        let overrides = slots.iter().find(|entry| entry.0 == sym::OVERRIDES).expect("__overrides").1;
        self.load(Local { level: self.level, slot: overrides });
        self.emit(op::OVERRIDE, literal);
        Ok(())
    }

    /// Gives each name of a `rec` or a `let` a slot, and fills the slots in the order of the symbols, as Nix does.
    ///
    /// `__overrides` can change a slot, so with it, no other slot may have a copy of a value.
    fn recursive_names(&mut self, set: u32, all_thunks: bool) -> Result<Vec<(Sym, u32)>> {
        let mark = self.mark();
        let tree = self.tree;
        let mut names = Vec::with_capacity(tree.sets[set as usize].count as usize);
        for binding in tree.bindings_of(set).filter(|binding| binding.name & DYNAMIC == 0) {
            // `inherit x` means the `x` outside, so it comes before the new names.
            let outer = if binding.kind == BindingKind::Inherited { self.desc(binding.value)? } else { NONE };
            names.push((binding, outer));
        }
        names.sort_unstable_by_key(|(binding, _)| binding.name);
        let mut slots = Vec::with_capacity(names.len());
        for (binding, _) in &names {
            let slot = self.new_slot();
            self.bind(binding.name, slot, false);
            slots.push((binding.name, slot));
        }
        self.open_scope(&mark);
        self.fill_sources(set)?;
        if names.is_empty() {
            return Ok(slots);
        }
        let mut descs = Vec::with_capacity(names.len());
        for (binding, outer) in names {
            descs.push(match binding.kind {
                BindingKind::Inherited => outer,
                BindingKind::InheritedFrom => self.inherited(binding.value, binding.name),
                BindingKind::Plain if all_thunks => self.thunk_desc(binding.value)?,
                BindingKind::Plain => self.named_desc(binding.value, binding.name)?,
            });
            self.set_ready(binding.name);
        }
        self.emit(op::SETS, descs.len() as u32);
        self.operand(slots[0].1);
        self.words.extend_from_slice(&descs);
        Ok(slots)
    }

    fn thunk_desc(&mut self, n: NodeId) -> Result<u32> {
        let node = self.tree.node(n);
        let body = if node.kind == NodeKind::Late { self.late(node) } else { self.thunk(n)? };
        Ok(desc::make(desc::THUNK, body))
    }

    /// Adds the dynamic names to the set in `acc`, in the order of the source.
    fn dynamic_names(&mut self, set: u32) -> Result<()> {
        if self.tree.sets[set as usize].dynamic == 0 {
            return Ok(());
        }
        let tree = self.tree;
        for (i, binding) in tree.bindings_of(set).filter(|binding| binding.name & DYNAMIC != 0).enumerate() {
            self.emit(op::PUSH, 0);
            self.expr(binding.name & !DYNAMIC, false)?;
            let value = self.desc(binding.value)?;
            self.emit(op::ADYN, i as u32);
            self.operand(value);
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
            self.words.extend_from_slice(&[operation(op::WIDE, 0), at.slot, depth]);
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

    /// Pushes the value of a node.
    fn push(&mut self, n: NodeId) -> Result<()> {
        if let Some(word) = self.constant(self.tree.node(n)) {
            self.emit(op::PUSHK, 0);
            self.operand(word);
            return Ok(());
        }
        self.expr(n, false)?;
        self.emit(op::PUSH, 0);
        Ok(())
    }

    /// Pushes a part of a string, a path or a sum.
    fn push_part(&mut self, n: NodeId, flags: u32) -> Result<()> {
        if let Some(word) = self.constant(self.tree.node(n))
            && self.is_plain_part(word, flags)
        {
            self.emit(op::PUSHK, 0);
            self.operand(word);
            return Ok(());
        }
        self.expr(n, false)?;
        self.emit(op::PUSHS, flags);
        Ok(())
    }

    /// Whether `PUSHS` leaves a constant as it is.
    fn is_plain_part(&self, word: Word, flags: u32) -> bool {
        self.heap.is_string(word)
            || flags & part::FIRST != 0 && (self.heap.as_number(word).is_some() || self.heap.as_path(word).is_some())
    }

    /// Emits code that makes `acc` the value of the node. With `tail`, the body ends there.
    fn expr(&mut self, n: NodeId, tail: bool) -> Result<()> {
        let node = self.tree.node(n);
        if let Some(word) = self.constant(node) {
            self.emit(op::K, 0);
            self.operand(word);
            return self.end(tail);
        }
        match node.kind {
            NodeKind::Var => self.variable(node)?,
            NodeKind::CurPos => self.current_position(node),
            NodeKind::Select => return self.select(node, tail),
            NodeKind::Call => self.call(node)?,
            NodeKind::SearchPath => {
                let text = self.const_desc(sym_word(node.a));
                self.call_operator(sym::FIND_FILE, |this| {
                    let path = this.operator_desc(sym::NIX_PATH, node.at)?;
                    Ok(vec![path, text])
                })?;
            }
            NodeKind::Lambda => {
                let body = self.function(node, NONE)?;
                self.emit(op::MK, 0);
                self.operand(desc::make(desc::FUNCTION, body));
            }
            NodeKind::If => return self.choice(node, tail),
            NodeKind::Let => return self.let_in(node, tail),
            NodeKind::With => return self.with(node, tail),
            NodeKind::Set => return self.set(node, tail),
            NodeKind::List => {
                let mut items = Vec::with_capacity(node.b as usize);
                self.items(node, &mut items)?;
                self.emit(op::LIST, node.b);
                self.words.extend_from_slice(&items);
            }
            NodeKind::Assert => {
                let mut passed = Vec::new();
                self.jump(node.a, true, &mut passed)?;
                let assert = Assert { file: self.file, at: node.at, scope: self.scope, level: self.level };
                self.code.asserts.push(assert);
                self.emit(op::FAIL, self.code.asserts.len() as u32 - 1);
                self.land(passed);
                return self.expr(node.b, tail);
            }
            NodeKind::Interpolation => {
                for i in 0..node.b {
                    self.push_part(self.tree.extra[(node.a + i) as usize], part::COPY)?;
                }
                self.emit(op::CATS, node.b);
            }
            NodeKind::InterpolatedPath => {
                self.push(self.tree.extra[node.a as usize])?;
                for i in 1..node.b {
                    self.push_part(self.tree.extra[(node.a + i) as usize], 0)?;
                }
                self.emit(op::CATP, node.b);
            }
            NodeKind::Update => {
                self.expr(node.b, false)?;
                self.emit(op::CHKS, 0);
                self.emit(op::PUSH, 0);
                self.expr(node.a, false)?;
                self.emit(op::UPD, 0);
            }
            NodeKind::Concat => {
                self.push(node.a)?;
                self.expr(node.b, false)?;
                self.emit(op::LCAT, 0);
            }
            NodeKind::Add => {
                self.push_part(node.a, part::FIRST)?;
                self.expr(node.b, false)?;
                self.emit(op::ADD, 0);
            }
            NodeKind::Sub | NodeKind::Mul | NodeKind::Div => self.arithmetic(node)?,
            NodeKind::Negate => self.negate(node)?,
            NodeKind::Late => unreachable!("a late value outside of a lazy place"),
            _ => return self.condition(n, tail),
        }
        self.end(tail)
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
                for &at in withs.iter().rev() {
                    let descriptor = self.local_desc(at);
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

    /// STAND-IN (team C): `__curPos` must be a set with file, line and column.
    fn current_position(&mut self, _node: Node) {
        self.emit(op::K, 0);
        self.operand(NULL);
    }

    fn call(&mut self, node: Node) -> Result<()> {
        self.expr(node.a, false)?;
        let count = self.tree.extra[node.b as usize];
        let mut args = Vec::with_capacity(count as usize);
        for i in 1..=count {
            args.push(self.desc(self.tree.extra[(node.b + i) as usize])?);
        }
        self.emit(op::CALL, count);
        self.words.extend_from_slice(&args);
        Ok(())
    }

    /// Calls the function that the name of an operator has now.
    fn call_operator(&mut self, name: Sym, args: impl FnOnce(&mut Self) -> Result<Vec<u32>>) -> Result<()> {
        match self.meaning(name) {
            Meaning::Local { at, .. } => self.load(at),
            Meaning::Constant(word) => {
                self.emit(op::K, 0);
                self.operand(word);
            }
            _ => unreachable!("no builtin for an operator"),
        }
        let args = args(self)?;
        self.emit(op::CALL, args.len() as u32);
        self.words.extend_from_slice(&args);
        Ok(())
    }

    fn operator_desc(&mut self, name: Sym, at: u32) -> Result<u32> {
        match self.meaning(name) {
            Meaning::Constant(word) => Ok(self.const_desc(word)),
            Meaning::Local { at, ready: true } => Ok(self.local_desc(at)),
            _ => {
                let start = self.words.len();
                self.variable(Node { kind: NodeKind::Var, at, a: name, b: 0 })?;
                self.emit(op::RET, 0);
                Ok(desc::make(desc::THUNK, self.finish(start, Body::THUNK)))
            }
        }
    }

    fn arithmetic(&mut self, node: Node) -> Result<()> {
        let (name, op) = match node.kind {
            NodeKind::Sub => (sym::SUB, op::SUB),
            NodeKind::Mul => (sym::MUL, op::MUL),
            _ => (sym::DIV, op::DIV),
        };
        if self.is_changed(name) {
            return self.call_operator(name, |this| Ok(vec![this.desc(node.a)?, this.desc(node.b)?]));
        }
        self.push(node.a)?;
        self.expr(node.b, false)?;
        self.emit(op, 0);
        Ok(())
    }

    fn negate(&mut self, node: Node) -> Result<()> {
        let zero = small_int_word(0).expect("a small integer");
        if self.is_changed(sym::SUB) {
            return self.call_operator(sym::SUB, |this| Ok(vec![this.const_desc(zero), this.desc(node.a)?]));
        }
        self.emit(op::PUSHK, 0);
        self.operand(zero);
        self.expr(node.a, false)?;
        self.emit(op::SUB, 0);
        Ok(())
    }

    fn choice(&mut self, node: Node, tail: bool) -> Result<()> {
        let (yes, no) = (self.tree.extra[node.b as usize], self.tree.extra[node.b as usize + 1]);
        let mut otherwise = Vec::new();
        self.jump(node.a, false, &mut otherwise)?;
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
            let mark = this.mark();
            this.recursive_names(node.a, false)?;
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
            let mark = this.mark();
            this.state.withs.push(Local { level: this.level, slot });
            this.scope = this.code.scopes.push(Scope { parent: this.scope, level: this.level, first: NONE, end: slot });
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
            Some(at) => self.select_local(at),
            None => self.expr(node.a, false)?,
        }
        let has_default = default != NONE;
        let mut absent = Vec::new();
        for (i, &name) in names.iter().enumerate() {
            // A dynamic name is evaluated before the value that has it, so `acc` stays a cell until then.
            let keep_cell = is_dynamic(i + 1);
            if name & DYNAMIC != 0 {
                self.emit(op::PUSH, 0);
                self.expr(name & !DYNAMIC, false)?;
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
            return self.end(tail);
        }
        self.two_ways(tail, absent, |this| this.end(tail), |this| this.expr(default, tail))
    }

    // Conditions.

    /// The value of an operator that gives a Boolean.
    fn condition(&mut self, n: NodeId, tail: bool) -> Result<()> {
        let mut is_false = Vec::new();
        self.jump(n, false, &mut is_false)?;
        let constant = |this: &mut Self, word: Word| {
            this.emit(op::K, 0);
            this.operand(word);
            this.end(tail)
        };
        self.two_ways(tail, is_false, |this| constant(this, TRUE), |this| constant(this, FALSE))
    }

    /// Adds jumps for the case that the value of the node is `when`. In the other case, the next operation runs.
    fn jump(&mut self, n: NodeId, when: bool, jumps: &mut Vec<usize>) -> Result<()> {
        let node = self.tree.node(n);
        match node.kind {
            NodeKind::Not => self.jump(node.a, !when, jumps),
            NodeKind::And => self.jump_on_both(node, (false, false), when, jumps),
            NodeKind::Or => self.jump_on_both(node, (true, true), when, jumps),
            NodeKind::Implies => self.jump_on_both(node, (false, true), when, jumps),
            NodeKind::Equal => self.jump_if_equal(node, when, jumps),
            NodeKind::NotEqual => self.jump_if_equal(node, !when, jumps),
            NodeKind::Has => self.jump_if_has(node, when, jumps),
            NodeKind::Less => self.jump_if_less(node.a, node.b, when, jumps),
            NodeKind::Greater => self.jump_if_less(node.b, node.a, when, jumps),
            NodeKind::LessEqual => self.jump_if_less(node.b, node.a, !when, jumps),
            NodeKind::GreaterEqual => self.jump_if_less(node.a, node.b, !when, jumps),
            _ => {
                self.expr(n, false)?;
                self.emit_jump(if when { op::JT } else { op::JF }, jumps);
                Ok(())
            }
        }
    }

    /// `&&`, `||` and `->`. If the left side is `short.0`, the result is `short.1` and the right side is not evaluated.
    fn jump_on_both(&mut self, node: Node, short: (bool, bool), when: bool, jumps: &mut Vec<usize>) -> Result<()> {
        if short.1 == when {
            self.jump(node.a, short.0, jumps)?;
            return self.jump(node.b, when, jumps);
        }
        let mut other = Vec::new();
        self.jump(node.a, short.0, &mut other)?;
        self.jump(node.b, when, jumps)?;
        self.land(other);
        Ok(())
    }

    fn jump_if_equal(&mut self, node: Node, when: bool, jumps: &mut Vec<usize>) -> Result<()> {
        let sides = (self.simple_constant(node.b), self.simple_constant(node.a));
        let (other, word) = match sides {
            (Some(word), _) => (node.a, word),
            (None, Some(word)) => (node.b, word),
            (None, None) => {
                self.push(node.a)?;
                self.expr(node.b, false)?;
                self.emit_jump(if when { op::JEQ } else { op::JNE }, jumps);
                return Ok(());
            }
        };
        self.expr(other, false)?;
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

    /// `left < right`, in this order.
    fn jump_if_less(&mut self, left: NodeId, right: NodeId, when: bool, jumps: &mut Vec<usize>) -> Result<()> {
        if self.is_changed(sym::LESS_THAN) {
            self.call_operator(sym::LESS_THAN, |this| Ok(vec![this.desc(left)?, this.desc(right)?]))?;
            self.emit_jump(if when { op::JT } else { op::JF }, jumps);
            return Ok(());
        }
        self.push(left)?;
        self.expr(right, false)?;
        self.emit_jump(if when { op::JLT } else { op::JNLT }, jumps);
        Ok(())
    }

    fn jump_if_has(&mut self, node: Node, when: bool, jumps: &mut Vec<usize>) -> Result<()> {
        let tree = self.tree;
        let (last, first) = tree.path(node.b).split_last().expect("a name");
        let mut absent = Vec::new();
        self.expr(node.a, false)?;
        for &name in first {
            if name & DYNAMIC != 0 {
                self.emit(op::PUSH, 0);
                self.expr(name & !DYNAMIC, false)?;
                self.emit_jump(op::SELDOR, &mut absent);
            } else {
                absent.push(self.words.len());
                self.emit_named(op::SELOR, name);
            }
        }
        if last & DYNAMIC != 0 {
            self.emit(op::PUSH, 0);
            self.expr(last & !DYNAMIC, false)?;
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
    const CASES: [(&str, &str); 24] = [
        ("let a = 1; f = x: a + x; in f 2", "3"),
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
        ("let f = a: b: a // b // { c = 3; }; in f { a = 1; } { a = 2; }", "{ a = 2; c = 3; }"),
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
    fn each_operation_runs() {
        for (expression, expected) in CASES {
            assert_eq!(eval(expression), expected, "{expression}");
        }
        assert_eq!(eval(&deep()), "7");
    }

    #[test]
    fn each_operation_is_made() {
        let (_lock, mut vm) = vm();
        // The code of a late value replaces its `LATE`, so nobody may need `b`.
        let list = "1 ".repeat(100);
        let long = format!("{{ a = [ {list} ]; b = [ {list} ]; }}.a");
        for text in CASES.map(|case| case.0.to_string()).into_iter().chain([deep(), long]) {
            let value = vm.eval_text(text.as_bytes(), b"/");
            assert!(vm.deep(value).is_ok(), "{text}");
        }
        let code: String = (0..vm.code.bodies.len()).map(|body| vm.code.show(body, &vm.syms)).collect();
        let made = |name: &str| code.lines().any(|line| line.split_whitespace().nth(1) == Some(name));
        let absent: Vec<&str> = OPERATIONS.iter().map(|operation| operation.name).filter(|name| !made(name)).collect();
        assert_eq!(absent, [""; 0]);
    }
}
