//! Makes the tapes of `load.rs`, and an image of them.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;

use native::cache;

use super::load::{GLOBAL, WIDE_OBJECT, WITH, body, unit};
use super::*;
use crate::code::desc::{self, Desc};
use crate::code::{self, *};
use crate::dynamic_function::NAMED_LATER;
use crate::files::File;
use crate::r#gen::slot_of_name;
use crate::heap::is_constant;
use crate::maps::HashMap;
use crate::origin::OriginEntry;
use crate::sym::slots_of;
use crate::sys::TABLE_COUNT;

/// A run with less new code than this writes nothing.
const LEAST_WORDS: usize = 1 << 10;
/// Neither does one whose new code is less than this part of the image.
const LEAST_PART: usize = 64;
/// The words of all tapes of an image. The rest has room for the names.
pub(super) const MOST_TAPE_WORDS: usize = MOST_BYTES / 16 * 3;

/// Code that cannot go into an image.
struct Bound;

type Result<T> = std::result::Result<T, Bound>;

/// Words with numbers of symbols, which are those of this process until all tapes are there.
#[derive(Default)]
struct Words {
    all: Vec<u32>,
    /// Where they are. A constant has other bits beside the number.
    symbols: Vec<u32>,
}

impl Words {
    #[inline(always)]
    fn push(&mut self, word: u32) {
        self.all.push(word);
    }

    fn symbol(&mut self, word: u32) {
        self.symbols.push(self.all.len() as u32);
        self.all.push(word);
    }

    /// `NONE` and `NAMED_LATER` are no symbols.
    fn name(&mut self, name: Sym) {
        if name == NONE || name == NAMED_LATER { self.push(name) } else { self.symbol(name) }
    }

    fn append(&mut self, other: &Words) {
        let start = self.all.len() as u32;
        self.symbols.extend(other.symbols.iter().map(|at| start + at));
        self.all.extend_from_slice(&other.all);
    }
}

/// Things that a tape has in a list, with their numbers there.
struct List {
    words: Words,
    numbers: HashMap<u32, u32>,
}

impl List {
    fn new() -> List {
        List { words: Words::default(), numbers: HashMap::default() }
    }

    fn number(&mut self, of: u32, add: impl FnOnce(&mut Words)) -> u32 {
        let next = self.numbers.len() as u32;
        *self.numbers.entry(of).or_insert_with(|| {
            add(&mut self.words);
            next
        })
    }

    fn append_to(&self, to: &mut Words) {
        to.push(self.numbers.len() as u32);
        to.append(&self.words);
    }
}

/// The parts of the tape of one file.
struct Saver<'v> {
    vm: &'v Vm,
    /// The names of the globals that are objects.
    global_names: &'v HashMap<Word, Sym>,
    needs: Ends,
    objects: List,
    globals: List,
    consts: List,
    wides: Words,
    shapes: List,
    origins: Words,
    asserts: Words,
    units: Words,
    /// By number in the tables: the numbers in the file. 0 is no scope.
    scopes: HashMap<u32, u32>,
    lates: HashMap<u32, u32>,
}

/// The unit with the code of a late value, if somebody has made it.
fn unit_of_late(code: &Code, late: u32) -> Option<u32> {
    let pc = code.body(code.lates.get(late).body).pc;
    if code.word(pc) & 0xFF == op::LATE { None } else { code.unit_of(pc) }
}

/// The units of a file. Each one comes after the unit with its late value.
pub(super) fn units_of(code: &Code, root: BodyId) -> Vec<u32> {
    let mut units: Vec<u32> = code.unit_of_body(root).into_iter().collect();
    let mut next = 0;
    while let Some(&unit) = units.get(next) {
        let Unit { late, late_end, .. } = code.units.get(unit);
        units.extend((late..late_end).filter_map(|late| unit_of_late(code, late)));
        next += 1;
    }
    units
}

