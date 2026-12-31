//! `derivationStrict`: from a set of attributes to a derivation. The source is N/primops.cc, `derivationStrictInternal`.

mod content;
mod known;
mod options;
mod read;
mod text;

use std::hash::{BuildHasher, Hasher as _};

use crate::ahead::Pace;
use crate::builtins::messages::{Level, Message, quietly};
use crate::collect::Caller;
use crate::ctx::{Elem, Union, tag};
use crate::error::{Class, Failed, Msg};
use crate::escape::{escape_from, write_escaped};
use crate::hash::Algo;
use crate::lanes_text::append;
use crate::maps::HashMap;
use crate::ops::{Coerce, Line};
use crate::par::How;
use crate::pos::Pos;
use crate::run::Args;
use crate::spath::{self, Method, NameError, check_name};
use crate::sym;
use crate::table::clear_buffer;
use crate::vm::Vm;
use crate::word::*;

pub(crate) use content::Long;
use known::{Inputs, Known, Made, Record};
use options::{BUILDER_RPC, is_option};

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Drvs {
    /// How many derivations were made, and the bytes of their texts.
    pub count: u64,
    pub bytes: u64,
    known: Known,
    /// The result by `content_key`.
    made: HashMap<u128, Word>,
    /// The attributes and the result of the first derivation with a name. A name that is new needs no `content_key`. When
    /// the name comes again, the attributes go to `made`, and they are `NONE` here.
    first: HashMap<u128, (Word, Word)>,
    /// For `Key`.
    seed: u64,
}

/// What each thread has of its own for this module. See `team::Caches`.
#[derive(Default)]
pub(crate) struct Drafts {
    /// Drafts that nobody uses, for their buffers. The attributes of a derivation can make other derivations.
    spare: Vec<Draft>,
    texts: [Vec<u8>; 2],
    /// How many warnings this thread gave about options.
    pub(crate) warnings: u64,
    pub(crate) held: Vec<Held>,
    /// `content_key` reads values that another thread perhaps made for nothing. This is no use of them, see `use_object`.
    only_looks: bool,
    /// The part of `content_key` that runs now has met an error.
    has_failed: bool,
}

/// A warning about an attribute. It waits, because the host gives it again if it makes the derivation. See `say_held`.
pub(crate) struct Held {
    doing: Msg,
    msg: Msg,
    at: Option<Pos>,
}

/// A derivation while its attributes are read.
#[derive(Default)]
struct Draft {
    /// The argument of `derivationStrict`.
    attrs: Word,
    name: Vec<u8>,
    /// `,("NAME","TEXT")` for each attribute, in the order of the names.
    env: Vec<u8>,
    /// The name of each entry of `env`, and where it ends.
    entries: Vec<(Sym, u32)>,
    /// `"TEXT"` for each argument, with commas.
    args: Vec<u8>,
    /// The attributes for `__structuredAttrs`.
    json: Vec<u8>,
    /// A text in them that JSON cannot have.
    json_problem: Option<String>,
    /// Those of them that are options for the builder.
    options: Vec<u8>,
    /// `exportReferencesGraph` without `__structuredAttrs`
    graph: Option<Vec<u8>>,
    /// With the characters of an ATerm.
    builder: Vec<u8>,
    system: Vec<u8>,
    /// In the order of their texts.
    outputs: Vec<Sym>,
    contexts: Union,
    /// The union of `contexts`, at the end.
    context: CtxId,
    output_hash: Option<Vec<u8>>,
    algo: Option<Algo>,
    method: Option<Method>,
    structured: bool,
    ignore_nulls: bool,
    content_addressed: bool,
    impure: bool,
    /// The builder registers its outputs itself, so it needs no variables for them.
    submits_outputs: bool,
    /// It has the system feature for that. Structured attributes do not say it here.
    needs_rpc: bool,
}

/// In place of a result: the host has to make the derivation. See `Vm::gives_features_to_host`.
const FOR_HOST: Word = NONE;

impl Draft {
    /// Whether it is a kind of derivation that an experimental feature brings.
    fn uses_features(&self) -> bool {
        self.content_addressed
            || self.impure
            || self.submits_outputs
            || matches!(self.method, Some(Method::Text | Method::Git))
    }

    fn reset(&mut self) {
        for text in [&mut self.name, &mut self.env, &mut self.args, &mut self.json, &mut self.options] {
            clear_buffer(text);
        }
        self.builder.clear();
        self.system.clear();
        (self.json_problem, self.graph) = (None, None);
        self.entries.clear();
        self.outputs.clear();
        self.contexts.clear();
        (self.context, self.output_hash, self.algo, self.method) = (0, None, None, None);
        for flag in [
            &mut self.structured,
            &mut self.ignore_nulls,
            &mut self.content_addressed,
            &mut self.impure,
            &mut self.submits_outputs,
            &mut self.needs_rpc,
        ] {
            *flag = false;
        }
    }
}

/// Where the paths of the outputs come from.
enum Outputs {
    /// The output `out` with a known hash.
    Fixed { path: Vec<u8>, algo: String, hash: String },
    /// The builder says what the outputs are. `hash` is empty or `impure`.
    Floating { algo: String, hash: &'static str },
    /// They follow from the text, if no input is deferred.
    Deferred,
}

impl Drvs {
    pub fn new() -> Drvs {
        Drvs { seed: std::hash::RandomState::new().build_hasher().finish() | 1, ..Drvs::default() }
    }

