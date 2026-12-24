//! The evaluator as a library: it answers the questions of `crates/embed/eval_core.h`. See `native/desk.c`.
//!
//! The host and the main thread of the evaluator never run at the same time. So `quick` can use the evaluator of the main
//! thread on a thread of the host, for a question that evaluates nothing.

use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use native::host::{self, Attr, CORE, Failure, Formal, Function, Functions, HOST, Question, Ref, Text, Trace, Value};

use crate::ctx::{Elem, tag};
use crate::error::{Class, Failed};
use crate::par::{self, Settings};
use crate::pos::Pos;
use crate::team::Par;
use crate::vm::{Options, Vm};
use crate::word::*;

const FILE: u32 = 0;
const FORCE: u32 = 1;
const CALL: u32 = 2;
const FORGET: u32 = 3;

mod kind {
    pub const NULL: u32 = 1;
    pub const BOOL: u32 = 2;
    pub const INT: u32 = 3;
    pub const FLOAT: u32 = 4;
    pub const STRING: u32 = 5;
    pub const PATH: u32 = 6;
    pub const LIST: u32 = 7;
    pub const SET: u32 = 8;
    pub const FUNCTION: u32 = 9;
    pub const BUILTIN: u32 = 10;
}

const NOT_MINE: u64 = !0;

static MAIN: AtomicPtr<Vm> = AtomicPtr::new(std::ptr::null_mut());
pub static REFUSED: AtomicU64 = AtomicU64::new(0);

/// What the last answer points to, and the errors, which stay.
#[derive(Default)]
struct Answers {
    text: Vec<u8>,
    texts: Vec<Vec<u8>>,
    contexts: Vec<Text>,
    items: Vec<Ref>,
    attrs: Vec<Attr>,
    formals: Vec<Formal>,
    function: Option<Function>,
    errors: Vec<Failure>,
}

static mut ANSWERS: Option<Answers> = None;

#[allow(static_mut_refs)]
fn answers() -> &'static mut Answers {
    unsafe { ANSWERS.get_or_insert_default() }
}

fn main_vm() -> &'static mut Vm {
    unsafe { MAIN.load(Ordering::Acquire).as_mut() }.expect("the evaluator runs")
}

fn id_of(word: Word) -> u64 {
    1 << 32 | word as u64
}

pub(crate) fn pos_number(pos: Option<Pos>) -> u64 {
    pos.map_or(0, |pos| match pos.file {
        crate::origin::HOST_FILE => 1 << 63 | pos.byte as u64,
        file => (file as u64 + 1) << 32 | pos.byte as u64,
    })
}

/// Answers all questions of the host.
pub fn serve(options: Options, constants: Vec<(String, u64)>, start: impl FnOnce(std::io::Result<()>)) {
    unsafe { ANSWERS = Some(Answers::default()) };
    crate::builtins::CONSTANTS.with_borrow_mut(|known| *known = constants);
    let mut vm = match Vm::new(options) {
        Ok(vm) => Box::new(vm),
        Err(error) => return start(Err(error)),
    };
    MAIN.store(&mut *vm, Ordering::Release);
    vm.heap.watch_limit();
    let functions = Functions { serve: answer, quick, look, name, error, source, count };
    host::offer(&functions);
    start(Ok(()));
    host::serve(&functions);
    MAIN.store(std::ptr::null_mut(), Ordering::Release);
    drop(vm);
    host::last_answer();
}

extern "C" fn answer(question: &Question) -> u64 {
    main_vm().answer_first(question)
}

extern "C" fn quick(question: &Question, failure: &mut u64) -> i32 {
    let vm = main_vm();
    if question.what != FORCE || !vm.heap.has_room() {
        return 0;
    }
    let Some(value) = vm.heap.done(question.id as Word) else { return 0 };
    unsafe { *question.out = vm.view(value) };
    *failure = 0;
    1
}

extern "C" fn look(value: u64) -> i32 {
    let vm = main_vm();
    if vm.heap.done(value as Word).is_some() { 1 } else { 0 }
}

extern "C" fn name(name: u32) -> Text {
    Text::new(main_vm().syms.text(name - 1))
}

extern "C" fn error(number: u64, out: &mut Failure) {
    *out = answers().errors[number as usize - 2];
}

