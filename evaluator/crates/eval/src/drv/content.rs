//! A key for all that a derivation depends on, without its texts. Most derivations of a large evaluation equal an older one.

use super::options::BUILDER_RPC;
use super::{FOLD, FOLD_2, Key, folded, words};
use crate::collect::Caller;
use crate::error::Failed;
use crate::spath::Method;
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

/// The hashes of long strings by their words. Equal long strings mostly have one word, so nobody reads them again.
const SLOTS: usize = 1 << 12;
const LONG: usize = 256;

#[derive(Clone, Copy, Default)]
pub(crate) struct Long {
    word: Word,
    hash: (u64, u64),
}

/// What a value looks like in the key. A string, a list and a set end before what comes next, because each has a length.
mod mark {
    pub const STRING: u64 = 1;
    pub const LONG: u64 = 2;
    pub const PATH: u64 = 3;
    pub const LIST: u64 = 4;
    pub const SET: u64 = 5;
    pub const INT: u64 = 6;
    pub const FLOAT: u64 = 7;
    pub const CONSTANT: u64 = 8;
    pub const SYMBOL: u64 = 9;
}

impl Key {
    #[inline(always)]
    fn add_number(&mut self, mark: u64, number: u64) {
        self.0 = folded(self.0 ^ number, mark ^ FOLD);
        self.1 = folded(self.1 ^ number, mark ^ FOLD_2).wrapping_add(self.0);
    }
}

/// The key so far. The caller has no words but those from `Vm::keep`.
struct Content {
    key: Key,
    caller: Caller,
}

impl Content {
    #[inline(always)]
    fn add_number(&mut self, mark: u64, number: u64) {
        self.key.add_number(mark, number);
    }
}

impl Vm {
    /// It forces the same cells as `read_attributes`, in the same order and at the same depth. `None` means that
    /// `read_attributes` must do the work: there is a warning or a function to call. The set can have another word then.
    ///
    /// After an error, `read_attributes` must make the message. But a helper gives a failed thunk back, so it would evaluate it
    /// again. In a chain of derivations, each level would do this for all levels below it. So a helper ends with this error.
    pub(super) fn content_key(&mut self, caller: Caller, attrs: &mut Word) -> Result<Option<u128>, Failed> {
        let set = self.keep(*attrs);
        let mut to = Content { key: Key(self.drvs.seed, 0), caller };
        // An attribute can make other derivations and catch their errors.
        let outer = std::mem::replace(&mut self.drafts.has_failed, false);
        let result = self.add_attributes(set, &mut to);
        let has_failed = std::mem::replace(&mut self.drafts.has_failed, outer);
        *attrs = self.kept(set);
        self.forget(set);
        if has_failed && self.is_helper() {
            return Err(Failed);
        }
        Ok(result.map(|()| to.key.value()))
    }

    /// `set` is from `Vm::keep`.
    fn add_attributes(&mut self, set: usize, to: &mut Content) -> Option<()> {
        let caller = to.caller;
        let structured = self.quick_flag(caller, set, sym::STRUCTURED_ATTRS)?;
        let ignore_nulls = self.quick_flag(caller, set, sym::IGNORE_NULLS)?;
        let attrs = self.kept(set);
        if !self.drafts.only_looks {
            self.offer_attributes(attrs, structured);
        }
        to.add_number(structured as u64, ignore_nulls as u64);
        let shape = self.shape_of(attrs);
        for k in 0..self.set_size(attrs) {
            let (name, mut cell) = self.nth_by_name(self.kept(set), shape, k);
            if name == sym::IGNORE_NULLS {
                continue;
            }
            if ignore_nulls {
                cell = self.quick_ready(caller, cell)?;
                if self.quick_forced(caller, cell)? == NULL {
                    continue;
                }
            }
            to.add_number(0, name as u64);
            match name {
                sym::CONTENT_ADDRESSED | sym::IMPURE => {
                    if self.quick_forced(caller, cell)? != FALSE {
                        return None;
                    }
                }
                sym::STRUCTURED_ATTRS if structured => {}
                sym::JSON => return None,
                sym::ARGS => {
                    let args = self.quick_forced(caller, cell)?;
                    if !self.heap.is_list(args) {
                        return None;
                    }
                    self.add_list(args, false, to)?;
                }
                _ => {
                    if structured && has_warning(name) {
                        return None;
                    }
                    self.add_cell(cell, structured, to)?;
                    let (_, cell) = self.nth_by_name(self.kept(set), shape, k);
                    if !self.is_simple(name, cell, structured) {
                        return None;
                    }
                }
            }
        }
        Some(())
    }