    /// The words that this module keeps. The attributes of a derivation are only there while something else has them, too. They make
    /// it faster when the same derivation comes again, but most of the heap can hang on them. `are_needed`: an expression can
    /// read the text of each derivation.
    pub(crate) fn words(&mut self, are_needed: bool) -> impl Iterator<Item = &mut Word> {
        let first = self.first.values_mut().map(|(_, made)| made);
        self.known.words(are_needed).chain(self.made.values_mut()).chain(first)
    }

    /// The same with all attributes.
    #[cfg(debug_assertions)]
    pub(crate) fn all_words(&mut self) -> Vec<Word> {
        let attributes: Vec<Word> = self.first.values().map(|(attrs, _)| *attrs).collect();
        self.words(true).map(|word| *word).chain(attributes).collect()
    }

    /// `renew` gives the new word of what is live. It is only for attributes that `words` did not give.
    pub(crate) fn move_attributes(&mut self, are_needed: bool, renew: impl Fn(Word) -> Option<Word>) {
        if !are_needed {
            self.known.move_attributes(&renew);
        }
        self.first.retain(|_, (attrs, _)| *attrs == NONE || renew(*attrs).map(|new| *attrs = new).is_some());
    }

    /// Forgets the results that are not old.
    pub(crate) fn forget_results(&mut self, is_old: impl Fn(Word) -> bool) {
        self.made.retain(|_, made| is_old(*made));
        self.first.retain(|_, (attrs, made)| is_old(*attrs) && is_old(*made));
    }

    /// The memory for what stays of each derivation.
    pub fn table_bytes(&self) -> usize {
        self.known.bytes() + self.made.capacity() * size_of::<(u128, Word)>()
    }
}

const FOLD: u64 = 0x9E37_79B9_7F4A_7C15;
const FOLD_2: u64 = 0xD6E8_FEB8_6659_FD93;

/// A hash with a secret seed. Texts that differ give different numbers, but for bad luck of 1 in 2^64 or less.
struct Key(u64, u64);

#[inline(always)]
fn folded(a: u64, b: u64) -> u64 {
    let product = a as u128 * b as u128;
    product as u64 ^ (product >> 64) as u64
}

/// The bytes of `rest`, which is the end of `text` and shorter than 16 bytes. Some bytes can be there twice.
#[inline(always)]
fn last_bytes(text: &[u8], rest: &[u8]) -> u128 {
    if let Some(last) = text.last_chunk::<16>() {
        return u128::from_le_bytes(*last);
    }
    let (first, last) = match (rest.first_chunk::<8>(), rest.last_chunk::<8>()) {
        (Some(first), Some(last)) => (u64::from_le_bytes(*first), u64::from_le_bytes(*last)),
        _ => match (rest.first_chunk::<4>(), rest.last_chunk::<4>()) {
            (Some(first), Some(last)) => (u32::from_le_bytes(*first) as u64, u32::from_le_bytes(*last) as u64),
            _ => (rest[0] as u64, (rest[rest.len() / 2] as u64) << 8 | rest[rest.len() - 1] as u64),
        },
    };
    (last as u128) << 64 | first as u128
}

impl Key {
    /// True if all bytes are ASCII.
    #[inline(always)]
    fn add(&mut self, text: &[u8]) -> bool {
        self.0 ^= text.len() as u64;
        let mut all = 0;
        let mut rest = text;
        while let Some((pair, more)) = rest.split_first_chunk::<16>() {
            all |= self.add_pair(u128::from_le_bytes(*pair));
            rest = more;
        }
        if !rest.is_empty() {
            all |= self.add_pair(last_bytes(text, rest));
        }
        all & 0x8080_8080_8080_8080 == 0
    }

    #[inline(always)]
    fn add_pair(&mut self, pair: u128) -> u64 {
        let (low, high) = (pair as u64, (pair >> 64) as u64);
        self.0 = folded(self.0 ^ low, high ^ FOLD);
        self.1 = folded(self.1 ^ high, low ^ FOLD_2).wrapping_add(self.0);
        low | high
    }

    fn value(&self) -> u128 {
        (self.0 as u128) << 64 | self.1 as u128
    }
}

impl Vm {
    /// `attrs` is a value.
    pub(crate) fn derivation_strict(&mut self, a: Args) -> Word {
        self.make_derivation(a).unwrap_or(ERR)
    }