extern "C" fn source(file: u32, path: &mut Text, size: &mut usize) {
    let vm = main_vm();
    *path = Text::new(vm.files.file(file - 1).shown);
    *size = vm.files.text(file - 1).len();
}

extern "C" fn count(what: u32) -> u64 {
    let vm = main_vm();
    match what {
        0 => vm.heap.bytes() as u64,
        _ => vm.files.len() as u64,
    }
}

impl Vm {
    fn answer_first(&mut self, question: &Question) -> u64 {
        if question.what == FORGET {
            self.forget_files();
            return 0;
        }
        let mut result = self.answer(question);
        // A question from inside a function of the host is a part of the first one.
        if self.is_asked_again() {
            return self.finished(question, result);
        }
        result = self.finish_checks().and(result);
        let is_stopped = self.error.current.class == Class::Stopped && host::was_stopped();
        if result.is_err() && par::is_on() {
            // The second pass finds the error of Nix.
            let settings = self.options.threads;
            let is_good = self.go_alone();
            self.end_if_spent();
            if is_good && !is_stopped {
                result = crate::builtins::messages::quietly(|| self.answer(question));
            }
            if is_stopped {
                self.failed(Class::Interrupted, "interrupted by the user");
            }
            self.end_if_spent();
            let number = self.finished(question, result);
            self.go_together(settings);
            return number;
        }
        self.end_if_spent();
        self.finished(question, result)
    }

    fn is_asked_again(&self) -> bool {
        self.host_calls > 0
    }

    fn finished(&mut self, question: &Question, result: Result<Word, Failed>) -> u64 {
        match result {
            Ok(value) => {
                unsafe { *question.out = self.view(value) };
                0
            }
            Err(Failed) => self.keep_failure(),
        }
    }

    fn end_if_spent(&mut self) {
        let why = if self.has_wrong_code() {
            "wrong code"
        } else if self.has_late_error() {
            "late error"
        } else if self.needs_order() {
            "order"
        } else {
            return;
        };
        host::end_careful(why);
    }

    fn keep_failure(&mut self) -> u64 {
        let lines = self.failure_lines(self.show_all_traces);
        let mut lines = lines.into_iter();
        let (text, pos, _) = lines.next().expect("the error");
        let keep = |text: Vec<u8>| Text::new(Vec::leak(text));
        let traces: Vec<Trace> = lines
            .rev()
            .filter(|line| !line.0.is_empty())
            .map(|(text, pos, always)| Trace { text: keep(text), pos: pos_number(pos), always: always as u32, zero: 0 })
            .collect();
        let error = &self.error.current;
        let origin = if matches!(error.class, Class::Host | Class::HostCaught) {
            std::str::from_utf8(error.msg.as_bytes()).ok().and_then(|text| text.parse().ok()).unwrap_or(0)
        } else {
            0
        };
        let class = match error.class {
            Class::Throw | Class::HostCaught => 4,
            Class::Assert => 3,
            Class::Abort => 5,
            Class::Type => 6,
            Class::Eval => 2,
            Class::Undefined => 7,
            Class::MissingArg => 8,
            Class::Overflow => 2,
            Class::Recursion if error.msg.as_bytes() == crate::error::TOO_MANY_CALLS.as_bytes() => 10,
            Class::Recursion => 9,
            Class::Syntax => 14,
            Class::Forbidden => 15,
            Class::Interrupted => 17,
            Class::Usage => 18,
            _ => 0,
        };
        let similar: Vec<Text> = error.similar.iter().map(|name| keep(name.clone())).collect();
        let distances: Vec<i32> = (0..similar.len() as i32).collect();
        let (traces, similar, distances) = (traces.leak(), similar.leak(), distances.leak());
        let failure = Failure {
            class,
            status: 1,
            is_from_expression: matches!(error.class, Class::Throw) as u32,
            zero: 0,
            origin,
            text: keep(text),
            pos: pos_number(pos),
            trace_count: traces.len(),
            traces: traces.as_ptr(),
            suggestion_count: similar.len(),
            suggestions: similar.as_ptr(),
            distances: distances.as_ptr(),
        };
        answers().errors.push(failure);
        answers().errors.len() as u64 + 1
    }

    /// The end of the second pass: from now on, helpers can run again.
    fn go_together(&mut self, settings: Settings) {
        self.par = Par::new(settings);
        if par::is_on() {
            self.heap.share_rest();
        }
        self.error = crate::error::Errors::new();
    }