    /// As `forced`, but it leaves an error as it was before somebody asked for the cell, because `read_attributes` asks again.
    #[inline(always)]
    fn quick_forced(&mut self, caller: Caller, cell: Word) -> Option<Word> {
        match self.heap.settled(cell) {
            Some(value) => Some(value),
            None => {
                let cell = self.quick_ready(caller, cell)?;
                if self.drafts.only_looks { self.heap.done(cell) } else { self.forced(cell).ok() }
            }
        }
    }

    /// See `Vm::ready`.
    #[inline(never)]
    fn quick_ready(&mut self, caller: Caller, cell: Word) -> Option<Word> {
        if self.drafts.only_looks {
            return Some(cell);
        }
        let result = self.ready(caller, cell, &mut []);
        if result.is_err() {
            self.drafts.has_failed = true;
            self.error.ask_again();
        }
        result.ok()
    }

    fn quick_flag(&mut self, caller: Caller, set: usize, name: Sym) -> Option<bool> {
        let Some(cell) = self.get(self.kept(set), name) else { return Some(false) };
        match self.quick_forced(caller, cell)? {
            TRUE => Some(true),
            FALSE => Some(false),
            _ => None,
        }
    }

    /// False if `read_attributes` could fail for the attribute before it forces the next one, or knows more about it.
    fn is_simple(&mut self, name: Sym, cell: Word, structured: bool) -> bool {
        match name {
            sym::OUTPUTS => return self.has_plain_names(cell, structured),
            sym::REQUIRED_SYSTEM_FEATURES if structured => return self.has_no_rpc(cell),
            sym::BUILDER | sym::SYSTEM | sym::OUTPUT_HASH if !structured => return true,
            sym::BUILDER | sym::SYSTEM | sym::OUTPUT_HASH | sym::OUTPUT_HASH_ALGO | sym::OUTPUT_HASH_MODE => {}
            _ => return name != sym::EXPORT_REFERENCES_GRAPH,
        }
        let Some(value) = self.heap.done(cell) else { return false };
        let Some((text, context)) = self.heap.str(&self.syms, value) else {
            return name == sym::OUTPUT_HASH_ALGO && !structured && value == NULL;
        };
        match name {
            sym::BUILDER => true,
            _ if context != 0 => false,
            sym::OUTPUT_HASH_ALGO => matches!(text, b"" | b"sha256" | b"sha512" | b"sha1" | b"md5"),
            sym::OUTPUT_HASH_MODE => matches!(Method::parse(text), Some(Method::Flat | Method::Nar)),
            _ => true,
        }
    }

    fn has_no_rpc(&self, cell: Word) -> bool {
        let Some(items) = self.heap.done(cell).and_then(|list| self.heap.items(list)) else { return false };
        items.iter().all(|&item| match self.heap.done(item).and_then(|item| self.heap.str(&self.syms, item)) {
            Some((text, context)) => context == 0 && text != BUILDER_RPC,
            None => false,
        })
    }

    /// Whether the outputs are strings without contexts, and all differ.
    fn has_plain_names(&self, cell: Word, structured: bool) -> bool {
        let Some(value) = self.heap.done(cell) else { return false };
        let one = [value];
        let items = match self.heap.items(value) {
            Some(items) => items,
            None if structured => return false,
            None => &one,
        };
        let mut seen: [&[u8]; 16] = [b""; 16];
        let mut count = 0;
        for &item in items {
            let Some((text, 0)) = self.heap.done(item).and_then(|item| self.heap.str(&self.syms, item)) else {
                return false;
            };
            for name in words(text) {
                if count == seen.len() || seen[..count].contains(&name) || name == b"drvPath" {
                    return false;
                }
                seen[count] = name;
                count += 1;
            }
        }
        count > 0
    }

    /// `json` is for structured attributes.
    #[inline(always)]
    fn add_cell(&mut self, cell: Word, json: bool, to: &mut Content) -> Option<()> {
        match self.heap.settled(cell) {
            Some(value) if self.heap.is_string(value) => self.add_string(value, to),
            _ => self.add_other(cell, json, to),
        }
    }

    #[inline(never)]
    fn add_other(&mut self, cell: Word, json: bool, to: &mut Content) -> Option<()> {
        if json {
            return self.quick_nested(|vm| {
                let value = vm.quick_forced(to.caller, cell)?;
                vm.add_value(value, json, to)
            });
        }
        let value = self.quick_forced(to.caller, cell)?;
        if self.heap.is_string(value) {
            return self.add_string(value, to);
        }
        self.quick_nested(|vm| vm.add_value(value, json, to))
    }

