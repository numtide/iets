//! The builtins, and what they have in common.
//!
//! A builtin is `fn(&mut Vm, Args) -> Answer`. It reads its arguments with `vm.arg`. Its result is a value, or a cell that the
//! loop forces then. The list in each file has its name, its arity, how the loop treats its last argument, and the function.

pub(crate) mod basics;
#[cfg(test)]
mod cases;
pub(crate) mod host;
mod keys;
#[cfg(test)]
mod limits;
mod lists;
pub mod messages;
mod numbers;
mod paths;
mod peeksort;
mod sets;
mod stores;
mod strings;
mod width;

use crate::collect::{Caller, Held};
use crate::error::{Class, Failed, Msg};
use crate::host::HostBuiltin;
use crate::internal;
use crate::ops::Coerce;
pub use crate::run::Args;
use crate::sym;
use crate::sys;
use crate::vm::Vm;
use crate::word::*;

/// How the loop gives the last argument.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Last {
    /// The cell.
    Cell,
    /// The value. The loop forces it without a thunk. Use this only if Nix forces the last argument first.
    Value,
    /// For `tryEval` and `addErrorContext`: the loop does all the work.
    Try,
    Context,
}

#[derive(Clone, Copy)]
pub struct Builtin {
    /// As Nix registers it. With `__`, only the global name has them.
    pub name: &'static str,
    pub arity: u8,
    pub last: Last,
    pub f: fn(&mut Vm, Args) -> Word,
}

pub(crate) type Answer = Result<Word, Failed>;

/// `"name" arity last function;`
macro_rules! builtins {
    ($($name:literal $arity:literal $last:ident $function:expr;)*) => {
        pub(super) const LIST: &[crate::builtins::Builtin] = &[$(crate::builtins::Builtin {
            name: $name,
            arity: $arity,
            last: crate::builtins::Last::$last,
            f: |vm, args| $function(vm, args).unwrap_or_else(|_| vm.fail_builtin($name)),
        }),*];
    };
}
use builtins;

const LISTS: [&[Builtin]; 8] =
    [basics::LIST, numbers::LIST, lists::LIST, sets::LIST, strings::LIST, paths::LIST, stores::LIST, host::LIST];

const COUNT: usize = {
    let (mut count, mut i) = (0, 0);
    while i < LISTS.len() {
        count += LISTS[i].len();
        i += 1;
    }
    count
};

/// By number: the word of a builtin is `FIRST_BUILTIN` and this index.
pub static BUILTINS: [Builtin; COUNT] = {
    let mut all = [LISTS[0][0]; COUNT];
    let (mut to, mut i) = (0, 0);
    while i < LISTS.len() {
        let mut k = 0;
        while k < LISTS[i].len() {
            all[to] = LISTS[i][k];
            to += 1;
            k += 1;
        }
        i += 1;
    }
    all
};

/// Builtins that exist only with an experimental feature.
const EXPERIMENTAL: [(&str, &str); 3] =
    [("fetchTree", "fetch-tree"), ("__fetchClosure", "fetch-closure"), ("__outputOf", "dynamic-derivations")];

/// No expression can name these. The evaluator gives them to its own code.
const HIDDEN: [&str; 5] =
    ["__lineOfPosition", "__columnOfPosition", "fetchFinalTree", "unknownTreeAttribute", "countRevisions"];

fn short_name(name: &str) -> &str {
    name.strip_prefix("__").unwrap_or(name)
}

fn word_of(is_it: impl Fn(&Builtin) -> bool) -> Option<Word> {
    BUILTINS.iter().position(is_it).map(|index| FIRST_BUILTIN + index as u32)
}

/// A builtin that the language does not have.
pub(crate) fn internal_builtin(name: &str) -> Word {
    word_of(|builtin| builtin.name == name).expect("a builtin")
}

impl Vm {
    fn is_enabled(&self, builtin: &str) -> bool {
        if HIDDEN.contains(&builtin) || host::is_nameless(builtin) {
            return false;
        }
        let needed = EXPERIMENTAL.iter().find(|entry| entry.0 == builtin);
        needed.is_none_or(|entry| self.has_feature(entry.1))
    }

