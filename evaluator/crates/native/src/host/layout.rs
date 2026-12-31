//! What `crates/embed/eval_core.h` has, and the questions of the desk. A test compares both with the C compiler.

use std::ffi::c_void;

pub const EC_VERSION: u32 = 13;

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
/// `EC_LATER`
pub const LATER: u64 = !1;
/// `EC_CAUGHT`
pub const CAUGHT: u64 = !2;
/// `EC_ASKER`
pub const ASKER: u64 = 1;
/// `EC_THUNK_POS`
pub const THUNK_POS: u64 = 2;
/// `EC_ALL_ATTRS`
pub const ALL_ATTRS: u64 = 3;
/// `EC_PEEK`
pub const PEEK: u64 = 4;
/// `EC_TRY`
pub const TRY: u64 = 5;
/// `EC_LONG_LIST`
pub const LONG_LIST: usize = 64;
/// `EC_LINK_TEXT`
pub const LINK_TEXT: u64 = 1 << 63;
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
    pub doc_begin: u64,
    pub doc_end: u64,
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
    pub const LATE: i32 = 3;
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
    pub const INVALID_PATH: u32 = 13;
    pub const PARSE: u32 = 14;
    pub const RESTRICTED_PATH: u32 = 15;
    pub const INTERRUPTED: u32 = 17;
    pub const USAGE: u32 = 18;
    pub const DEAD: u32 = 101;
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
    pub copy_of: u64,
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
            copy_of: 0,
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
    PathInText,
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
    pub masked_kind: u32,
    pub source_size: u64,
    pub source_hash: Text,
    pub masked: Text,
}

/// `ec_read_kind`
pub mod read {
    pub const FILE: u32 = 1;
    pub const FOLDER: u32 = 2;
    pub const TYPE: u32 = 3;
    pub const TREE: u32 = 4;
}

/// `ec_read`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Read {
    pub kind: u32,
    pub zero: u32,
    pub path: Text,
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
    pub const TELL_PATHS: u32 = 1 << 7;
    pub const LATE_SETS: u32 = 1 << 8;
}

/// `ec_memory`
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Memory {
    pub free: u64,
    pub most: u64,
    pub can_end: u32,
    pub zero: u32,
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
    pub lint_urls: u32,
    pub lint_short_paths: u32,
    pub lint_absolute_paths: u32,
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

/// Functions that add something to a value of the caller. The first argument is its address.
pub type Put = extern "C" fn(*mut c_void, Text);
/// Gives all bytes of a `keep` to the function, in parts. 0 if it gave all of them.
pub type Write = extern "C" fn(*mut c_void, *mut c_void, Put) -> i32;
pub type PutEntry = extern "C" fn(*mut c_void, Text, u32);
pub type PutNumber = extern "C" fn(*mut c_void, Text, u64);
pub type PutEvents = extern "C" fn(*mut c_void, *const Event, usize);

/// `ec_wish`
pub mod wish {
    pub const RELEASE: u32 = 1 << 0;
}

/// `ec_found`
pub mod found {
    pub const FOUND: u32 = 1;
    pub const ABSENT: u32 = 2;
    pub const NO_SET: u32 = 3;
}

/// `ec_attribute`
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Attribute {
    pub found: u32,
    pub zero: u32,
    pub value: Ref,
    pub pos: u64,
}

/// `ec_soon`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Soon {
    pub value: u64,
    pub path_count: usize,
    pub paths: *const Text,
}

impl Soon {
    pub fn paths(&self) -> &[Text] {
        // SAFETY: the host gives an array with so many items.
        unsafe { items(self.paths, self.path_count) }
    }
}

/// `ec_need`
pub mod need {
    pub const VALUE: u32 = 1;
    pub const DERIVATION: u32 = 2;
    pub const JSON: u32 = 3;
    pub const SMALL: u32 = 4;
}

/// `ec_json_flag`
pub mod json {
    pub const COPY: u32 = 1 << 0;
    pub const META: u32 = 1 << 1;
}

/// `ec_walk`
pub mod walk {
    pub const STRICT: u32 = 1;
    pub const PRINT: u32 = 2;
}

/// `ec_event_kind`
pub mod event {
    pub const LEAVE: u32 = 32;
    pub const REPEATED: u32 = 33;
    pub const DRV: u32 = 34;
    pub const FAILED: u32 = 35;
}

/// `ec_event`
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Event {
    pub kind: u32,
    pub name: u32,
    pub number: u64,
    pub real: f64,
    pub text: Text,
}