    fn make_derivation(&mut self, a: Args) -> Result<Word, Failed> {
        let why = "while evaluating the argument passed to builtins.derivationStrict";
        let mut attrs = self.set_from_arg(a, 0, &mut [], why)?;
        let caller = Caller::Builtin(a);
        let Some(name) = self.get(attrs, sym::NAME) else {
            let failed = self.missing_attribute(sym::NAME);
            self.trace("in the attrset passed as argument to builtins.derivationStrict", None);
            return Err(failed);
        };
        let name = self.ready_value(caller, name, &mut [&mut attrs]);
        let name = name.and_then(|name| self.need_plain_string(name));
        let name = self.explain(name, "while evaluating the `name` attribute passed to builtins.derivationStrict");
        let name = name.map_err(|_| {
            self.trace_part(attrs, sym::NAME, Msg::new("while evaluating the derivation attribute 'name'"))
        })?;
        let mut name_key = Key(self.drvs.seed, 0);
        name_key.add(self.text_of(name));
        let place = self.keep(name);
        let is_known = self.is_name_known(name_key.value());
        let content = if is_known { self.content_key(caller, &mut attrs) } else { Ok(None) };
        let name = self.kept(place);
        self.forget(place);
        let content = content?;
        if let Some(made) = content.and_then(|key| self.made_before(key)) {
            self.use_made(made);
            self.tell_made(&self.text_of(name).to_vec(), made);
            return Ok(self.copy_of_result(made));
        }
        let mut draft = self.drafts.spare.pop().unwrap_or_default();
        draft.reset();
        draft.name.extend_from_slice(self.text_of(name));
        let warnings = self.drafts.warnings;
        let held = self.drafts.held.len();
        let read = self.read_attributes(caller, attrs, &mut draft).and_then(|()| self.inputs_of(draft.context));
        let attrs = draft.attrs;
        let is_for_host = read
            .as_ref()
            .is_ok_and(|inputs| self.gives_features_to_host() && (inputs.is_for_host || draft.uses_features()));
        if is_for_host {
            self.drafts.held.truncate(held);
        } else {
            self.say_held();
        }
        let result = read.and_then(|inputs| match is_for_host {
            true => Ok(FOR_HOST),
            false => self.new_derivation(&mut draft, &inputs),
        });
        match result {
            Ok(FOR_HOST) => {
                self.drafts.spare.push(draft);
                return self.host_builtin("derivationStrict", &[attrs]);
            }
            Ok(made) => {
                // A second one must give the warnings about its hash and its options again.
                if warnings == self.drafts.warnings && draft.output_hash.as_ref().is_none_or(|hash| !hash.is_empty()) {
                    self.keep_made(name_key.value(), content, attrs, made);
                }
                self.tell_made(&draft.name, made);
            }
            Err(Failed) => self.trace_always(Msg::new("while evaluating derivation '").bytes(&draft.name).text("'")),
        }
        self.drafts.spare.push(draft);
        result
    }

    fn read_attributes(&mut self, caller: Caller, attrs: Word, draft: &mut Draft) -> Result<(), Failed> {
        let attrs = self.keep(attrs);
        let result = self.read_attributes_of(caller, attrs, draft);
        draft.attrs = self.kept(attrs);
        self.forget(attrs);
        result
    }

    /// `set` is from `Vm::keep`.
    fn read_attributes_of(&mut self, caller: Caller, set: usize, draft: &mut Draft) -> Result<(), Failed> {
        if let Err(NameError(why)) = check_name(&draft.name) {
            let msg = Msg::new("invalid derivation name: ").plain(why.as_bytes());
            return Err(self.failed(Class::Eval, msg.text(". Please pass a different '").shown("name").text("'.")));
        }
        draft.structured = self.flag(caller, set, sym::STRUCTURED_ATTRS, "`__structuredAttrs`")?;
        draft.ignore_nulls = self.flag(caller, set, sym::IGNORE_NULLS, "`__ignoreNulls`")?;
        let attrs = self.kept(set);
        self.offer_attributes(attrs, draft.structured);
        let out = self.syms.intern(b"out");
        draft.outputs.push(out);
        let shape = self.shape_of(attrs);
        let (mut pace, mut asked) = (Pace::default(), 0);
        for k in 0..self.set_size(attrs) {
            if self.is_helper() {
                let size = draft.env.len() + draft.args.len() + draft.json.len();
                self.go_at(&mut pace, 50 + (size - asked), size)?;
                asked = size;
            }
            let (key, cell) = self.nth_by_name(self.kept(set), shape, k);
            if self.read_attribute(caller, set, key, cell, draft).is_err() {
                let msg =
                    Msg::new("while evaluating attribute '").bytes(&self.quoted_name(key)).text("' of derivation '");
                return Err(self.trace_part(self.kept(set), key, msg.bytes(&draft.name).text("'")));
            }
        }
        if draft.structured {
            draft.json.push(b'}');
            if !draft.options.is_empty() {
                draft.options.push(b'}');
            }
            let start = draft.env.len();
            write_entry_start(b"__json", &mut draft.env);
            draft.env.extend_from_slice(&draft.json);
            end_entry(sym::JSON, start + ENTRY_START_OF_JSON, draft);
        }
        draft.context = self.ctxs.union(&draft.contexts);
        Ok(())
    }

    fn offer_attributes(&mut self, attrs: Word, structured: bool) {
        self.offer_slots(attrs, if structured { How::Json } else { How::Text });
    }

    fn flag(&mut self, caller: Caller, set: usize, name: Sym, shown: &str) -> Result<bool, Failed> {
        let Some(cell) = self.get(self.kept(set), name) else { return Ok(false) };
        let cell = self.ready_value(caller, cell, &mut []);
        cell.and_then(|cell| self.need_bool(cell)).inspect_err(|_| {
            let text = format!("while evaluating the {shown} attribute passed to builtins.derivationStrict");
            self.trace(text, None);
        })
    }