    fn add_value(&mut self, value: Word, json: bool, to: &mut Content) -> Option<()> {
        if self.heap.is_string(value) {
            self.add_string(value, to)?;
        } else if let Some(i) = self.heap.as_int(value) {
            to.add_number(mark::INT, i as u64);
        } else if self.is_set(value) {
            self.add_set(value, json, to)?;
        } else if self.heap.is_list(value) {
            self.add_list(value, json, to)?;
        } else if let Some(path) = self.heap.as_path(value) {
            let path = path.to_vec();
            let (copy, context) = match self.drafts.only_looks {
                true => self.known_copy(&path)?,
                false => self.copy_to_store(&path).ok()?,
            };
            to.add_number(mark::PATH, (context as u64) << 32 | copy as u64);
        } else if let Some(f) = self.heap.as_float(value) {
            to.add_number(mark::FLOAT, f.to_bits());
        } else if matches!(value, NULL | TRUE | FALSE) {
            to.add_number(mark::CONSTANT, value as u64);
        } else {
            return None;
        }
        Some(())
    }

    fn add_list(&mut self, list: Word, json: bool, to: &mut Content) -> Option<()> {
        let n = self.length(list);
        to.add_number(mark::LIST, n as u64);
        if self.is_helper() {
            self.ask_for_parts(n)?;
        }
        let list = self.keep(list);
        for i in 0..n {
            self.add_cell(self.heap.item(self.kept(list), i), json, to)?;
        }
        self.forget(list);
        Some(())
    }

    fn add_set(&mut self, set: Word, json: bool, to: &mut Content) -> Option<()> {
        if self.get_known(set, sym::TO_STRING).is_some() {
            return None;
        }
        if let Some(cell) = self.get_known(set, sym::OUT_PATH) {
            let value = self.quick_forced(to.caller, cell)?;
            if self.heap.is_string(value) {
                return self.add_string(value, to);
            }
            return if self.is_set(value) { self.quick_nested(|vm| vm.add_set(value, json, to)) } else { None };
        }
        if !json {
            return None;
        }
        let shape = self.shape_of(set);
        let n = self.set_size(set);
        if self.is_helper() {
            self.ask_for_parts(n as usize)?;
        }
        to.add_number(mark::SET, n as u64);
        let set = self.keep(set);
        for k in 0..n {
            let (name, cell) = self.nth_by_name(self.kept(set), shape, k);
            to.add_number(0, name as u64);
            self.add_cell(cell, json, to)?;
        }
        self.forget(set);
        Some(())
    }

    #[cold]
    fn ask_for_parts(&mut self, count: usize) -> Option<()> {
        self.go_on_ahead().and_then(|()| self.ask_time(20 * count)).ok()
    }

    #[inline(always)]
    fn quick_nested(&mut self, f: impl FnOnce(&mut Vm) -> Option<()>) -> Option<()> {
        self.nested(|vm| f(vm).ok_or(crate::error::Failed)).ok()
    }

    /// `None` for a text that is not UTF-8, because JSON cannot have it. A symbol gets no check: then `read_attributes` finds
    /// the error after all attributes have values.
    fn add_string(&mut self, string: Word, to: &mut Content) -> Option<()> {
        if is_symbol(string) {
            to.add_number(mark::SYMBOL, string as u64);
            return Some(());
        }
        let (text, context) = self.heap.str(&self.syms, string)?;
        if text.len() < LONG {
            to.add_number(mark::STRING, context as u64);
            return add_text(text, &mut to.key);
        }
        let seed = self.drvs.seed;
        let hash_of = |text: &[u8]| {
            let mut hash = Key(seed, FOLD_2);
            add_text(text, &mut hash).map(|()| (hash.0, hash.1))
        };
        let slot = string as usize % SLOTS;
        let known = self.heap.by_word.hashes.get(slot).filter(|long| long.word == string);
        let hash = match known.map(|long| long.hash) {
            Some(hash) => {
                debug_assert_eq!(Some(hash), hash_of(text), "a word of another text");
                hash
            }
            None => {
                self.ask_room(text.len()).ok()?;
                let hash = hash_of(self.text_of(string))?;
                let hashes = &mut self.heap.by_word.hashes;
                hashes.resize(SLOTS, Long::default());
                hashes[slot] = Long { word: string, hash };
                hash
            }
        };
        to.add_number(mark::LONG, context as u64);
        to.add_number(hash.0, hash.1);
        Some(())
    }
}

fn add_text(text: &[u8], key: &mut Key) -> Option<()> {
    (key.add(text) || std::str::from_utf8(text).is_ok()).then_some(())
}

fn has_warning(name: Sym) -> bool {
    matches!(
        name,
        sym::ALLOWED_REFERENCES
            | sym::ALLOWED_REQUISITES
            | sym::DISALLOWED_REFERENCES
            | sym::DISALLOWED_REQUISITES
            | sym::MAX_SIZE
            | sym::MAX_CLOSURE_SIZE
    )
}
