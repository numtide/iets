//! Values of this evaluator, as the host gets them.

use native::host::layout::{Attr, Attribute, Formal, Function, HOST, LONG_LIST, Ref, Text, Value, found, kind};

use super::{Sym, Vm, number_of_place};
use crate::builtins::host::is_of_host;
use crate::ctx::{Elem, tag};
use crate::exact::doc_comments;
use crate::internal;
use crate::pos::Pos;
use crate::sym;
use crate::word::*;

/// The order of the names decides which error Nix shows first. Nobody reads the order of a larger set.
const MOST_IN_ORDER: u32 = 2000;
/// Nix asks a derivation for some of its attributes and goes through no more than these. The places of them are in many files.
const MOST_OF_DERIVATION: u32 = 8;

/// What the last answer points to.
#[derive(Default)]
pub(super) struct Answers {
    texts: Vec<Vec<u8>>,
    contexts: Vec<Text>,
    items: Vec<Ref>,
    attrs: Vec<Attr>,
    formals: Vec<Formal>,
    function: Option<Function>,
    /// Counts for the tests.
    pub late_sets: u64,
    pub attributes: u64,
}

fn name_number(name: Option<Sym>) -> u32 {
    name.map_or(0, |name| name + 1)
}

impl Vm {
    /// The number of a cell or of a value.
    pub(super) fn ref_of(&self, word: Word) -> Ref {
        let known = self.host.numbers.get(&word).copied();
        match known.or_else(|| self.host_function(word)).or_else(|| self.waiting_host_value(word)) {
            Some(id) => Ref { id, side: HOST, zero: 0 },
            None => self.host.own.number(word),
        }
    }

    /// `may_be_late`: a set can come without its attributes. See `EC_LATE_SETS`.
    pub(super) fn view(&mut self, value: Word, may_be_late: bool) -> Value {
        self.host.own.tidy();
        let place = self.host.own.place();
        let mut out = Value { own: self.ref_of(value), ..Value::default() };
        if out.own.side == HOST {
            return out;
        }
        if let Some(number) = self.heap.as_int(value) {
            (out.kind, out.number) = (kind::INT, number);
        } else if let Some(real) = self.heap.as_float(value) {
            (out.kind, out.real) = (kind::FLOAT, real);
        } else if self.heap.is_string(value) {
            self.view_string(value, &mut out);
        } else if let Some(path) = self.heap.as_path(value) {
            let inner = internal::inner_path(path);
            (out.kind, out.tree) = (kind::PATH, inner.is_some() as u32);
            out.text = Text::new(inner.unwrap_or(path));
        } else if self.heap.is_list(value) {
            let count = self.length(value);
            let items = (0..count).map(|i| self.ref_of(self.heap.item(value, i))).collect();
            self.host.answers.items = items;
            (out.kind, out.count, out.items) = (kind::LIST, count, self.host.answers.items.as_ptr());
        } else if self.is_set(value) {
            self.view_set(value, may_be_late && self.options.late_sets, &mut out);
        } else if matches!(value, TRUE | FALSE) {
            (out.kind, out.number) = (kind::BOOL, (value == TRUE) as i64);
        } else if value == NULL {
            out.kind = kind::NULL;
        } else {
            self.view_function(value, &mut out);
        }
        // See `ec_value.self`.
        let is_long = out.kind == kind::LIST && out.count >= LONG_LIST;
        if !is_long && !matches!(out.kind, kind::SET | kind::FUNCTION | kind::BUILTIN) {
            self.host.own.forget_after(place, value);
        }
        out
    }

    fn view_string(&mut self, value: Word, out: &mut Value) {
        (out.kind, out.text) = (kind::STRING, Text::new(self.text_of(value)));
        let context = self.heap.context(value);
        if context != 0 {
            let texts = self.context_texts(context);
            let answers = &mut self.host.answers;
            answers.texts = texts;
            answers.contexts = answers.texts.iter().map(|text| Text::new(text)).collect();
            (out.count, out.contexts) = (answers.contexts.len(), answers.contexts.as_ptr());
        }
    }

    /// One attribute of a value.
    pub(super) fn attribute(&mut self, value: Word, name: Text) -> Attribute {
        self.host.answers.attributes += 1;
        if !self.is_set(value) {
            return Attribute { found: found::NO_SET, ..Attribute::default() };
        }
        // SAFETY: an argument stays until the end of the question.
        let name = self.syms.find(unsafe { name.bytes() });
        let Some((name, cell)) = name.and_then(|name| Some((name, self.get(value, name)?))) else {
            return Attribute { found: found::ABSENT, ..Attribute::default() };
        };
        let pos = number_of_place(self.attr_place(self.origin_of(value), name));
        Attribute { found: found::FOUND, zero: 0, value: self.ref_of(cell), pos }
    }

    fn view_set(&mut self, set: Word, may_be_late: bool, out: &mut Value) {
        let (shape, origin, count) = (self.shape_of(set), self.origin_of(set), self.set_size(set));
        let is_derivation = self.shapes.find(shape, sym::DRV_PATH).is_some();
        if may_be_late && count > if is_derivation { MOST_OF_DERIVATION } else { MOST_IN_ORDER } {
            self.host.answers.late_sets += 1;
            (out.kind, out.count) = (kind::SET, count as usize);
            out.pos = number_of_place(self.set_place(origin, shape));
            return;
        }
        // Nix does not go through the names of a derivation, and with several threads they need a search in many files.
        let is_read = self.knows_order() || !is_derivation;
        let order = if count <= MOST_IN_ORDER && is_read { self.likely_slot_order(shape) } else { Vec::new() };
        let mut attrs = std::mem::take(&mut self.host.answers.attrs);
        attrs.clear();
        for k in 0..count {
            let (name, cell) = match order.get(k as usize) {
                Some(&slot) => (self.shapes.names(shape)[slot as usize], self.slot(set, slot)),
                None => self.nth_by_name(set, shape, k),
            };
            let pos = number_of_place(self.attr_place(origin, name));
            attrs.push(Attr { name: name + 1, zero: 0, pos, value: self.ref_of(cell) });
        }
        self.host.answers.attrs = attrs;
        (out.kind, out.count, out.attrs) = (kind::SET, count as usize, self.host.answers.attrs.as_ptr());
        if set == EMPTY_SET {
            out.attrs = std::ptr::null();
        }
        out.pos = number_of_place(self.set_place(origin, shape));
    }