impl<'v> Saver<'v> {
    fn new(vm: &'v Vm, global_names: &'v HashMap<Word, Sym>) -> Saver<'v> {
        Saver {
            vm,
            global_names,
            needs: [0; TABLE_COUNT],
            objects: List::new(),
            globals: List::new(),
            consts: List::new(),
            wides: Words::default(),
            shapes: List::new(),
            origins: Words::default(),
            asserts: Words::default(),
            units: Words::default(),
            scopes: HashMap::from_iter([(0, 0)]),
            lates: HashMap::default(),
        }
    }

    fn tape(mut self, units: &[u32]) -> Result<Words> {
        for &unit in units {
            self.unit(unit)?;
        }
        self.needs[table::UNITS] = units.len() as u32;
        self.needs[table::CONSTS] = self.consts.numbers.len() as u32;
        self.needs[table::DESCS] += self.wides.all.len() as u32;
        self.needs[table::ASSERTS] = (self.asserts.all.len() / 3) as u32;
        let mut tape = Words::default();
        tape.all.extend_from_slice(&self.needs);
        self.objects.append_to(&mut tape);
        self.globals.append_to(&mut tape);
        tape.append(&self.consts.words);
        tape.push((self.wides.all.len() / 2) as u32);
        tape.append(&self.wides);
        self.shapes.append_to(&mut tape);
        tape.push((self.origins.all.len() / 2) as u32);
        tape.append(&self.origins);
        tape.append(&self.asserts);
        tape.append(&self.units);
        Ok(tape)
    }

    fn unit(&mut self, number: u32) -> Result<()> {
        let code = &self.vm.code;
        let unit = code.units.get(number);
        let is_late = unit.of.late != NONE;
        let flags = [(unit.of.leaves_out, unit::LEAVES_OUT), (unit.calls_for_names, unit::CALLS_FOR_NAMES)];
        self.units.push(if is_late { self.lates[&unit.of.late] } else { NONE });
        self.units.push(unit.scope_end - unit.scope);
        self.units.push(unit.lit_end - unit.lit);
        self.units.push(unit.body_end - unit.body);
        let flags: u32 = flags.iter().filter(|flag| flag.0).map(|flag| flag.1).sum();
        self.units.push(flags | unit.operators << unit::OPERATORS);
        for scope in unit.scope..unit.scope_end {
            self.scope(scope)?;
        }
        for literal in unit.lit..unit.lit_end {
            self.literal(literal, &unit)?;
        }
        let (mut pc, mut late) = (unit.pc, unit.late);
        for b in unit.body..unit.body_end {
            if late < unit.late_end && code.lates.get(late).body == b {
                self.late(late);
                (pc, late) = (pc + 4, late + 1);
            } else {
                pc = self.body(b, pc, &unit)?;
            }
        }
        if is_late {
            pc = self.code(pc, unit.pc_end, &unit)?;
        }
        if pc != unit.pc_end {
            return Err(Bound);
        }
        self.needs[table::BODIES] += unit.body_end - unit.body;
        self.needs[table::LITS] += unit.lit_end - unit.lit;
        Ok(())
    }

    fn scope(&mut self, number: u32) -> Result<()> {
        let code = &self.vm.code;
        let Scope { parent, level, first, end, at } = code.scopes.get(number);
        self.needs[table::SCOPES] += 1;
        self.scopes.insert(number, self.needs[table::SCOPES]);
        self.units.push(*self.scopes.get(&parent).ok_or(Bound)?);
        self.units.push(level);
        if first == NONE {
            self.units.all.extend_from_slice(&[WITH, at, end]);
            return Ok(());
        }
        self.units.all.extend_from_slice(&[end - first, 0]);
        self.needs[table::SCOPE_NAMES] += end - first;
        for &(name, entry) in code.scope_names.part(first, end - first) {
            let (level, slot) = slot_of_name(entry).ok_or(Bound)?;
            self.units.symbol(name);
            self.units.all.extend_from_slice(&[level, slot]);
        }
        Ok(())
    }

    fn literal(&mut self, number: LitId, unit: &Unit) -> Result<()> {
        let Lit { shape, n, desc, origin } = self.vm.code.lits.get(number);
        let known = self.shapes.number(shape, |words| {
            words.push(n);
            self.vm.shapes.names(shape).iter().for_each(|&name| words.symbol(name));
        });
        self.units.push(known << 1 | (origin != 0) as u32);
        self.needs[table::DESCS] += n;
        self.descriptors(self.vm.code.descs.part(desc, n), unit)
    }

    fn descriptors(&mut self, descriptors: &[u32], unit: &Unit) -> Result<()> {
        for &descriptor in descriptors {
            let word = self.descriptor(descriptor, unit)?;
            self.units.push(word);
        }
        Ok(())
    }

    fn descriptor(&mut self, descriptor: u32, unit: &Unit) -> Result<u32> {
        let code = &self.vm.code;
        Ok(match desc::read(descriptor) {
            Desc::Local { .. } => descriptor,
            Desc::Thunk(body) => desc::thunk(body.checked_sub(unit.body).ok_or(Bound)?),
            Desc::Function(body) => desc::function(body.checked_sub(unit.body).ok_or(Bound)?),
            Desc::WideLocal(at) => {
                self.wides.all.extend_from_slice(code.descs.part(at, 2));
                desc::wide_local((self.wides.all.len() / 2 - 1) as u32)
            }
            Desc::Constant(index) => {
                let word = code.consts.get(index);
                let constant = self.constant(word)?;
                desc::constant(self.consts.number(word, |words| add_constant(words, constant)))
            }
        })
    }

    /// The word for the tape.
    fn constant(&mut self, word: Word) -> Result<u32> {
        if is_thunk(word) {
            return Err(Bound);
        }
        if !is_obj(word) {
            return Ok(word);
        }
        if let Some(&name) = self.global_names.get(&word) {
            return Ok(GLOBAL + self.globals.number(name, |words| words.symbol(name)));
        }
        let vm = self.vm;
        if !is_constant(word) {
            return Err(Bound);
        }
        let kind = vm.heap.kind(word).ok_or(Bound)?;
        let bits = match kind {
            Kind::Float => vm.heap.as_float(word).map(f64::to_bits),
            Kind::Big => vm.heap.as_int(word).map(|number| number as u64),
            _ => None,
        };
        let size = bits.map_or_else(|| text_size(vm.heap.text_of_object(word)), |_| 2);
        let needs = &mut self.needs[table::OBJECTS];
        Ok(self.objects.number(word, |words| {
            *needs += size;
            if let Some(bits) = bits {
                words.all.extend_from_slice(&[WIDE_OBJECT | kind as u32, bits as u32, (bits >> 32) as u32]);
                return;
            }
            let text = vm.heap.text_of_object(word);
            words.all.extend_from_slice(&[text.len() as u32, kind as u32]);
            add_text(&mut words.all, text);
        }))
    }

    fn late(&mut self, number: u32) {
        let Late { start, end, scope, level, name, .. } = self.vm.code.lates.get(number);
        self.lates.insert(number, self.needs[table::LATES]);
        self.needs[table::LATES] += 1;
        self.needs[table::WORDS] += 1;
        self.units.push(body::LATE);
        // The scope is one of this unit or of a unit around it.
        self.units.all.extend_from_slice(&[start, end, self.scopes.get(&scope).copied().unwrap_or(NONE), level]);
        self.units.name(name);
    }

    /// Returns where the next body starts.
    fn body(&mut self, b: BodyId, pc: u32, unit: &Unit) -> Result<u32> {
        let code = &self.vm.code;
        let Body { header, arity, in_heap, form, .. } = code.body(b);
        let name = code.name_between(unit.name, unit.name_end, b);
        let mut bits = arity as u32;
        bits |= if in_heap != 0 { body::IN_HEAP } else { 0 };
        bits |= if name.is_some() { body::NAME } else { 0 };
        let form = (form != NONE).then(|| code.form(form));
        bits |= form.map_or(0, |form| body::FORM | if form.ellipsis { body::ELLIPSIS } else { 0 });
        self.units.push(bits);
        if arity != 0 {
            self.units.push(header >> 8);
        }
        if let Some(name) = name {
            self.units.name(name);
            self.needs[table::NAMES] += 1;
        }
        if let Some(Form { names, defaults, .. }) = form {
            self.units.push(names.len() as u32);
            names.iter().for_each(|&name| self.units.symbol(name));
            for &default in defaults {
                let default = if default == NONE { NONE } else { self.descriptor(default, unit)? };
                self.units.push(default);
            }
            self.needs[table::FORMS] += 1;
            self.needs[table::DESCS] += 2 * names.len() as u32;
        }
        // A late body has its first word at the end of the body before it.
        let end = if b + 1 == unit.body_end { None } else { Some(code.body(b + 1).pc) };
        self.code(pc, end.unwrap_or(unit.pc_end), unit)
    }

    /// The code from `pc` on. It ends at `end`, at a `LATE`, or where the code of the late value of the unit starts.
    fn code(&mut self, mut pc: u32, end: u32, unit: &Unit) -> Result<u32> {
        let code = &self.vm.code;
        let start = pc;
        let root = if unit.of.late == NONE { NONE } else { code.body(code.lates.get(unit.of.late).body).pc };
        let count = self.units.all.len();
        self.units.push(0);
        while pc < unit.pc_end && pc != end && (pc != root || pc == start) && code.word(pc) & 0xFF != op::LATE {
            let (operation, a, operands) = code.decode(pc);
            let at = self.units.all.len();
            self.units.push(0);
            let a = match operation.arg {
                Arg::Literal => a.checked_sub(unit.lit).ok_or(Bound)?,
                Arg::Assert => {
                    let Assert { at, scope, level, .. } = code.asserts.get(a);
                    self.asserts.all.extend_from_slice(&[at, *self.scopes.get(&scope).ok_or(Bound)?, level]);
                    (self.asserts.all.len() / 3 - 1) as u32
                }
                Arg::Origin => {
                    let OriginEntry::Dynamic { at, may_be_function } = self.vm.origins.entry(a) else {
                        return Err(Bound);
                    };
                    self.origins.all.extend_from_slice(&[at.byte, may_be_function as u32]);
                    (self.origins.all.len() / 2 - 1) as u32
                }
                _ => a,
            };
            self.units.all[at] = code::operation(code.word(pc) & 0xFF, a);
            for (i, &word) in operands.iter().enumerate() {
                match operation.operands.get(i).copied().unwrap_or(Operand::Desc) {
                    Operand::Word => {
                        let word = self.constant(word)?;
                        add_constant(&mut self.units, word);
                    }
                    Operand::Name => self.units.symbol(word),
                    Operand::Cache => {
                        self.needs[table::CACHES] += 1;
                        self.units.push(0);
                    }
                    Operand::Desc => {
                        let word = self.descriptor(word, unit)?;
                        self.units.push(word);
                    }
                    Operand::Slot | Operand::Depth | Operand::Length | Operand::Together => self.units.push(word),
                }
            }
            pc += 4 * (1 + operands.len() as u32);
        }
        let words = (pc - start) / 4;
        self.units.all[count] = words;
        self.needs[table::WORDS] += words;
        Ok(pc)
    }
}