    fn read_attribute(
        &mut self,
        caller: Caller,
        set: usize,
        key: Sym,
        mut cell: Word,
        draft: &mut Draft,
    ) -> Result<(), Failed> {
        if key == sym::IGNORE_NULLS {
            return Ok(());
        }
        if draft.ignore_nulls {
            cell = self.ready(caller, cell, &mut [])?;
            if self.forced(cell)? == NULL {
                return Ok(());
            }
        }
        match key {
            sym::CONTENT_ADDRESSED => {
                cell = self.ready_value(caller, cell, &mut [])?;
                draft.content_addressed = self.need_bool(cell)?;
                if draft.content_addressed { self.need_feature("ca-derivations", "") } else { Ok(()) }
            }
            sym::IMPURE => {
                cell = self.ready_value(caller, cell, &mut [])?;
                draft.impure = self.need_bool(cell)?;
                if draft.impure { self.need_feature("impure-derivations", "") } else { Ok(()) }
            }
            sym::ARGS => self.read_args(caller, cell, draft),
            sym::STRUCTURED_ATTRS if draft.structured => Ok(()),
            _ if draft.structured => self.read_structured(caller, set, key, cell, draft),
            sym::JSON => self.read_json_attribute(caller, set, cell, draft),
            _ => self.read_variable(caller, key, cell, draft),
        }
    }

    fn read_args(&mut self, caller: Caller, cell: Word, draft: &mut Draft) -> Result<(), Failed> {
        let cell = self.ready_value(caller, cell, &mut [])?;
        let args = self.need_list(cell)?;
        let count = self.length(args);
        let args = self.keep(args);
        let result = self.read_each_arg(caller, args, count, draft);
        self.forget(args);
        result
    }

    /// `args` is from `Vm::keep`.
    fn read_each_arg(&mut self, caller: Caller, args: usize, count: usize, draft: &mut Draft) -> Result<(), Failed> {
        let mut pace = Pace::default();
        for i in 0..count {
            self.go_at(&mut pace, 50, draft.args.len())?;
            if i > 0 {
                draft.args.push(b',');
            }
            draft.args.push(b'"');
            let start = draft.args.len();
            let line = Line::of_value(caller, "while evaluating an element of the argument list");
            let item = self.heap.item(self.kept(args), i);
            self.coerce_with(item, Coerce::ENV, line, &mut draft.args, &mut draft.contexts)?;
            escape_from(&mut draft.args, start);
            draft.args.push(b'"');
        }
        Ok(())
    }

    fn read_variable(&mut self, caller: Caller, key: Sym, cell: Word, draft: &mut Draft) -> Result<(), Failed> {
        write_entry_start(self.syms.text(key), &mut draft.env);
        let start = draft.env.len();
        self.coerce_with(cell, Coerce::ENV, Line::of_value(caller, ""), &mut draft.env, &mut draft.contexts)?;
        match key {
            sym::BUILDER => write_escaped(&draft.env[start..], &mut draft.builder),
            sym::SYSTEM => draft.system.extend_from_slice(&draft.env[start..]),
            sym::OUTPUT_HASH => draft.output_hash = Some(draft.env[start..].to_vec()),
            sym::OUTPUT_HASH_ALGO => draft.algo = self.find_algo(&draft.env[start..])?,
            sym::OUTPUT_HASH_MODE => draft.method = Some(self.output_method(&draft.env[start..], &draft.name)?),
            sym::OUTPUTS => {
                let names = words(&draft.env[start..]).map(|name| self.syms.intern(name)).collect();
                self.set_outputs(names, &mut draft.outputs)?;
            }
            sym::REQUIRED_SYSTEM_FEATURES => {
                draft.needs_rpc = words(&draft.env[start..]).any(|name| name == BUILDER_RPC);
                draft.submits_outputs = draft.needs_rpc && self.has_feature("dynamic-derivations");
            }
            sym::EXPORT_REFERENCES_GRAPH => draft.graph = Some(draft.env[start..].to_vec()),
            _ => {}
        }
        end_entry(key, start, draft);
        Ok(())
    }

    /// The attribute `__json`, without `__structuredAttrs`.
    fn read_json_attribute(&mut self, caller: Caller, set: usize, cell: Word, draft: &mut Draft) -> Result<(), Failed> {
        write_entry_start(b"__json", &mut draft.env);
        let start = draft.env.len();
        self.coerce_with(cell, Coerce::ENV, Line::of_value(caller, ""), &mut draft.env, &mut draft.contexts)?;
        self.warn_about(
            &draft.name,
            set,
            sym::JSON,
            "setting structured attributes via '__json' is deprecated, and may be disallowed in future versions of Nix. \
             Set '__structuredAttrs = true' instead.",
        );
        let read = self.from_any_json(&draft.env[start..]);
        if read == ERR || !self.is_set(read) {
            let why = match read {
                ERR => std::mem::take(&mut self.error.current.msg),
                _ => {
                    let why = "[json.exception.type_error.302] type must be object, but is ";
                    Msg::default().shown(format!("{why}{}", self.json_type(read)))
                }
            };
            let msg = Msg::new("cannot process ").shown("__json").text(" attribute: ").plain(why.as_bytes());
            return Err(self.failed(Class::Plain, msg));
        }
        draft.options.extend_from_slice(&draft.env[start..]);
        end_entry(sym::JSON, start, draft);
        Ok(())
    }