    fn answer(&mut self, question: &Question) -> Result<Word, Failed> {
        let cell = match question.what {
            FILE => {
                let path = unsafe { question.path.bytes() };
                if question.text.is_null() {
                    self.main_file(path)?
                } else {
                    let text = unsafe { (*question.text).bytes() };
                    match self.eval_named(path, text, b"/") {
                        ERR => return Err(Failed),
                        cell => cell,
                    }
                }
            }
            FORCE => question.id as Word,
            CALL => {
                let argument = self.word_of(unsafe { *question.argument });
                return self.called(question.id as Word, &[argument]);
            }
            _ => return Err(self.failed(Class::Usage, "no such question")),
        };
        self.forced(cell)
    }

    fn host_function(&self, word: Word) -> Option<u64> {
        let (function, args) = self.heap.as_partial(word)?;
        match args {
            &[number] if function == self.host_words.0 => self.heap.as_int(number).map(|number| number as u64),
            _ => None,
        }
    }

    pub(crate) fn host_formals_of(&self, word: Word) -> Option<Vec<(Sym, bool)>> {
        self.host_formals.get(&self.host_function(word)?).cloned()
    }

    fn ref_of(&self, word: Word) -> Ref {
        if let Some(id) = self.host_function(word) {
            return Ref { id, side: HOST, zero: 0 };
        }
        Ref { id: id_of(word), side: CORE, zero: 0 }
    }

    /// The value for a number of the host. It asks for it when somebody needs it.
    pub(crate) fn word_of(&mut self, from: Ref) -> Word {
        if from.side == CORE {
            return from.id as Word;
        }
        if let Some(&word) = self.host_values.get(&from.id) {
            return word;
        }
        let number = self.heap.int(from.id as i64);
        let word = self.heap.app(self.host_words.1, &[number]);
        self.host_values.insert(from.id, word);
        word
    }