/// How many entries of `Code::objects` a text needs.
fn text_size(text: &[u8]) -> u32 {
    crate::heap::text_words(text.len() as u32).div_ceil(2) as u32
}

fn add_constant(words: &mut Words, word: u32) {
    if is_symbol(word) { words.symbol(word) } else { words.push(word) }
}

fn add_text(words: &mut Vec<u32>, text: &[u8]) {
    let (parts, rest) = text.as_chunks::<4>();
    words.extend(parts.iter().map(|part| u32::from_le_bytes(*part)));
    if !rest.is_empty() {
        let mut last = [0; 4];
        last[..rest.len()].copy_from_slice(rest);
        words.push(u32::from_le_bytes(last));
    }
}

/// An entry of the new image.
pub(super) struct Tape {
    pub file: Hash,
    pub words: Vec<u32>,
    pub symbols: Vec<u32>,
}

impl Vm {
    /// Writes a new image, if this run has compiled enough. The evaluation is over.
    pub fn keep_image(&mut self) {
        let is_test = self.options.collect_stress != 0;
        self.keep_image_if(|new, size| is_test && new > 0 || new >= LEAST_WORDS && new * LEAST_PART >= size);
    }

    /// `is_worth` gets the words of the new code, and the size of the old image in words.
    pub fn keep_image_if(&mut self, is_worth: impl Fn(usize, usize) -> bool) {
        let Some(image) = self.images.image.clone() else { return };
        if self.has_late_error() || self.has_wrong_code() {
            return;
        }
        self.par.team.end();
        let code = &self.code;
        let mut is_kept: HashMap<FileId, bool> = HashMap::default();
        for kept in self.files.kept_code() {
            is_kept.insert(kept.file, !self.has_finding(kept.file));
        }
        let units = code.all_units().into_iter().map(|unit| code.units.get(unit));
        let is_new = |unit: &Unit| !unit.is_loaded && is_kept.get(&unit.of.file) == Some(&true);
        let new: usize = units.filter(is_new).map(|unit| ((unit.pc_end - unit.pc) / 4) as usize).sum();
        let work_for_names = self.work_for_names();
        let size: usize = image.entries.iter().map(|entry| entry.size as usize).sum();
        let is_over_age = image.is_old() && !is_kept.is_empty();
        if !is_over_age && !is_worth(new + work_for_names, size) {
            return;
        }
        let vm = &*self;
        let needs_names = is_worth(work_for_names, size);
        cache::keep(&image.place, &mut |put| vm.write_image(&image, needs_names, put));
    }