    fn read_structured(
        &mut self,
        caller: Caller,
        set: usize,
        key: Sym,
        cell: Word,
        draft: &mut Draft,
    ) -> Result<(), Failed> {
        let start = draft.json.len();
        draft.json.push(if draft.json.is_empty() { b'{' } else { b',' });
        let place = self.keep(cell);
        let Draft { json, contexts, json_problem, .. } = draft;
        let written = self.json_attribute(caller, key, cell, json, contexts, json_problem);
        let cell = self.kept(place);
        self.forget(place);
        written?;
        if is_option(self.syms.text(key)) {
            draft.options.push(if draft.options.is_empty() { b'{' } else { b',' });
            draft.options.extend_from_slice(&draft.json[start + 1..]);
        }
        match key {
            sym::BUILDER => {
                let builder = self.need_string(cell)?;
                draft.contexts.add(self.heap.context(builder));
                write_escaped(self.text_of(builder), &mut draft.builder);
            }
            sym::SYSTEM => draft.system = self.need_plain_text(cell)?,
            sym::OUTPUT_HASH => draft.output_hash = Some(self.need_plain_text(cell)?),
            sym::OUTPUT_HASH_ALGO => {
                let name = self.need_plain_text(cell)?;
                draft.algo = self.find_algo(&name)?;
            }
            sym::OUTPUT_HASH_MODE => {
                let name = self.need_plain_text(cell)?;
                draft.method = Some(self.output_method(&name, &draft.name)?);
            }
            sym::OUTPUTS => {
                let list = self.need_list(cell)?;
                self.ask_time(50 * self.length(list))?;
                let names = (0..self.length(list)).map(|i| self.need_symbol(self.heap.item(list, i)));
                let names = names.collect::<Result<_, _>>()?;
                self.set_outputs(names, &mut draft.outputs)?;
            }
            sym::REQUIRED_SYSTEM_FEATURES if self.has_feature("dynamic-derivations") => {
                let list = self.need_list(cell)?;
                self.ask_time(20 * self.length(list))?;
                for i in 0..self.length(list) {
                    let name = self.need_string(self.heap.item(list, i))?;
                    draft.contexts.add(self.heap.context(name));
                    if self.text_of(name) == b"builder-rpc-v0" {
                        draft.submits_outputs = true;
                        break;
                    }
                }
            }
            sym::ALLOWED_REFERENCES
            | sym::ALLOWED_REQUISITES
            | sym::DISALLOWED_REFERENCES
            | sym::DISALLOWED_REQUISITES
            | sym::MAX_SIZE
            | sym::MAX_CLOSURE_SIZE => {
                let shown = self.syms.show(key);
                let msg = Msg::new("'structuredAttrs' disables the effect of the derivation attribute '").shown(&shown);
                let msg = msg.text("'; use 'outputChecks.<output>.").shown(shown).text("' instead");
                self.warn_about(&draft.name, set, key, msg);
            }
            _ => {}
        }
        Ok(())
    }

    /// About an attribute of this derivation. `set` is from `Vm::keep`.
    fn warn_about(&mut self, name: &[u8], set: usize, key: Sym, msg: impl Into<Msg>) {
        if self.may_print() {
            let at = self.attr_place(self.origin_of(self.kept(set)), key);
            let doing = Msg::new("while evaluating derivation '").bytes(name).text("'");
            self.drafts.held.push(Held { doing, msg: msg.into(), at });
        }
    }

    /// Everything that gives a message calls this first, for the order of the messages.
    #[inline]
    pub(crate) fn say_held(&mut self) {
        if !self.drafts.held.is_empty() {
            for Held { doing, msg, at } in std::mem::take(&mut self.drafts.held) {
                self.say_now(Message::WarningWhile(doing.as_bytes(), msg.as_bytes(), at));
            }
        }
    }

    fn output_method(&mut self, mode: &[u8], name: &[u8]) -> Result<Method, Failed> {
        let Some(method) = Method::parse(mode) else {
            let msg = Msg::new("invalid value '").bytes(mode).text("' for 'outputHashMode' attribute");
            return Err(self.failed(Class::Eval, msg));
        };
        if method == Method::Text {
            let name = String::from_utf8_lossy(name);
            let reason = format!("text-hashed derivation '{name}', outputHashMode = \"text\"");
            self.need_feature("dynamic-derivations", &reason)?;
        }
        if method == Method::Git {
            self.need_feature("git-hashing", "")?;
        }
        Ok(method)
    }

