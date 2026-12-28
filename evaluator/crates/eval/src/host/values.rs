//! Values of the host in this evaluator. A cell for one is an application of `hostValue`, until somebody needs the value.

use std::sync::Arc;

use native::host::asking;
use native::host::layout::{self, CORE, Function, HOST, Ref, Value, kind, state};

use super::{HOST_FILE, Places, Vm, number_of_place, place_of_number};
use crate::builtins::host::is_of_host;
use crate::error::Failed;
use crate::internal;
use crate::origin::OriginEntry;
use crate::pos::Pos;
use crate::print::write_name;
use crate::word::*;

/// The parts of a larger value are not there before somebody needs them.
const MOST_KNOWN: usize = 100;

/// A function of Nix, or a builtin that this evaluation does not know.
#[derive(Clone, Default)]
pub(crate) struct HostFunction {
    pub(super) name: Option<Sym>,
    is_builtin: bool,
    pub argument: Option<Sym>,
    /// The formals and whether each has a default, if it has a set pattern.
    pub formals: Option<Vec<(Sym, bool)>>,
    pub has_ellipsis: bool,
    pub at: Option<Pos>,
    /// The origin of `functionArgs`.
    args: OriginId,
}

/// An answer of the host that this evaluator cannot have.
pub(super) struct Strange(pub &'static str);

impl Vm {
    fn number_in(&self, word: Word, function: Word) -> Option<u64> {
        let (inner, args) = self.heap.as_partial(word)?;
        match args {
            &[number] if inner == function => self.heap.as_int(number).map(|number| number as u64),
            _ => None,
        }
    }

    /// The number of a function of the host.
    pub(super) fn host_function(&self, value: Word) -> Option<u64> {
        if is_obj(value) { self.number_in(value, self.host.function_word) } else { None }
    }

    /// The number of a value of the host that nobody needed yet.
    pub(super) fn waiting_host_value(&self, cell: Word) -> Option<u64> {
        if self.host.cells.is_empty() || !is_thunk(cell) {
            return None;
        }
        let (function, argument) = self.heap.waiting_call(cell)?;
        if function == self.host.value_word { self.heap.as_int(argument).map(|number| number as u64) } else { None }
    }

    /// The word for a number. One of the host is a cell that asks for the value.
    pub(super) fn word_of(&mut self, from: Ref) -> Word {
        if from.side == CORE {
            return self.host.own.word(from.id);
        }
        if let Some(&word) = self.host.cells.get(&from.id) {
            return word;
        }
        let number = self.heap.int(from.id as i64);
        let word = self.heap.app(self.host.value_word, &[number]);
        self.host.cells.insert(from.id, word);
        self.host.numbers.insert(word, from.id);
        word
    }

    /// As `word_of`, on the asking thread. If the host has a small value already, all threads can use it.
    fn known_word_of(&mut self, from: Ref) -> Word {
        if from.side == CORE || self.host.cells.contains_key(&from.id) || asking::look(from.id) != state::DONE {
            return self.word_of(from);
        }
        let value = asking::force(from.id, 0, 0).ok();
        // Two functions are equal if they are the same cell.
        let is_small = |value: &Value| !matches!(value.kind, kind::LIST | kind::SET | kind::FUNCTION | kind::BUILTIN);
        if let Some(value) = &value {
            self.note_parts(value);
        }
        match value.filter(is_small).map(|value| self.value_of_host(&value)) {
            Some(Ok(value)) => {
                self.host.lost.push(from.id);
                value
            }
            _ => self.word_of(from),
        }
    }

    /// The host keeps the parts of its answer, but nothing here uses this answer.
    fn note_parts(&mut self, value: &Value) {
        let of_set = if value.kind == kind::SET { value.attrs() } else { Vec::new() };
        let of_list = if matches!(value.kind, kind::LIST | kind::BUILTIN) { value.items() } else { Vec::new() };
        let parts = of_set.into_iter().map(|attr| attr.value).chain(of_list).chain([value.own]);
        let is_lost = |part: &Ref| part.side == HOST && part.id != 0 && !self.host.cells.contains_key(&part.id);
        self.host.lost.extend(parts.filter(is_lost).map(|part| part.id));
    }

    /// The cells for the parts of a value.
    fn words_of(&mut self, parts: &[Ref]) -> Vec<Word> {
        if parts.len() > MOST_KNOWN {
            return parts.iter().map(|&part| self.word_of(part)).collect();
        }
        parts.iter().map(|&part| self.known_word_of(part)).collect()
    }

    // Only the asking thread can call the functions below.

    fn name_of_host(&mut self, name: u32) -> Sym {
        if let Some(&known) = self.host.names.get(&name) {
            return known;
        }
        let symbol = self.syms.intern(&asking::name(name));
        self.host.names.insert(name, symbol);
        symbol
    }

    /// Copies an answer. The result can be a cell. Two answers with the same number are the same value.
    pub(super) fn value_of_host(&mut self, value: &Value) -> Result<Word, Strange> {
        if value.own.side == CORE {
            return Ok(self.host.own.word(value.own.id));
        }
        let known = self.host.cells.get(&value.own.id).copied();
        if let Some(done) = known.and_then(|cell| self.heap.done(cell)) {
            self.note_parts(value);
            return Ok(done);
        }
        let word = self.copy_of_value(value)?;
        if value.own.id != 0 {
            if known.is_none() {
                self.host.cells.insert(value.own.id, word);
            }
            if matches!(value.kind, kind::LIST | kind::SET) {
                self.host.numbers.insert(word, value.own.id);
            }
        }
        Ok(word)
    }

    fn copy_of_value(&mut self, value: &Value) -> Result<Word, Strange> {
        Ok(match value.kind {
            kind::NULL => NULL,
            kind::BOOL => bool_word(value.number != 0),
            kind::INT => self.heap.int(value.number),
            kind::FLOAT => self.heap.float(value.real),
            kind::STRING => {
                let elems = value.contexts().iter().map(|text| self.context_elem(text)).collect();
                let context = self.ctxs.from_elems(elems);
                self.heap.string(&value.text(), context)
            }
            kind::PATH => match value.tree {
                0 => self.heap.path(&value.text()),
                1 => self.heap.path(&internal::path_in_tree(&value.text())),
                _ => return Err(Strange("a path in a tree that only Nix knows")),
            },
            kind::LIST => {
                let items = self.words_of(&value.items());
                self.heap.list(&items)
            }
            kind::SET => self.set_of_host(value),
            kind::FUNCTION => {
                let (function, formals) = value.function().unwrap_or_else(|| panic!("a function without its fields"));
                self.keep_function(value, &function, &formals);
                self.function_word(value.own.id)
            }
            kind::BUILTIN => {
                let arguments = self.words_of(&value.items());
                match self.builtin_named(&value.text()) {
                    Some(builtin) if arguments.is_empty() => builtin,
                    Some(builtin) => self.heap.partial(builtin, &arguments),
                    None => {
                        let name = Some(self.syms.intern(&value.text()));
                        self.know_function(
                            value.own.id,
                            HostFunction { name, is_builtin: true, ..HostFunction::default() },
                        );
                        self.function_word(value.own.id)
                    }
                }
            }
            _ => return Err(Strange("a value of a plugin")),
        })
    }

    pub(crate) fn keep_builtin_of_host(&mut self, name: &str, value: Word) {
        if name == "nixPath" {
            self.host.known.nix_path = Some(value);
        }
        self.host.builtins.insert(name.as_bytes().to_vec(), value);
    }

    fn builtin_named(&self, name: &[u8]) -> Option<Word> {
        self.host.builtins.get(name).copied()
    }

    /// The value of a constant of the host.
    pub(crate) fn constant_of_host(&mut self, value: Ref) -> Word {
        native::host::there(|| self.known_word_of(value))
    }

    fn function_word(&mut self, id: u64) -> Word {
        let number = self.heap.int(id as i64);
        let function = self.heap.partial(self.host.function_word, &[number]);
        self.host.functions.push((function, id));
        function
    }

    fn set_of_host(&mut self, value: &Value) -> Word {
        if value.count == 0 && !value.attrs.is_null() {
            return self.new_empty_set();
        }
        let (mut entries, mut places) = (Vec::new(), Vec::new());
        let attrs = value.attrs();
        let values = self.words_of(&attrs.iter().map(|attr| attr.value).collect::<Vec<Ref>>());
        for (attr, value) in attrs.iter().zip(values) {
            let name = self.name_of_host(attr.name);
            entries.push((name, value));
            places.push((name, attr.pos));
        }
        let origin = self.origin_in_host(places);
        self.set_of(&mut entries, origin)
    }

    /// The origin of a set whose names have these places.
    fn origin_in_host(&mut self, places: Vec<(Sym, u64)>) -> OriginId {
        let of_host = places.into_iter().filter(|(_, place)| place & layout::HOST_POS != 0);
        let mut places: Vec<(Sym, u32)> = of_host.map(|(name, place)| (name, place as u32)).collect();
        if places.is_empty() {
            return 0;
        }
        places.sort_unstable();
        // A function of Nix makes sets with the same places again and again.
        if let Some(&origin) = self.host.origins.get(&places[..]) {
            return origin;
        }
        let places: Places = Arc::from(places);
        let index = {
            let _lock = self.host.known.lock();
            self.host.known.places.push(places.clone());
            self.host.known.places.len() as u32 - 1
        };
        let origin = self.origin(OriginEntry::Host(index));
        self.host.origins.insert(places, origin);
        origin
    }

    fn keep_function(&mut self, value: &Value, function: &Function, formals: &[layout::Formal]) {
        let mut name_of = |name: u32| (name != 0).then(|| self.name_of_host(name));
        let (name, argument) = (name_of(function.name), name_of(function.argument));
        let places = formals.iter().map(|formal| (self.name_of_host(formal.name), formal.pos)).collect();
        let args = self.origin_in_host(places);
        let formals = (function.has_formals != 0)
            .then(|| formals.iter().map(|formal| (self.name_of_host(formal.name), formal.has_default != 0)).collect());
        let (has_ellipsis, at) = (function.has_ellipsis != 0, place_of_number(value.pos));
        let function = HostFunction { name, is_builtin: false, argument, formals, has_ellipsis, at, args };
        self.know_function(value.own.id, function);
    }

    fn know_function(&mut self, id: u64, function: HostFunction) {
        let _lock = self.host.known.lock();
        self.host.known.functions.insert(id, function);
    }

    /// None: it is no function of the host, or it is a builtin of it.
    pub(crate) fn function_of_host(&self, value: Word) -> Option<HostFunction> {
        self.any_function_of_host(value).filter(|function| !function.is_builtin)
    }

    pub(super) fn any_function_of_host(&self, value: Word) -> Option<HostFunction> {
        let id = self.host_function(value)?;
        let _lock = self.host.known.lock();
        self.host.known.functions.get(&id).cloned()
    }

    /// `functionArgs`. None: it is no function of the host.
    pub(crate) fn args_of_host_function(&mut self, function: Word) -> Option<Word> {
        let function = self.any_function_of_host(function)?;
        let formals = function.formals.unwrap_or_default().into_iter();
        let mut entries: Vec<(Sym, Word)> = formals.map(|(name, default)| (name, bool_word(default))).collect();
        Some(self.set_of(&mut entries, function.args))
    }

    /// The place of a name in a set of the host.
    pub(crate) fn place_in_host_set(&self, set: u32, name: Sym) -> Option<Pos> {
        let _lock = self.host.known.lock();
        let places = &self.host.known.places[set as usize];
        let place = places.binary_search_by_key(&name, |&(name, _)| name).ok()?;
        Some(Pos { file: HOST_FILE, byte: places[place].1 })
    }

    // Texts for messages.

    /// Whether `value` is a function whose text only this module knows.
    pub(crate) fn is_function_of_host(&self, value: Word) -> bool {
        self.heap.as_partial(value).is_some_and(|_| {
            let (inner, _) = self.innermost(value);
            inner == self.host.function_word || is_of_host(inner)
        })
    }

    /// As `Printer::printFunction` of Nix.
    pub(crate) fn show_function_of_host(&mut self, value: Word, out: &mut Vec<u8>) {
        let Some(function) = self.function_of_host(value) else {
            let (name, arguments) = self.builtin_and_arguments(value);
            let start = if arguments.is_empty() { "«primop " } else { "«partially applied primop " };
            out.extend_from_slice(&[start.as_bytes(), &name, "»".as_bytes()].concat());
            return;
        };
        out.extend_from_slice("«lambda".as_bytes());
        if let Some(name) = function.name {
            out.push(b' ');
            write_name(self.syms.text(name), out);
        }
        if let Some((path, line, column)) = function.at.and_then(|at| self.host_place(at)) {
            out.extend_from_slice(&[b" @ ", &path[..], format!(":{line}:{column}").as_bytes()].concat());
        }
        out.extend_from_slice("»".as_bytes());
    }

    /// `showType` of Nix for a function of the host.
    pub(crate) fn type_of_host_function(&self, value: Word) -> Vec<u8> {
        if self.function_of_host(value).is_some() {
            return b"a function".to_vec();
        }
        let (name, arguments) = self.builtin_and_arguments(value);
        let start =
            if arguments.is_empty() { "the built-in function '" } else { "the partially applied built-in function '" };
        [start.as_bytes(), &name, b"'"].concat()
    }

    /// The value of a cell of the host if Nix has it already. This evaluates nothing.
    pub(crate) fn value_that_host_has(&mut self, cell: Word) -> Option<Word> {
        let id = self.waiting_host_value(cell)?;
        self.need_main().ok()?;
        let value = native::host::there(|| {
            if asking::look(id) != state::DONE {
                return None;
            }
            let value = asking::force(id, 0, 0).ok()?;
            self.value_of_host(&value).ok()
        })?;
        self.heap.done(value)
    }

    /// The file, the line and the column of a place of the host.
    pub(crate) fn host_place(&mut self, at: Pos) -> Option<(Vec<u8>, u32, u32)> {
        self.need_main().ok()?;
        native::host::there(|| asking::place(number_of_place(Some(at))))
    }

    /// Fails for an answer that this evaluator cannot have, or gives its value.
    pub(super) fn value_or_strange(&mut self, value: Result<Word, Strange>) -> Result<Word, Failed> {
        match value {
            Ok(value) => self.forced(value),
            Err(Strange(why)) => Err(self.leave_json_to_host().unwrap_or_else(|| self.leave_to_host(why))),
        }
    }
}
