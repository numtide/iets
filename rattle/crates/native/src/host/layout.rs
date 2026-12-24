//! The structs of `crates/embed/eval_core.h` and of `native/desk.c`. A test compares their sizes.

/// `ec_text`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Text {
    at: *const u8,
    size: usize,
}

impl Default for Text {
    fn default() -> Text {
        Text::new(b"")
    }
}

impl Text {
    pub fn new(text: &[u8]) -> Text {
        Text { at: text.as_ptr(), size: text.len() }
    }

    /// # Safety
    /// The other side keeps the bytes for as long as the caller uses them.
    pub unsafe fn bytes<'t>(self) -> &'t [u8] {
        unsafe { items(self.at, self.size) }
    }
}

/// The items of an answer. The pointer can be null if there are none.
///
/// # Safety
/// The other side keeps them for as long as the caller uses them.
pub unsafe fn items<'a, T>(at: *const T, count: usize) -> &'a [T] {
    if count == 0 { &[] } else { unsafe { std::slice::from_raw_parts(at, count) } }
}

pub const CORE: u32 = 1;
pub const HOST: u32 = 2;

/// `ec_ref`
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Ref {
    pub id: u64,
    pub side: u32,
    pub zero: u32,
}

/// `EC_NOT_MINE`
pub const NOT_MINE: u64 = !0;
/// `EC_ASKER`
pub const ASKER: u64 = 1;
/// `EC_HOST_POS`
pub const HOST_POS: u64 = 1 << 63;

/// `ec_attr`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Attr {
    pub name: u32,
    pub zero: u32,
    pub pos: u64,
    pub value: Ref,
}

/// `ec_formal`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Formal {
    pub name: u32,
    pub has_default: u32,
    pub pos: u64,
}

/// `ec_function`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Function {
    pub code: u64,
    pub name: u32,
    pub argument: u32,
    pub has_formals: u32,
    pub has_ellipsis: u32,
    pub formal_count: usize,
    pub formals: *const Formal,
    pub doc: [u64; 2],
}

/// `ec_kind`
pub mod kind {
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

/// `ec_value`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Value {
    pub kind: u32,
    pub tree: u32,
    pub own: Ref,
    pub pos: u64,
    pub number: i64,
    pub real: f64,
    pub text: Text,
    pub count: usize,
    pub contexts: *const Text,
    pub items: *const Ref,
    pub attrs: *const Attr,
    pub function: *const Function,
}

/// Copies of what an answer points to. The receiver of an answer makes them before it calls the other side again.
impl Value {
    pub fn text(&self) -> Vec<u8> {
        unsafe { self.text.bytes() }.to_vec()
    }

    pub fn contexts(&self) -> Vec<Vec<u8>> {
        unsafe { items(self.contexts, self.count).iter().map(|text| text.bytes().to_vec()).collect() }
    }

    pub fn items(&self) -> Vec<Ref> {
        unsafe { items(self.items, self.count) }.to_vec()
    }

    pub fn attrs(&self) -> Vec<Attr> {
        unsafe { items(self.attrs, self.count) }.to_vec()
    }

    pub fn function(&self) -> Option<(Function, Vec<Formal>)> {
        let function = *unsafe { self.function.as_ref() }?;
        Some((function, unsafe { items(function.formals, function.formal_count) }.to_vec()))
    }
}

impl Default for Value {
    fn default() -> Value {
        Value {
            kind: 0,
            tree: 0,
            own: Ref::default(),
            pos: 0,
            number: 0,
            real: 0.0,
            text: Text::default(),
            count: 0,
            contexts: std::ptr::null(),
            items: std::ptr::null(),
            attrs: std::ptr::null(),
            function: std::ptr::null(),
        }
    }
}

/// `ec_state`
pub mod state {
    pub const WAITING: i32 = 0;
    pub const DONE: i32 = 1;
    pub const RUNNING: i32 = 2;
}