    /// The files whose code can go into an image.
    pub(super) fn files_for_image(&self) -> Vec<Kept> {
        let mut seen = HashMap::default();
        let files = self.files.kept_code().iter().filter(|kept| !self.has_finding(kept.file)).copied();
        files.filter(|kept| seen.insert(kept.hash, ()).is_none() && self.is_public(kept.file)).collect()
    }

    /// Whether other users can read a file. Its texts would stay in the image after its end.
    pub(super) fn is_public(&self, file: FileId) -> bool {
        let File { path, shown, .. } = self.files.file(file);
        let is_internal = path != shown;
        is_internal
            || crate::spath::split(&self.options.store_dir, path).is_some()
            || std::fs::metadata(OsStr::from_bytes(path)).is_ok_and(|about| about.permissions().mode() & 0o004 != 0)
    }

    fn write_image(&self, image: &Image, needs_names: bool, put: &mut dyn FnMut(&[u8])) -> bool {
        if native::host::is_there() {
            self.heap.forget_values();
        }
        let files = self.files_for_image();
        if image.is_old() {
            return self.write_only(image, &files, put);
        }
        let is_changed = |kept: &Kept| {
            let units = units_of(&self.code, kept.body);
            units.iter().any(|&unit| !self.code.units.get(unit).is_loaded)
        };
        let changed: Vec<Kept> = files.iter().filter(|kept| is_changed(kept)).copied().collect();
        let sizes = |entries: &mut dyn Iterator<Item = &Entry>| entries.map(|entry| entry.size as usize).sum::<usize>();
        let mut tapes = self.tapes_of_names(image, self.ranks.new_names());
        // This run used what fills the image, so another part of its files would be no better.
        if !needs_names && sizes(&mut files.iter().filter_map(|kept| image.find(kept.hash))) >= MOST_TAPE_WORDS / 8 * 7
        {
            return false;
        }
        tapes.extend(self.tapes_of(&changed));
        let is_replaced: HashMap<Hash, ()> = tapes.iter().map(|tape| (tape.file, ())).collect();
        let old: Vec<&Entry> = image.entries.iter().filter(|entry| !is_replaced.contains_key(&entry.file)).collect();
        let size = sizes(&mut old.iter().copied()) + tapes.iter().map(|tape| tape.words.len()).sum::<usize>();
        if image.name_words + size <= MOST_TAPE_WORDS {
            return self.write_tapes(image, image.symbols, &old, tapes, put);
        }
        self.write_only(image, &files, put)
    }