    fn view(&mut self, value: Word) -> Value {
        let mut out = Value {
            kind: 0,
            tree: 0,
            own: self.ref_of(value),
            pos: 0,
            number: 0,
            real: 0.0,
            text: Text::default(),
            count: 0,
            contexts: std::ptr::null(),
            items: std::ptr::null(),
            attrs: std::ptr::null(),
            function: std::ptr::null(),
        };
        let last = answers();
        if let Some(number) = self.heap.as_int(value) {
            (out.kind, out.number) = (kind::INT, number);
        } else if let Some(real) = self.heap.as_float(value) {
            (out.kind, out.real) = (kind::FLOAT, real);
        } else if self.heap.is_string(value) {
            let context = self.heap.context(value);
            (out.kind, out.text) = (kind::STRING, Text::new(self.text_of(value)));
            if context != 0 {
                let elems: Vec<Elem> = self.ctxs.elems(context).to_vec();
                last.texts = elems.iter().map(|elem| self.context_text(*elem)).collect();
                last.contexts = last.texts.iter().map(|text| Text::new(text)).collect();
                (out.count, out.contexts) = (last.contexts.len(), last.contexts.as_ptr());
            }
        } else if let Some(path) = self.heap.as_path(value) {
            (out.kind, out.text) = (kind::PATH, Text::new(path));
        } else if self.heap.is_list(value) {
            let count = self.length(value);
            last.items.clear();
            last.items.extend((0..count).map(|i| self.ref_of(self.heap.item(value, i))));
            (out.kind, out.count, out.items) = (kind::LIST, count, last.items.as_ptr());
        } else if self.is_set(value) {
            let (shape, origin, count) = (self.shape_of(value), self.origin_of(value), self.set_size(value));
            last.attrs.clear();
            static MOST: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| std::env::var("EC_ORDER").ok().and_then(|n| n.parse().ok()).unwrap_or(100));
                let order = if count <= *MOST && self.knows_order() { self.slot_order(shape) } else { Vec::new() };
            for k in 0..count {
                let (name, cell) = match order.get(k as usize) {
                    Some(&slot) => (self.shapes.names(shape)[slot as usize], self.slot(value, slot)),
                    None => self.nth_by_name(value, shape, k),
                };
                let pos = if self.gives_places { pos_number(self.attr_place(origin, name)) } else { 0 };
                last.attrs.push(Attr { name: name + 1, zero: 0, pos, value: self.ref_of(cell) });
            }
            (out.kind, out.count, out.attrs) = (kind::SET, count as usize, last.attrs.as_ptr());
            out.pos = pos_number(self.set_place(origin, shape));
        } else if matches!(value, TRUE | FALSE) {
            (out.kind, out.number) = (kind::BOOL, (value == TRUE) as i64);
        } else if value == NULL {
            out.kind = kind::NULL;
        } else {
            self.view_function(value, &mut out);
        }
        out
    }

    fn view_function(&mut self, value: Word, out: &mut Value) {
        let last = answers();
        let (inner, held) = self.innermost(value);
        let Some((body, _)) = self.heap.lambda(inner) else {
            let mut items = Vec::new();
            let mut f = value;
            while let Some((inner, args)) = self.heap.as_partial(f) {
                items.splice(0..0, args.iter().copied());
                f = inner;
            }
            last.items = items.into_iter().map(|item| self.ref_of(item)).collect();
            let name = crate::builtins::BUILTINS[(f - FIRST_BUILTIN) as usize].name;
            out.kind = kind::BUILTIN;
            out.text = Text::new(name.strip_prefix("__").unwrap_or(name).as_bytes());
            (out.count, out.items) = (last.items.len(), last.items.as_ptr());
            return;
        };
        let pos = self.argument_pos(body, held);
        let argument = pos.and_then(|pos| {
            crate::print_xml::argument_name(self.files.text(pos.file), pos.byte as usize).map(<[u8]>::to_vec)
        });
        let argument = argument.map_or(0, |name| self.syms.intern(&name) + 1);
        let form = self.code.body(body).form;
        let form = (form != NONE).then(|| self.code.forms[form as usize].clone());
        last.formals.clear();
        if let Some(form) = &form {
            let mut names: Vec<(Sym, u32)> = form.names.iter().copied().zip(form.defaults.iter().copied()).collect();
            names.sort_by(|a, b| self.syms.text(a.0).cmp(self.syms.text(b.0)));
            last.formals.extend(names.iter().map(|&(name, default)| Formal {
                name: name + 1,
                has_default: (default != NONE) as u32,
                pos: 0,
            }));
        }
        let function = last.function.insert(Function {
            code: 1 << 32 | (body as u64) << 8 | held as u64,
            name: self.code.name_of(body).map_or(0, |name| name + 1),
            argument,
            has_formals: form.is_some() as u32,
            has_ellipsis: form.is_some_and(|form| form.ellipsis) as u32,
            formal_count: last.formals.len(),
            formals: last.formals.as_ptr(),
            doc: [0; 2],
        });
        (out.kind, out.pos, out.function) = (kind::FUNCTION, pos_number(pos), function);
    }

    /// `NixStringContextElem::to_string`
    fn context_text(&self, elem: Elem) -> Vec<u8> {
        let path = self.syms.text(elem.item);
        let path = &path[self.options.store_dir.len() + 1..];
        match elem.tag & 3 {
            tag::PATH => path.to_vec(),
            tag::WHOLE => [b"=", path].concat(),
            _ => [b"!", self.syms.text(elem.tag >> 2), b"!", path].concat(),
        }
    }

    fn context_elem(&mut self, text: &[u8]) -> Elem {
        let (path, tag) = match text {
            [b'=', path @ ..] => (path, tag::WHOLE),
            [b'!', rest @ ..] => {
                let end = rest.iter().position(|&c| c == b'!').unwrap_or(0);
                (&rest[end + 1..], tag::OUTPUT | self.syms.intern(&rest[..end]) << 2)
            }
            _ => (text, tag::PATH),
        };
        let path = [&self.options.store_dir[..], b"/", path].concat();
        Elem { item: self.syms.intern(&path), tag }
    }

    /// Copies an answer of the host.
    fn from_host(&mut self, value: &Value) -> Result<Word, Failed> {
        Ok(match value.kind {
            kind::NULL => NULL,
            kind::BOOL => bool_word(value.number != 0),
            kind::INT => self.heap.int(value.number),
            kind::FLOAT => self.heap.float(value.real),
            kind::STRING => {
                let contexts = unsafe { slice(value.contexts, value.count) };
                let elems = contexts.iter().map(|text| self.context_elem(unsafe { text.bytes() })).collect();
                let context = self.ctxs.from_elems(elems);
                self.heap.string(unsafe { value.text.bytes() }, context)
            }
            kind::PATH if value.tree == 0 => self.heap.path(unsafe { value.text.bytes() }),
            kind::LIST => {
                let items = unsafe { slice(value.items, value.count) }.to_vec();
                let items: Vec<Word> = items.into_iter().map(|item| self.word_of(item)).collect();
                self.heap.list(&items)
            }
            kind::SET => {
                let attrs = unsafe { slice(value.attrs, value.count) }.to_vec();
                let mut entries: Vec<(Sym, Word)> = attrs
                    .iter()
                    .map(|attr| (self.syms.intern(host::name(attr.name)), self.word_of(attr.value)))
                    .collect();
                let places: std::collections::HashMap<Sym, u32> =
                    entries.iter().zip(&attrs).filter(|(_, attr)| attr.pos != 0).map(|(entry, attr)| (entry.0, attr.pos as u32)).collect();
                let origin = if places.is_empty() {
                    0
                } else {
                    self.host_places.push(places);
                    self.origin(crate::origin::OriginEntry::Host(self.host_places.len() as u32 - 1))
                };
                self.set_of(&mut entries, origin)
            }
            kind::FUNCTION | kind::BUILTIN if value.own.side == CORE => value.own.id as Word,
            kind::FUNCTION | kind::BUILTIN => {
                if let Some(function) = unsafe { value.function.as_ref() }
                    && function.has_formals != 0
                {
                    let formals = unsafe { slice(function.formals, function.formal_count) }.to_vec();
                    let named = formals.iter().map(|formal| (self.syms.intern(host::name(formal.name)), formal.has_default != 0));
                    let named = named.collect();
                    self.host_formals.insert(value.own.id, named);
                }
                let number = self.heap.int(value.own.id as i64);
                self.heap.partial(self.host_words.0, &[number])
            }
            other => return Err(self.failed(Class::Eval, format!("the evaluator core cannot use a value of kind {other}"))),
        })
    }

    pub(crate) fn fail_host(&mut self, number: u64) -> Failed {
        let mut out = std::mem::MaybeUninit::<Failure>::zeroed();
        host::error(number, &mut out);
        let class = unsafe { out.assume_init() }.class;
        let class = if matches!(class, 3 | 4) { Class::HostCaught } else { Class::Host };
        self.failed(class, number.to_string())
    }

    fn with_host(&mut self, ask: impl FnOnce() -> Result<Value, u64>) -> Result<Word, Failed> {
        self.need_main()?;
        self.host_calls += 1;
        let answer = ask();
        self.host_calls -= 1;
        match answer {
            Ok(value) => self.from_host(&value),
            Err(number) => Err(self.fail_host(number)),
        }
    }

    pub(crate) fn call_host(&mut self, function: u64, argument: Word) -> Result<Word, Failed> {
        let argument = self.ref_of(argument);
        self.with_host(|| host::call(function, argument, 0))
    }

    pub(crate) fn force_host(&mut self, value: u64) -> Result<Word, Failed> {
        self.with_host(|| host::force(value, 0))
    }

    pub(crate) fn host_builtin(&mut self, name: &str, arguments: &[Word]) -> Result<Word, Failed> {
        let arguments: Vec<Ref> = arguments.iter().map(|&argument| self.ref_of(argument)).collect();
        self.with_host(|| host::builtin(name, &arguments, 0))
    }

    pub(crate) fn realise_by_host(&mut self, drv: Sym, output: Sym) -> Result<(), Failed> {
        self.need_main()?;
        let text = self.context_text(Elem { item: drv, tag: tag::OUTPUT | output << 2 });
        self.host_calls += 1;
        let answer = host::realise(b"", &[&text]);
        self.host_calls -= 1;
        answer.map_err(|number| self.fail_host(number))
    }

    fn forget_files(&mut self) {
        host::forget_places();
        let _lock = self.files.lock();
        self.files.imported.clear();
    }
}

unsafe fn slice<'a, T>(at: *const T, count: usize) -> &'a [T] {
    if count == 0 { &[] } else { unsafe { std::slice::from_raw_parts(at, count) } }
}