    /// The name without `__`.
    pub fn builtin_name(&self, f: Word) -> &'static str {
        short_name(BUILTINS[(f - FIRST_BUILTIN) as usize].name)
    }

    pub(crate) fn define_builtins(&mut self) {
        let mut members = Vec::new();
        match self.options.builtins.take() {
            Some(builtins) => self.define_builtins_of_host(&builtins, &mut members),
            None => self.define_own_builtins(&mut members),
        }

        // `builtins` has itself, and `derivation` needs it.
        let (own_name, derivation) = (self.syms.intern(b"builtins"), self.syms.intern(b"derivation"));
        members.extend([(own_name, NULL), (derivation, NULL)]);
        let builtins = self.set_of(&mut members, 0);
        self.generator.define(own_name, builtins);
        self.fill_slot(builtins, own_name, builtins);
        let function = self.derivation_function();
        self.generator.define(derivation, function);
        self.fill_slot(builtins, derivation, function);
    }

    fn define_own_builtins(&mut self, members: &mut Vec<(Sym, Word)>) {
        for (i, builtin) in BUILTINS.iter().enumerate() {
            if self.is_enabled(builtin.name) {
                self.define(builtin.name, FIRST_BUILTIN + i as u32, members);
            }
        }
        self.define_constants(members);
        let now = self.heap.int(sys::now());
        let system = self.heap.string(&self.options.system, 0);
        let store = self.heap.string(&self.options.store_dir, 0);
        let version = self.heap.string(b"2.36.0", 0);
        let search_path = self.search_path_value();
        if !self.options.pure {
            self.define("__currentTime", now, members);
            self.define("__currentSystem", system, members);
        }
        self.define("__nixVersion", version, members);
        self.define("__storeDir", store, members);
        self.define("__langVersion", FIRST_INT | 6, members);
        self.define("__nixPath", search_path, members);
    }

    fn define_constants(&mut self, members: &mut Vec<(Sym, Word)>) {
        for (name, value) in [("true", TRUE), ("false", FALSE), ("null", NULL)] {
            self.define(name, value, members);
        }
    }

    fn define_builtins_of_host(&mut self, builtins: &[HostBuiltin], members: &mut Vec<(Sym, Word)>) {
        self.define_constants(members);
        for builtin in builtins {
            if builtin.arity == 0 && host::is_own_constant(&builtin.name) {
                continue;
            }
            let value = match builtin.arity {
                0 => self.constant_of_host(builtin.value),
                _ => self.function_for(builtin),
            };
            self.keep_builtin_of_host(&builtin.name, value);
            if !builtin.is_internal {
                let start = if builtin.is_global { "" } else { "__" };
                self.define(&format!("{start}{}", builtin.name), value, members);
            }
        }
    }

    fn define(&mut self, name: &str, value: Word, members: &mut Vec<(Sym, Word)>) {
        let global = self.syms.intern(name.as_bytes());
        self.generator.define(global, value);
        let member = self.syms.intern(short_name(name).as_bytes());
        members.push((member, value));
    }

    fn search_path_value(&mut self) -> Word {
        let entries = std::mem::take(&mut self.options.search_path);
        let mut items = Vec::with_capacity(entries.len());
        for (prefix, path) in &entries {
            let (prefix, path) = (self.heap.string(prefix, 0), self.heap.string(path, 0));
            let mut names = [(sym::PATH, path), (sym::PREFIX, prefix)];
            items.push(self.set_of(&mut names, 0));
        }
        self.options.search_path = entries;
        self.heap.list(&items)
    }

    /// The function `derivation`. Nix has the same text.
    fn derivation_function(&mut self) -> Word {
        let late = std::mem::replace(&mut self.options.late, false);
        let check = std::mem::replace(&mut self.options.check, crate::check::CheckMode::Off);
        let cell = self.import(internal::DERIVATION);
        self.options.late = late;
        self.options.check = check;
        let function = self.force(cell);
        assert!(function != ERR, "derivation.nix: {:?}", self.error.current);
        function
    }

    // Arguments. Each function forces a cell and checks its type.

    /// One of the functions below, and the trace for its failure.
    #[inline(always)]
    pub fn need<T>(
        &mut self,
        how: impl Fn(&mut Vm, Word) -> Result<T, Failed>,
        cell: Word,
        why: &str,
    ) -> Result<T, Failed> {
        let result = how(self, cell);
        self.explain(result, why)
    }

    /// As `need`, for an argument of a builtin that has no words but those in `held`. They can change.
    #[inline(always)]
    pub fn need_arg<T>(
        &mut self,
        a: Args,
        i: u32,
        held: &mut [&mut dyn Held],
        how: impl Fn(&mut Vm, Word) -> Result<T, Failed>,
        why: &str,
    ) -> Result<T, Failed> {
        let result = match self.ready_value(Caller::Builtin(a), self.arg(a, i), held) {
            Ok(value) => how(self, value),
            Err(failed) => Err(failed),
        };
        self.explain(result, why)
    }

    /// `need_arg` for a function.
    #[inline(always)]
    pub fn function_arg(&mut self, a: Args, i: u32, held: &mut [&mut dyn Held], why: &str) -> Result<Word, Failed> {
        match self.ready_value(Caller::Builtin(a), self.arg(a, i), held) {
            Ok(value) if self.heap.is_function(value) => Ok(value),
            other => {
                let result = other.and_then(|value| self.need_function(value));
                self.explain(result, why)
            }
        }
    }

    /// As `list_for`, for an argument, as in `need_arg`.
    #[inline(always)]
    pub fn list_arg(&mut self, a: Args, i: u32, held: &mut [&mut dyn Held], why: &str) -> Result<Word, Failed> {
        self.list_at(a, self.arg(a, i), held, why)
    }

    /// As `set_for`, for an argument, as in `need_arg`.
    #[inline(always)]
    pub fn set_from_arg(&mut self, a: Args, i: u32, held: &mut [&mut dyn Held], why: &str) -> Result<Word, Failed> {
        self.set_at(a, self.arg(a, i), held, why)
    }

    /// As `list_for`, for a cell that a builtin has, as in `ready_value`.
    #[inline(always)]
    pub fn list_at(&mut self, a: Args, cell: Word, held: &mut [&mut dyn Held], why: &str) -> Result<Word, Failed> {
        let list = self.ready_value(Caller::Builtin(a), cell, held)?;
        if self.heap.is_list(list) { Ok(list) } else { self.list_for(list, why) }
    }

    /// As `set_for`, for a cell that a builtin has, as in `ready_value`.
    #[inline(always)]
    pub fn set_at(&mut self, a: Args, cell: Word, held: &mut [&mut dyn Held], why: &str) -> Result<Word, Failed> {
        let set = self.ready_value(Caller::Builtin(a), cell, held)?;
        if self.is_set(set) { Ok(set) } else { self.set_for(set, why) }
    }

    /// Nix gives the reason only for a value that is no list, and not for a failure to get the value.
    #[inline(always)]
    pub fn list_for(&mut self, cell: Word, why: &str) -> Result<Word, Failed> {
        let value = self.forced(cell)?;
        if self.heap.is_list(value) {
            return Ok(value);
        }
        let failed = self.wrong_type("a list", cell);
        self.explain(Err(failed), why)
    }

    /// As for a list.
    #[inline(always)]
    pub fn set_for(&mut self, cell: Word, why: &str) -> Result<Word, Failed> {
        let value = self.forced(cell)?;
        if self.is_set(value) {
            return Ok(value);
        }
        let failed = self.wrong_type("a set", cell);
        self.explain(Err(failed), why)
    }

    /// As `set_for`, for an operation with all names of the set.
    #[inline(always)]
    pub fn whole_set_for(&mut self, cell: Word, why: &str) -> Result<Word, Failed> {
        let set = self.set_for(cell, why)?;
        self.ask_names_of(set)?;
        Ok(set)
    }

    /// As `whole_set_for`, for an argument of a builtin that has no words.
    #[inline(always)]
    pub fn whole_set_from_arg(&mut self, a: Args, i: u32, why: &str) -> Result<Word, Failed> {
        let set = self.set_from_arg(a, i, &mut [], why)?;
        self.ask_names_of(set)?;
        Ok(set)
    }

    /// The string for an argument of a builtin that has no words. Nix gives the reason only for a value that has no text.
    pub fn text_arg(&mut self, a: Args, i: u32, how: Coerce, why: &'static str) -> Result<Word, Failed> {
        self.coerced_by(Caller::Builtin(a), self.arg(a, i), how, why)
    }

    /// The cell of a name that must exist.
    pub fn attr_for(&mut self, set: Word, name: Sym, why: &str) -> Result<Word, Failed> {
        let cell = self.need_attr(set, name);
        self.explain(cell, why)
    }

    /// Does something that can fail and keeps the current error.
    pub fn aside<T>(&mut self, f: impl FnOnce(&mut Vm) -> T) -> T {
        let waiting = self.error.set_aside();
        let result = f(self);
        self.error.resume(waiting);
        result
    }

    #[inline(always)]
    pub fn need_set(&mut self, cell: Word) -> Result<Word, Failed> {
        let value = self.forced(cell)?;
        if self.is_set(value) { Ok(value) } else { Err(self.wrong_type("a set", cell)) }
    }

    #[inline(always)]
    pub fn need_list(&mut self, cell: Word) -> Result<Word, Failed> {
        let value = self.forced(cell)?;
        if self.heap.is_list(value) { Ok(value) } else { Err(self.wrong_type("a list", cell)) }
    }

    #[inline(always)]
    pub fn need_bool(&mut self, cell: Word) -> Result<bool, Failed> {
        match self.forced(cell)? {
            TRUE => Ok(true),
            FALSE => Ok(false),
            _ => Err(self.wrong_type("a Boolean", cell)),
        }
    }

    #[inline(always)]
    pub fn need_int(&mut self, cell: Word) -> Result<i64, Failed> {
        let value = self.forced(cell)?;
        match self.heap.as_int(value) {
            Some(i) => Ok(i),
            None => Err(self.wrong_type("an integer", cell)),
        }
    }

    /// The value of a function, or of a set that acts as one.
    #[inline(always)]
    pub fn need_function(&mut self, cell: Word) -> Result<Word, Failed> {
        let value = self.forced(cell)?;
        if self.heap.is_function(value) || self.is_set(value) && self.get(value, sym::FUNCTOR).is_some() {
            Ok(value)
        } else {
            Err(self.wrong_type("a function", cell))
        }
    }

    /// The value of a string. Its context can be anything.
    #[inline(always)]
    pub fn need_string(&mut self, cell: Word) -> Result<Word, Failed> {
        let value = self.forced(cell)?;
        if self.heap.is_string(value) { Ok(value) } else { Err(self.wrong_type("a string", cell)) }
    }

    /// The value of a string without context.
    #[inline(always)]
    pub fn need_plain_string(&mut self, cell: Word) -> Result<Word, Failed> {
        let value = self.need_string(cell)?;
        if self.heap.context(value) == 0 { Ok(value) } else { Err(self.unwanted_context(value)) }
    }

    pub fn need_plain_text(&mut self, cell: Word) -> Result<Vec<u8>, Failed> {
        let value = self.need_plain_string(cell)?;
        self.ask_room(self.text_of(value).len())?;
        Ok(self.text_of(value).to_vec())
    }

    /// The symbol of a string without context.
    #[inline(always)]
    pub fn need_symbol(&mut self, cell: Word) -> Result<Sym, Failed> {
        let value = self.need_plain_string(cell)?;
        if is_symbol(value) {
            return Ok(word_sym(value));
        }
        let size = self.heap.text_of_object(value).len();
        self.ask_room(size)?;
        Ok(self.syms.intern(self.heap.text_of_object(value)))
    }

    /// As `need_symbol`, for a text that Nix uses as a name of an attribute.
    #[inline(always)]
    pub fn need_name(&mut self, cell: Word) -> Result<Sym, Failed> {
        let name = self.need_symbol(cell)?;
        self.ranks.note(name);
        Ok(name)
    }

    /// The cell of a name that must exist.
    pub fn need_attr(&mut self, set: Word, name: Sym) -> Result<Word, Failed> {
        match self.get(set, name) {
            Some(cell) => Ok(cell),
            None => Err(self.missing_attribute(name)),
        }
    }

    #[cold]
    #[inline(never)]
    fn wrong_type(&mut self, expected: &str, cell: Word) -> Failed {
        self.fail_cell_type(expected, cell);
        Failed
    }

    #[cold]
    #[inline(never)]
    fn unwanted_context(&mut self, value: Word) -> Failed {
        let first = self.sorted_context(self.heap.context(value))[0];
        let shown = self.show_context_elem(first);
        let msg = Msg::new("the string '").bytes(self.text_of(value)).text("' is not allowed to refer to a store path");
        self.failed(Class::Eval, msg.text(" (such as '").bytes(&shown).text("')"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{eval, eval_with, vm};
    use crate::vm::Options;

    #[test]
    fn each_name_is_there_once() {
        let mut names: Vec<&str> = BUILTINS.iter().map(|builtin| builtin.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), COUNT);
    }

    /// `builtins.attrNames builtins` of Nix 2.36.0.
    #[test]
    fn has_the_names_of_nix() {
        let expected = "abort add addDrvOutputDependencies addErrorContext all any appendContext attrNames attrValues \
            baseNameOf bitAnd bitOr bitXor break builtins catAttrs ceil compareVersions concatLists concatMap \
            concatStringsSep convertHash currentSystem currentTime deepSeq derivation derivationStrict dirOf div elem \
            elemAt false fetchClosure fetchGit fetchMercurial fetchTarball fetchTree fetchurl filter filterSource findFile \
            flakeRefToString floor foldl' fromJSON fromTOML functionArgs genList genericClosure getAttr getContext getEnv \
            getFlake groupBy hasAttr hasContext hashFile hashString head import intersectAttrs isAttrs isBool isFloat \
            isFunction isInt isList isNull isPath isString langVersion length lessThan listToAttrs map mapAttrs match mul \
            nixPath nixVersion null outputOf parseDrvName parseFlakeRef partition path pathExists placeholder readDir \
            readFile readFileType removeAttrs replaceStrings scopedImport seq sort split splitVersion storeDir storePath \
            stringLength sub substring tail throw toFile toJSON toPath toString toXML trace traceVerbose true tryEval \
            typeOf unsafeDiscardOutputDependency unsafeDiscardStringContext unsafeGetAttrPos warn zipAttrsWith";
        let expected: Vec<&str> = expected.split_whitespace().collect();
        let names = "toString (builtins.attrNames builtins)";
        let features = EXPERIMENTAL.map(|(_, feature)| feature.to_string()).to_vec();
        let all = eval_with(Options { features, ..Options::default() }, names);
        assert_eq!(all, format!("\"{}\"", expected.join(" ")));
        let usual: Vec<&str> =
            expected.into_iter().filter(|&name| !matches!(name, "fetchTree" | "fetchClosure" | "outputOf")).collect();
        assert_eq!(eval(names), format!("\"{}\"", usual.join(" ")));
    }

    #[test]
    fn builtins_has_itself() {
        assert_eq!(eval("builtins.builtins.builtins ? derivation"), "true");
        assert_eq!(eval("builtins.isFunction builtins.derivation && __isFunction derivation"), "true");
        let (_lock, mut vm) = vm();
        let member = vm.eval_text(b"builtins.builtins.foldl'", b"/");
        let global = vm.eval_text(b"__foldl'", b"/");
        assert_eq!(vm.force(member), vm.force(global));
    }
}