    fn set_outputs(&mut self, names: Vec<Sym>, outputs: &mut Vec<Sym>) -> Result<(), Failed> {
        outputs.clear();
        for name in names {
            if outputs.contains(&name) {
                let msg = Msg::new("duplicate derivation output '").bytes(self.syms.text(name)).text("'");
                return Err(self.failed(Class::Eval, msg));
            }
            if name == sym::DRV_PATH {
                return Err(self.failed(Class::Eval, "invalid derivation output name 'drvPath'"));
            }
            outputs.push(name);
        }
        if outputs.is_empty() {
            return Err(self.failed(Class::Eval, "derivation cannot have an empty set of outputs"));
        }
        outputs.sort_unstable_by(|&a, &b| self.syms.text(a).cmp(self.syms.text(b)));
        Ok(())
    }

    /// A printer shows whether two results are the same set.
    fn copy_of_result(&mut self, made: Word) -> Word {
        let (slots, shape) = (self.slots(made).to_vec(), self.shape_of(made));
        self.new_set(shape, 0, |copy| copy.copy_from_slice(&slots))
    }

    /// This thread needs again what another evaluation did: see `early.rs`.
    fn use_made(&mut self, made: Word) {
        if !self.is_sequential() {
            let shape = self.shape_of(made);
            let mut names = self.shapes.names(shape).to_vec();
            names.retain(|&name| name != sym::DRV_PATH);
            names.sort_unstable_by(|&a, &b| self.syms.text(a).cmp(self.syms.text(b)));
            names.into_iter().for_each(|name| _ = self.note_name(name));
        }
        if native::host::is_there()
            && let Some(path) = self.get(made, sym::DRV_PATH)
        {
            let path = self.force(path);
            let drv = self.syms.intern(&self.text_of(path).to_vec());
            self.use_object(drv);
        }
    }

    fn tell_made(&mut self, name: &[u8], made: Word) {
        self.tell(Level::Chatty, |vm| {
            let path = vm.get(made, sym::DRV_PATH).map_or(ERR, |path| vm.force(path));
            [b"instantiated '", name, b"' -> '", vm.text_of(path), b"'"].concat()
        });
    }

    /// Whether a derivation with this name was made before.
    fn is_name_known(&mut self, name: u128) -> bool {
        let (attrs, made) = {
            let _lock = self.drvs.lock();
            let Some(first) = self.drvs.first.get_mut(&name) else { return false };
            std::mem::replace(first, (NONE, NONE))
        };
        if attrs != NONE {
            self.drafts.only_looks = true;
            let key = self.content_key(Caller::Any, &mut { attrs });
            self.drafts.only_looks = false;
            if let Ok(Some(key)) = key {
                self.note_made(key, made);
            }
        }
        true
    }

    fn made_before(&self, content: u128) -> Option<Word> {
        let _lock = self.drvs.lock();
        self.drvs.made.get(&content).copied()
    }

    fn note_made(&mut self, content: u128, made: Word) {
        let _lock = self.drvs.lock();
        self.drvs.made.entry(content).or_insert(made);
    }

    fn keep_made(&mut self, name: u128, content: Option<u128>, attrs: Word, made: Word) {
        if content.is_none() && !self.is_name_known(name) {
            let _lock = self.drvs.lock();
            self.drvs.first.entry(name).or_insert((attrs, made));
        } else if let Some(key) = content.or_else(|| self.content_key(Caller::Any, &mut { attrs }).ok().flatten()) {
            self.note_made(key, made);
        }
    }

    /// The text of a derivation that this evaluation made. It is made again, because almost nobody reads it.
    pub(crate) fn derivation_text(&mut self, drv: Sym) -> Result<Option<Vec<u8>>, Failed> {
        let Some(attrs) = self.drvs.known.get(drv).map(|record| record.attrs).filter(|&attrs| attrs != NONE) else {
            return Ok(None);
        };
        quietly(|| self.make_text_again(attrs)).map(Some)
    }

    fn make_text_again(&mut self, attrs: Word) -> Result<Vec<u8>, Failed> {
        let name = self.get(attrs, sym::NAME).map_or(ERR, |name| self.force(name));
        let mut draft = Draft { name: self.text_of(name).to_vec(), ..Draft::default() };
        let held = self.drafts.held.len();
        let read = self.read_attributes(Caller::Any, attrs, &mut draft);
        self.drafts.held.truncate(held);
        read?;
        let inputs = self.inputs_of(draft.context)?;
        let outputs = self.outputs_of(&draft)?;
        let (mut text, mut other) = (Vec::new(), Vec::new());
        self.write_with(&draft, &inputs, outputs, &mut text, &mut other)?;
        Ok(text)
    }

    fn new_derivation(&mut self, draft: &mut Draft, inputs: &Inputs) -> Result<Word, Failed> {
        self.check_draft(draft)?;
        let outputs = self.outputs_of(draft)?;
        // Nix does not read the options of the other kinds here.
        if matches!(outputs, Outputs::Deferred) {
            self.check_options(draft, inputs)?;
        }
        if let Some(problem) = draft.json_problem.take() {
            return Err(self.failed(Class::Library, problem));
        }
        let made = self.write_derivation(draft, inputs, outputs)?;
        let _lock = self.drvs.lock();
        self.drvs.count += 1;
        Ok(made)
    }