    /// An image that has only the code that this run has used, and only the symbols of it.
    pub(super) fn write_only(&self, image: &Image, files: &[Kept], put: &mut dyn FnMut(&[u8])) -> bool {
        let mut tapes = self.tapes_of_all_names(image);
        tapes.extend(self.tapes_of(files));
        let mut left = MOST_TAPE_WORDS;
        tapes.retain(|tape| {
            let fits = tape.words.len() <= left;
            left -= if fits { tape.words.len() } else { 0 };
            fits
        });
        let image = Image { place: image.place, day: today(), name_words: 0, entries: Vec::new(), ..*image };
        self.write_tapes(&image, (image.symbols.0, image.symbols.0), &[], tapes, put)
    }

    fn tapes_of(&self, files: &[Kept]) -> Vec<Tape> {
        let globals = self.generator.globals().filter(|global| is_obj(global.1));
        let global_names: HashMap<Word, Sym> = globals.map(|(name, word)| (word, name)).collect();
        let tape_of = |kept: &Kept| {
            let made = Saver::new(self, &global_names).tape(&units_of(&self.code, kept.body));
            made.ok().map(|Words { all, symbols }| Tape { file: kept.hash, words: all, symbols })
        };
        files.iter().filter_map(tape_of).collect()
    }

    /// `symbols` is as in `Image`: the numbers before the second one stay as they are.
    fn write_tapes(
        &self,
        image: &Image,
        symbols: (Sym, Sym),
        old: &[&Entry],
        mut tapes: Vec<Tape>,
        put: &mut dyn FnMut(&[u8]),
    ) -> bool {
        const SYMBOL: u32 = FIRST_INT - FIRST_SYMBOL - 1;
        let (first, known) = symbols;
        let mut numbers: Vec<u32> = vec![0; self.syms.len()];
        for tape in &tapes {
            tape.symbols.iter().for_each(|&at| numbers[(tape.words[at as usize] & SYMBOL) as usize] = 1);
        }
        let mut names: Vec<&[u8]> = (0..known).map(|symbol| self.syms.text(symbol)).collect();
        for symbol in known..numbers.len() as Sym {
            if std::mem::replace(&mut numbers[symbol as usize], names.len() as Sym) != 0 {
                names.push(self.syms.text(symbol));
            }
        }
        for tape in &mut tapes {
            for &at in &tape.symbols {
                let word = &mut tape.words[at as usize];
                let symbol = *word & SYMBOL;
                if symbol >= known {
                    *word = *word & !SYMBOL | numbers[symbol as usize];
                }
            }
        }
        let table = slots_of(names.iter().copied());
        let texts = names[first as usize..].concat();
        let mut end = 0;
        let ends: Vec<u32> = names[first as usize..]
            .iter()
            .map(|name| {
                end += name.len() as u32;
                end
            })
            .collect();
        let mut head = Head {
            place: image.place,
            day: image.day,
            keys: image.keys,
            first,
            names: NameSizes { count: ends.len() as u32, bytes: end },
            entries: (old.len() + tapes.len()) as u32,
            hash: [0; 2],
        };
        let [.., mut at] = head.parts();
        let mut entries: Vec<Entry> = Vec::new();
        for entry in old {
            entries.push(Entry { at: at as u32, ..**entry });
            at += entry.size as usize;
        }
        for tape in &tapes {
            let (hash, size) = (image.keys.hash(&[bytes_of(&tape.words)]), tape.words.len() as u32);
            entries.push(Entry { file: tape.file, hash, at: at as u32, size });
            at += tape.words.len();
        }
        entries.sort_unstable_by_key(|entry| entry.file);
        let mut words = Vec::new();
        for Entry { file, hash, at, size } in &entries {
            words.extend_from_slice(&halves(*file));
            words.extend_from_slice(&halves(*hash));
            words.extend_from_slice(&[*at, *size]);
        }
        head.hash = head.hash_with([bytes_of(&ends), bytes_of(&table), &texts, bytes_of(&words)]);
        put(bytes_of(&head.words()));
        put(bytes_of(&ends));
        put(bytes_of(&table));
        put(&texts);
        // The next part starts with a word.
        put(&[0; 3][..texts.len().next_multiple_of(4) - texts.len()]);
        put(bytes_of(&words));
        let mut tape: Vec<u32> = Vec::new();
        for entry in old {
            // The hash of an old one is tested when somebody uses it.
            tape.resize(entry.size as usize, 0);
            if !recall(&image.place, entry.at as usize, &mut tape) {
                return false;
            }
            put(bytes_of(&tape));
        }
        tapes.iter().for_each(|tape| put(bytes_of(&tape.words)));
        true
    }
}