/// `ec_class`
pub mod class {
    pub const ERROR: u32 = 0;
    pub const EVAL_BASE: u32 = 1;
    pub const EVAL: u32 = 2;
    pub const ASSERTION: u32 = 3;
    pub const THROWN: u32 = 4;
    pub const ABORT: u32 = 5;
    pub const TYPE: u32 = 6;
    pub const UNDEFINED_VARIABLE: u32 = 7;
    pub const MISSING_ARGUMENT: u32 = 8;
    pub const INFINITE_RECURSION: u32 = 9;
    pub const STACK_OVERFLOW: u32 = 10;
    pub const RECOVERABLE: u32 = 12;
    pub const PARSE: u32 = 14;
    pub const RESTRICTED_PATH: u32 = 15;
    pub const INTERRUPTED: u32 = 17;
    pub const USAGE: u32 = 18;
}

/// `ec_trace`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Trace {
    pub text: Text,
    pub pos: u64,
    pub always: u32,
    pub zero: u32,
}

/// `ec_error`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Failure {
    pub class: u32,
    pub status: u32,
    pub is_from_expression: u32,
    pub zero: u32,
    pub origin: u64,
    pub text: Text,
    pub pos: u64,
    pub trace_count: usize,
    pub traces: *const Trace,
    pub suggestion_count: usize,
    pub suggestions: *const Text,
    pub distances: *const i32,
}

impl Failure {
    /// The text, the place, and whether Nix always shows it.
    pub fn traces(&self) -> Vec<(Vec<u8>, u64, bool)> {
        let traces = unsafe { items(self.traces, self.trace_count) };
        traces.iter().map(|trace| (unsafe { trace.text.bytes() }.to_vec(), trace.pos, trace.always != 0)).collect()
    }
}

impl Default for Failure {
    fn default() -> Failure {
        Failure {
            class: 0,
            status: 1,
            is_from_expression: 0,
            zero: 0,
            origin: 0,
            text: Text::default(),
            pos: 0,
            trace_count: 0,
            traces: std::ptr::null(),
            suggestion_count: 0,
            suggestions: std::ptr::null(),
            distances: std::ptr::null(),
        }
    }
}

/// `ec_message_kind`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum MessageKind {
    Trace,
    Warning,
    EvaluationWarning,
}

/// `ec_message`
#[repr(C)]
pub struct Message {
    pub kind: u32,
    pub zero: u32,
    pub text: Text,
    pub pos: u64,
    pub trace_count: usize,
    pub traces: *const Trace,
}

/// `ec_object`
#[repr(C)]
pub struct Object {
    pub kind: u32,
    pub is_filtered: u32,
    pub path: Text,
    pub text: Text,
    pub source: Text,
    pub reference_count: usize,
    pub references: *const Text,
    pub kept_count: usize,
    pub kept: *const Text,
    pub is_early: u32,
    pub zero: u32,
}

/// `ec_flag`
pub mod flag {
    pub const PURE: u32 = 1 << 0;
    pub const READ_ONLY: u32 = 1 << 1;
    pub const SHOW_TRACE: u32 = 1 << 2;
    pub const TRACE_VERBOSE: u32 = 1 << 3;
    pub const ABORT_ON_WARN: u32 = 1 << 4;
    pub const WARNINGS_ARE_SHOWN: u32 = 1 << 5;
    pub const IN_ORDER: u32 = 1 << 6;
}

/// `ec_builtin`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Builtin {
    pub name: Text,
    pub arity: u32,
    pub is_internal: u32,
    pub is_global: u32,
    pub is_external: u32,
    pub value: Ref,
}

/// `ec_options`
#[repr(C)]
pub struct Options {
    pub version: u32,
    pub size: u32,
    pub flags: u32,
    pub threads: u32,
    pub max_call_depth: u32,
    /// For URLs, short paths and absolute paths.
    pub lints: [u32; 3],
    pub now: i64,
    pub max_bytes: u64,
    pub store_folder: Text,
    pub home: Text,
    pub feature_count: usize,
    pub features: *const Text,
    pub builtin_count: usize,
    pub builtins: *const Builtin,
}