    fn view_function(&mut self, value: Word, out: &mut Value) {
        let (inner, held) = self.innermost(value);
        let Some((body, _)) = self.heap.lambda(inner) else { return self.view_builtin(value, out) };
        let pos = self.argument_pos(body, held);
        let argument = pos.and_then(|pos| {
            let name = crate::print_xml::argument_name(self.files.text(pos.file), pos.byte as usize)?;
            Some(self.syms.intern(name))
        });
        let form = self.code.body(body).form;
        let form = (form != NONE).then(|| self.code.form(form));
        let mut formals = Vec::new();
        if let Some(form) = &form {
            let mut names: Vec<(Sym, u32)> = form.names.iter().copied().zip(form.defaults.iter().copied()).collect();
            names.sort_by(|a, b| self.syms.text(a.0).cmp(self.syms.text(b.0)));
            for (name, default) in names {
                let pos = number_of_place(self.formal_pos(body, name));
                formals.push(Formal { name: name + 1, has_default: (default != NONE) as u32, pos });
            }
        }
        let name = self.function_name(body);
        let [doc_begin, doc_end] = pos.map_or([0; 2], |pos| self.doc_of_function(pos));
        let answers = &mut self.host.answers;
        answers.formals = formals;
        let function = answers.function.insert(Function {
            code: 1 << 32 | (body as u64) << 8 | held as u64,
            name: name_number(name),
            argument: name_number(argument),
            has_formals: form.is_some() as u32,
            has_ellipsis: form.is_some_and(|form| form.ellipsis) as u32,
            formal_count: answers.formals.len(),
            formals: answers.formals.as_ptr(),
            doc_begin,
            doc_end,
        });
        (out.kind, out.pos, out.function) = (kind::FUNCTION, number_of_place(pos), function);
    }

    /// The start and the end of the comment that `:doc` shows.
    fn doc_of_function(&mut self, Pos { file, byte }: Pos) -> [u64; 2] {
        if !self.host.docs.contains_key(&file) {
            let (text, dialect) = (self.files.text(file), self.dialect());
            if !text[..byte as usize].windows(3).any(|bytes| bytes == b"/**") {
                return [0; 2];
            }
            self.host.docs.insert(file, doc_comments(text, dialect));
        }
        let place = |byte| number_of_place(Some(Pos { file, byte }));
        self.host.docs[&file].get(&byte).map_or([0; 2], |&(from, to)| [place(from), place(to)])
    }

    /// A builtin, perhaps with some arguments.
    fn view_builtin(&mut self, value: Word, out: &mut Value) {
        let (name, arguments) = self.builtin_and_arguments(value);
        let items = arguments.into_iter().map(|argument| self.ref_of(argument)).collect();
        let answers = &mut self.host.answers;
        answers.texts = vec![name];
        answers.items = items;
        (out.kind, out.text) = (kind::BUILTIN, Text::new(&answers.texts[0]));
        (out.count, out.items) = (answers.items.len(), answers.items.as_ptr());
    }

    /// The name of a builtin as in `builtins`, and the arguments that it has.
    pub(super) fn builtin_and_arguments(&self, value: Word) -> (Vec<u8>, Vec<Word>) {
        let (mut arguments, mut f) = (Vec::new(), value);
        while let Some((inner, held)) = self.heap.as_partial(f) {
            arguments.splice(0..0, held.iter().copied());
            f = inner;
        }
        if is_of_host(f) {
            let name = self.syms.text(word_sym(arguments.remove(0))).to_vec();
            return (name, arguments);
        }
        if let Some(name) = self.any_function_of_host(value).and_then(|function| function.name) {
            return (self.syms.text(name).to_vec(), Vec::new());
        }
        (self.builtin_name(f).as_bytes().to_vec(), arguments)
    }

    pub(super) fn context_texts(&mut self, context: CtxId) -> Vec<Vec<u8>> {
        let elems = self.ctxs.elems(context).to_vec();
        elems.iter().for_each(|elem| self.expect_used(elem.item));
        elems.into_iter().map(|elem| self.encoded_elem(elem)).collect()
    }

    /// See `encoded_elem`.
    pub(super) fn context_elem(&mut self, text: &[u8]) -> Elem {
        let (path, tag) = match text {
            [b'=', path @ ..] => (path, tag::WHOLE),
            [b'!', rest @ ..] => {
                let end = rest.iter().position(|&c| c == b'!').unwrap_or(0);
                (&rest[end + 1..], tag::OUTPUT | self.syms.intern(&rest[..end]) << 2)
            }
            _ => (text, tag::PATH),
        };
        let item = match path {
            // A derivation that is itself an output. See `is_nested`.
            [b'!', ..] => self.syms.intern(path),
            _ => self.syms.intern(&[&self.options.store_dir[..], b"/", path].concat()),
        };
        Elem { item, tag }
    }
}