    fn check_draft(&mut self, draft: &Draft) -> Result<(), Failed> {
        for (text, name) in [(&draft.builder, "builder"), (&draft.system, "system")] {
            if text.is_empty() {
                return Err(self.failed(Class::Eval, format!("required attribute '{name}' missing")));
            }
        }
        if draft.name.ends_with(b".drv") && !(draft.method == Some(Method::Text) && self.has_only_out(draft)) {
            let msg = Msg::new("derivation names are allowed to end in '").shown(".drv");
            let msg = msg.text("' only if they produce a single derivation file");
            return Err(self.failed(Class::Eval, msg));
        }
        Ok(())
    }

    fn has_only_out(&self, draft: &Draft) -> bool {
        draft.outputs.len() == 1 && self.syms.text(draft.outputs[0]) == b"out"
    }

    /// What is known about the outputs from the attributes alone.
    fn outputs_of(&mut self, draft: &Draft) -> Result<Outputs, Failed> {
        if let Some(hash) = &draft.output_hash {
            if !self.has_only_out(draft) {
                return Err(self.failed(Class::Eval, "multiple outputs are not supported in fixed-output derivations"));
            }
            let digest = self.parse_hash_or_empty(hash, draft.algo)?;
            let method = draft.method.unwrap_or(Method::Flat);
            let path = spath::fixed_path(&self.options.store_dir, method, &digest, &draft.name, &[]);
            let path = path.map_err(|error| self.fail_name(error))?;
            let algo = format!("{}{}", method.prefix(), digest.algo.name());
            return Ok(Outputs::Fixed { path, algo, hash: digest.base16() });
        }
        if draft.content_addressed || draft.impure {
            if draft.content_addressed && draft.impure {
                return Err(self.failed(Class::Eval, "derivation cannot be both content-addressed and impure"));
            }
            let method = draft.method.unwrap_or(Method::Nar);
            let algo = format!("{}{}", method.prefix(), draft.algo.unwrap_or(Algo::Sha256).name());
            return Ok(Outputs::Floating { algo, hash: if draft.impure { "impure" } else { "" } });
        }
        Ok(Outputs::Deferred)
    }

    #[cold]
    pub(crate) fn fail_name(&mut self, NameError(why): NameError) -> Failed {
        self.failed(Class::Plain, why)
    }

    /// The set that `derivationStrict` returns.
    fn result_set(&mut self, drv: Sym, outputs: &[(Sym, Word)]) -> Word {
        let whole = self.ctxs.one(Elem { item: drv, tag: tag::WHOLE });
        let mut entries = Vec::with_capacity(outputs.len() + 1);
        let path = self.heap.slice(&self.syms, sym_word(drv), 0..self.syms.text(drv).len(), whole);
        entries.push((sym::DRV_PATH, path));
        outputs.iter().for_each(|output| _ = self.note_name(output.0));
        entries.extend_from_slice(outputs);
        self.set_of(&mut entries, 0)
    }

    /// The string of an output. `path` is empty if nobody knows it.
    fn output_string(&mut self, drv: Sym, name: Sym, path: &[u8]) -> Word {
        let context = self.ctxs.one(Elem { item: drv, tag: tag::OUTPUT | name << 2 });
        if path.is_empty() {
            let placeholder = self.downstream_placeholder(drv, name);
            return self.heap.string(&placeholder, context);
        }
        self.heap.string(path, context)
    }

    /// The set for an `import` of the file of a derivation. The caller gives it to `imported-drv-to-derivation.nix`.
    pub(crate) fn imported_drv(&mut self, drv: Sym) -> Result<Word, Failed> {
        let Record { outputs, made, .. } = self.record_of(drv)?.clone();
        let name = match made {
            Made::Before | Made::WithOtherName => {
                let text = self.read_drv_file(drv)?;
                read::Read::new(&text).map(|read| read.name).unwrap_or_default()
            }
            Made::WithoutName => Vec::new(),
            Made::Here => {
                let name = spath::name_part(&self.options.store_dir, self.syms.text(drv));
                name.strip_suffix(b".drv").unwrap_or(name).to_vec()
            }
        };
        let whole = self.ctxs.one(Elem { item: drv, tag: tag::WHOLE });
        let path = self.heap.slice(&self.syms, sym_word(drv), 0..self.syms.text(drv).len(), whole);
        let names = self.heap.list_of(outputs.len(), |_, i| sym_word(outputs[i].0));
        let name = self.heap.string(&name, 0);
        let mut entries = vec![(sym::DRV_PATH, path), (sym::NAME, name), (sym::OUTPUTS, names)];
        outputs.iter().for_each(|output| _ = self.note_name(output.0));
        entries.extend_from_slice(&outputs);
        Ok(self.set_of(&mut entries, 0))
    }