impl Options {
    pub fn features(&self) -> Vec<String> {
        let features = unsafe { items(self.features, self.feature_count) };
        features.iter().map(|feature| String::from_utf8_lossy(unsafe { feature.bytes() }).into_owned()).collect()
    }

    pub fn builtins(&self) -> &[Builtin] {
        unsafe { items(self.builtins, self.builtin_count) }
    }

    /// The store folder and the home folder.
    pub fn folders(&self) -> [Vec<u8>; 2] {
        [self.store_folder, self.home].map(|folder| unsafe { folder.bytes() }.to_vec())
    }
}

impl Builtin {
    pub fn name(&self) -> String {
        String::from_utf8_lossy(unsafe { self.name.bytes() }).into_owned()
    }
}

/// What `question` of `native/desk.c` asks for. The end does not come here.
pub mod what {
    pub const FILE: u32 = 0;
    pub const FORCE: u32 = 1;
    pub const CALL: u32 = 2;
    pub const FORGET: u32 = 3;
    pub const FLAGS: u32 = 4;
}

/// `question` of `native/desk.c`
#[repr(C)]
pub struct Question {
    pub what: u32,
    pub depth: u32,
    pub id: u64,
    pub pos: u64,
    pub argument: *const Ref,
    pub path: Text,
    pub text: *const Text,
    pub out: *mut Value,
}

impl Question {
    pub fn path(&self) -> Vec<u8> {
        unsafe { self.path.bytes() }.to_vec()
    }

    pub fn text(&self) -> Option<Vec<u8>> {
        unsafe { self.text.as_ref().map(|text| text.bytes().to_vec()) }
    }

    pub fn argument(&self) -> Ref {
        *unsafe { self.argument.as_ref() }.expect("a call has an argument")
    }

    pub fn answer(&self, value: Value) {
        unsafe { *self.out = value };
    }
}

/// `functions` of `native/desk.c`
#[repr(C)]
pub struct Functions {
    pub serve: extern "C" fn(&Question, u32) -> u64,
    pub quick: extern "C" fn(&Question) -> i32,
    pub look: extern "C" fn(u64) -> i32,
    pub name: extern "C" fn(u32, &mut Text),
    pub error: extern "C" fn(u64, &mut Failure),
    pub source: extern "C" fn(u32, &mut Text, &mut usize),
    pub count: extern "C" fn(u32) -> u64,
    pub names: extern "C" fn(*const Text, usize),
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn native_layout(index: usize) -> usize;
    }

    /// The order is that of `native_layout`.
    #[test]
    fn both_languages_have_the_same_structs() {
        use std::mem::offset_of;
        let own = [
            size_of::<Text>(),
            size_of::<Ref>(),
            size_of::<Attr>(),
            offset_of!(Attr, value),
            size_of::<Formal>(),
            offset_of!(Formal, pos),
            size_of::<Function>(),
            offset_of!(Function, formals),
            offset_of!(Function, doc),
            size_of::<Value>(),
            offset_of!(Value, pos),
            offset_of!(Value, count),
            offset_of!(Value, attrs),
            size_of::<Trace>(),
            offset_of!(Trace, always),
            size_of::<Failure>(),
            offset_of!(Failure, origin),
            offset_of!(Failure, traces),
            offset_of!(Failure, distances),
            size_of::<Message>(),
            offset_of!(Message, traces),
            size_of::<Object>(),
            offset_of!(Object, source),
            offset_of!(Object, kept),
            size_of::<Builtin>(),
            offset_of!(Builtin, is_external),
            offset_of!(Builtin, value),
            size_of::<Options>(),
            offset_of!(Options, lints),
            offset_of!(Options, max_bytes),
            offset_of!(Options, builtins),
            size_of::<Question>(),
            offset_of!(Question, out),
            size_of::<Functions>(),
        ];
        let other: Vec<usize> = (0..).map(|i| unsafe { native_layout(i) }).take_while(|&size| size != 0).collect();
        assert_eq!(own[..], other[..]);
    }
}