/// `ec_values`
#[repr(C)]
pub struct Values {
    pub force: extern "C" fn(*mut c_void, u64, u64, u32, *mut Value) -> u64,
    pub call: extern "C" fn(*mut c_void, u64, *const Ref, u64, u32, *mut Value) -> u64,
    pub look: extern "C" fn(*mut c_void, u64) -> i32,
    pub name: extern "C" fn(*mut c_void, u32) -> Text,
    pub error: extern "C" fn(*mut c_void, u64, *mut Failure),
    pub release: Option<extern "C" fn(*mut c_void, *const u64, usize, *const u64, usize)>,
}

/// `ec_host`
#[repr(C)]
pub struct Host {
    pub version: u32,
    pub size: u32,
    pub own: *mut c_void,
    pub values: Values,
    pub kind: extern "C" fn(*mut c_void, Text, *mut u32) -> u64,
    pub read: extern "C" fn(*mut c_void, Text, u64, *mut u64, *mut c_void, Put) -> u64,
    pub list: extern "C" fn(*mut c_void, Text, *mut c_void, PutEntry) -> u64,
    pub locate: extern "C" fn(*mut c_void, Text, *mut c_void, Put) -> u64,
    pub references: extern "C" fn(*mut c_void, Text, *mut u32, *mut c_void, Put) -> u64,
    pub add: extern "C" fn(*mut c_void, *const Object, *mut c_void, Put) -> u64,
    pub need: extern "C" fn(*mut c_void, Text),
    pub message: extern "C" fn(*mut c_void, *const Message),
    pub builtin: extern "C" fn(*mut c_void, Text, u64, *const Ref, usize, u32, *mut Value) -> u64,
    pub realise: extern "C" fn(*mut c_void, Text, *const Text, usize, *mut c_void, Put) -> u64,
    pub place: extern "C" fn(*mut c_void, u64, *mut c_void, Put, *mut u32, *mut u32),
    pub file: extern "C" fn(*mut c_void, Text, u32, *mut Value) -> u64,
    pub shown: Option<extern "C" fn(*mut c_void, Text, *mut c_void, Put)>,
    pub reads: Option<extern "C" fn(*mut c_void, *const Read, usize)>,
    pub recall: Option<extern "C" fn(*mut c_void, *const u8, u64, *mut c_void, usize) -> usize>,
    pub keep: Option<extern "C" fn(*mut c_void, *const u8, *mut c_void, Write)>,
    pub aside: Option<extern "C" fn(*mut c_void, extern "C" fn(*mut c_void), *mut c_void)>,
    pub known: Option<extern "C" fn(*mut c_void, Text, u32, *mut u8) -> i32>,
    pub memory: Option<extern "C" fn(*mut c_void, *mut Memory)>,
}

/// `ec_core`
#[repr(C)]
pub struct Core {
    pub version: u32,
    pub size: u32,
    pub own: *mut c_void,
    pub values: Values,
    pub file: extern "C" fn(*mut c_void, Text, *const Text, u32, *mut Value) -> u64,
    pub source: extern "C" fn(*mut c_void, u32, *mut Text, *mut usize),
    pub names: extern "C" fn(*mut c_void, *const Text, usize),
    pub forget_files: extern "C" fn(*mut c_void),
    pub set_flags: extern "C" fn(*mut c_void, u32),
    pub statistics: extern "C" fn(*mut c_void, *mut c_void, PutNumber),
    pub stop: extern "C" fn(*mut c_void),
    pub end: extern "C" fn(*mut c_void),
    pub text: Option<extern "C" fn(*mut c_void, Text, u64, Text, u32, *mut Value) -> u64>,
    pub wishes: Option<extern "C" fn(*mut c_void) -> u32>,
    pub attribute: Option<extern "C" fn(*mut c_void, u64, Text, u64, u32, *mut Attribute) -> u64>,
    pub json: Option<extern "C" fn(*mut c_void, u64, u32, u64, u32, *mut c_void, Put, Put, Put) -> u64>,
    pub walk: Option<extern "C" fn(*mut c_void, u64, u32, u64, u32, *mut c_void, PutEvents) -> u64>,
    pub soon: Option<extern "C" fn(*mut c_void, *const Soon, usize, u32, u32)>,
    pub symbol: Option<extern "C" fn(*mut c_void, Text) -> u32>,
}

// SAFETY: it never changes, and its functions can be called as `eval_core.h` says.
unsafe impl Sync for Core {}