    /// The text that stands for an output while its path is not known. `DownstreamPlaceholder` in libstore.
    pub fn downstream_placeholder(&self, drv: Sym, output: Sym) -> Vec<u8> {
        let (dir, drv) = (&self.options.store_dir[..], self.syms.text(drv));
        let name = spath::name_part(dir, drv);
        let name = spath::output_name(name.strip_suffix(b".drv").unwrap_or(name), self.syms.text(output));
        let seed = [b"nix-upstream-output:", spath::hash_part(dir, drv), b":", &name].concat();
        spath::placeholder_of(&native::sha256::sha256(&seed))
    }
}

/// `,("` and `","` around `__json`
const ENTRY_START_OF_JSON: usize = 12;

fn write_entry_start(name: &[u8], env: &mut Vec<u8>) {
    append(b",(\"", env);
    write_escaped(name, env);
    append(b"\",\"", env);
}

/// Ends the entry whose text starts at `start`.
#[inline(always)]
fn end_entry(name: Sym, start: usize, draft: &mut Draft) {
    escape_from(&mut draft.env, start);
    append(b"\")", &mut draft.env);
    draft.entries.push((name, draft.env.len() as u32));
}

/// `tokenizeString` of Nix
fn words(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split(|c| b" \t\n\r".contains(c)).filter(|word| !word.is_empty())
}

#[cfg(test)]
mod tests {
    use crate::testing::{eval, eval_with};
    use crate::vm::Options;

    #[test]
    fn attributes_are_lazy_and_checked() {
        let eval = |attrs: &str| eval(&format!("(derivation {{ {attrs} }}).name"));
        assert_eq!(eval("name = \"a\"; builder = throw \"b\"; system = \"s\";"), "\"a\"");
        let path = |attrs: &str| crate::testing::eval(&format!("(derivation {{ {attrs} }}).drvPath"));
        assert_eq!(path("name = \"a\"; builder = throw \"b\"; system = \"s\";"), "error: b");
        assert_eq!(path("builder = 1;"), "error: attribute 'name' missing");
        assert_eq!(
            path("name = \"a\"; builder = \"b\"; system = \"s\";"),
            "\"/nix/store/pn5w9v350w6b152fg17i8iinyi3g0di4-a.drv\""
        );
    }

    #[test]
    fn equal_drafts_have_one_result() {
        let make =
            "let make = args: derivationStrict { name = \"a\"; builder = \"b\"; system = \"s\"; inherit args; }; in ";
        assert_eq!(eval(&format!("{make} make [ \"a b\" ] == make [ \"a b\" ]")), "true");
        assert_eq!(eval(&format!("{make} make [ \"a b\" ] == make [ \"a\" \"b\" ]")), "false");
    }

    #[test]
    fn a_name_that_comes_again() {
        let eval = |use_it: &str| {
            let first = "x = derivationStrict { name = \"x\"; builder = \"b\"; system = \"s\"; }";
            let make =
                "make = args: (derivationStrict ({ name = \"x\"; builder = \"b\"; system = \"s\"; } // args)).drvPath";
            eval(&format!("let {first}; {make}; in builtins.seq x.drvPath ({use_it})"))
        };
        for (a, b, is_equal) in [
            ("a = 1;", "a = \"1\";", true),
            ("a = [ \"a\" \"b\" ];", "a = \"a b\";", true),
            ("a = [ [ 1 ] 2 ];", "a = [ 1 [ 2 ] ];", true),
            ("a = x.out;", "a = builtins.unsafeDiscardStringContext x.out;", false),
            ("a = \"1\";", "b = \"1\";", false),
            ("a = null; __ignoreNulls = true;", "__ignoreNulls = true;", true),
            ("a = 1; __structuredAttrs = true;", "a = \"1\"; __structuredAttrs = true;", false),
            ("a = { b = 1; }; __structuredAttrs = true;", "a = { c = 1; }; __structuredAttrs = true;", false),
        ] {
            let same = eval(&format!("make {{ {a} }} == make {{ {a} }} && make {{ {b} }} == make {{ {b} }}"));
            assert_eq!(same, "true", "{a} {b}");
            assert_eq!(eval(&format!("make {{ {a} }} == make {{ {b} }}")), is_equal.to_string(), "{a} {b}");
        }
        assert_eq!(eval("make { a = throw \"in a\"; b = throw \"in b\"; }"), "error: in a");
        assert_eq!(
            eval("make { outputs = [ \"out\" \"out\" ]; z = throw \"later\"; }"),
            "error: duplicate derivation output 'out'"
        );
    }

    #[test]
    fn made_derivations_can_be_read() {
        let writing = || Options { read_only: false, ..Options::default() };
        let of = |use_it: &str| {
            format!("let d = derivation {{ name = \"x\"; builder = \"b\"; system = \"s\"; }}; in {use_it}")
        };
        let text = r#"Derive([("out","/nix/store/gwwjwi08fyrbrz2d8zkfvy65nzzq2czp-x","","")],[],[],"s","b",[],[("builder","b"),("name","x"),("out","/nix/store/gwwjwi08fyrbrz2d8zkfvy65nzzq2czp-x"),("system","s")])"#;
        let read = of("builtins.readFile d.drvPath");
        assert_eq!(eval_with(writing(), &read), format!("{text:?}"));
        let imported = of("let i = import d.drvPath; in i.outPath == d.outPath && i.drvPath == d.drvPath");
        assert_eq!(eval_with(writing(), &imported), "true");
        assert_eq!(
            eval_with(writing(), &of("(import d.drvPath).name + builtins.substring 0 6 (builtins.readFile d.drvPath)")),
            "\"xDerive\""
        );
        let pure = || Options { pure: true, ..writing() };
        assert_eq!(eval_with(pure(), &imported), "true");
        assert!(eval_with(pure(), &read).contains("-x.drv' is forbidden in pure evaluation mode"));
    }
}