/// What a `Question` asks for.
pub mod what {
    pub const FILE: u32 = 0;
    pub const FORCE: u32 = 1;
    pub const CALL: u32 = 2;
    pub const FORGET: u32 = 3;
    pub const FLAGS: u32 = 4;
    pub const RELEASE: u32 = 5;
    pub const ATTRIBUTE: u32 = 6;
    pub const JSON: u32 = 7;
    pub const SOON: u32 = 8;
}

/// `Question.more` of `what::ATTRIBUTE`
pub struct AttributeOf {
    pub name: Text,
    pub out: *mut Attribute,
}

/// `Question.more` of `what::JSON`
pub struct JsonFor {
    pub flags: u32,
    pub out: *mut Json,
}

/// `Question.more` of `what::SOON`
pub struct SoonFor<'v> {
    pub values: &'v [Soon],
    pub need: u32,
}

/// The answer to `what::JSON`.
#[derive(Default)]
pub struct Json {
    pub text: Vec<u8>,
    pub contexts: Vec<Vec<u8>>,
    /// The first text that is not UTF-8, or nothing.
    pub wrong: Vec<u8>,
}

#[derive(Clone, Copy)]
pub struct Question {
    pub what: u32,
    pub depth: u32,
    pub id: u64,
    pub pos: u64,
    pub argument: *const Ref,
    pub path: Text,
    pub text: *const Text,
    pub out: *mut Value,
    /// What only one kind of question has. `what` tells the type, and it stays until the answer.
    pub more: *const c_void,
}

/// What `release` gives back.
pub struct Released<'n> {
    pub values: &'n [u64],
    pub errors: &'n [u64],
}

impl Default for Question {
    fn default() -> Question {
        let (argument, text, out, more) = (std::ptr::null(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null());
        Question { what: what::FILE, depth: 0, id: 0, pos: 0, argument, path: Text::default(), text, out, more }
    }
}

impl Question {
    pub fn path(&self) -> Vec<u8> {
        unsafe { self.path.bytes() }.to_vec()
    }

    pub fn text(&self) -> Option<Vec<u8>> {
        unsafe { self.text.as_ref().map(|text| text.bytes().to_vec()) }
    }

    /// The number of the argument, if it is a value of the host.
    pub fn argument_of_host(&self) -> Option<u64> {
        let argument = unsafe { self.argument.as_ref() }?;
        (argument.side == HOST).then_some(argument.id)
    }

    pub fn argument(&self) -> Ref {
        *unsafe { self.argument.as_ref() }.expect("a call has an argument")
    }

    pub fn answer(&self, value: Value) {
        unsafe { *self.out = value };
    }

    pub fn released(&self) -> &Released<'_> {
        assert!(self.what == what::RELEASE);
        unsafe { &*self.more.cast::<Released>() }
    }

    pub fn attribute(&self) -> &AttributeOf {
        assert!(self.what == what::ATTRIBUTE);
        // SAFETY: a question of this kind has it.
        unsafe { &*self.more.cast() }
    }

    pub fn answer_attribute(&self, attribute: Attribute) {
        unsafe { *self.attribute().out = attribute };
    }

    pub fn soon(&self) -> &SoonFor<'_> {
        assert!(self.what == what::SOON);
        // SAFETY: a question of this kind has it.
        unsafe { &*self.more.cast::<SoonFor>() }
    }

    pub fn json(&self) -> &JsonFor {
        assert!(self.what == what::JSON);
        // SAFETY: a question of this kind has it.
        unsafe { &*self.more.cast() }
    }

    pub fn answer_json(&self, json: Json) {
        unsafe { *self.json().out = json };
    }
}

/// The functions of the evaluator. All but the first one run on the asking thread, while the main thread waits.
pub struct Functions {
    /// On the main thread. True: it is inside of another question.
    pub serve: fn(&Question, bool) -> u64,
    /// Whether it has written the answer.
    pub quick: fn(&Question) -> bool,
    pub look: fn(u64) -> i32,
    pub name: fn(u32) -> Text,
    pub error: fn(u64) -> Failure,
    /// The path and the size.
    pub source: fn(u32) -> (Text, usize),
    /// For `statistics`.
    pub counts: fn() -> Vec<(&'static str, u64)>,
    /// The names that the host has made.
    pub names: fn(&[Text]),
    /// The number for a new symbol of the host, or 0.
    pub symbol: fn(&[u8]) -> u32,
}

#[cfg(test)]
mod tests;
