//! The host of the evaluator, if it is a library in another program. See `native/desk.c`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::io::{Error, ErrorKind, Result};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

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
        if self.size == 0 { &[] } else { unsafe { std::slice::from_raw_parts(self.at, self.size) } }
    }
}

/// `ec_ref`
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Ref {
    pub id: u64,
    pub side: u32,
    pub zero: u32,
}

pub const CORE: u32 = 1;
pub const HOST: u32 = 2;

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

/// `question` of `native/desk.c`
#[repr(C)]
pub struct Question {
    pub what: u32,
    pub depth: u32,
    pub id: u64,
    pub argument: *const Ref,
    pub path: Text,
    pub text: *const Text,
    pub out: *mut Value,
}

/// `functions` of `native/desk.c`
#[repr(C)]
pub struct Functions {
    pub serve: extern "C" fn(&Question) -> u64,
    pub quick: extern "C" fn(&Question, &mut u64) -> i32,
    pub look: extern "C" fn(u64) -> i32,
    pub name: extern "C" fn(u32) -> Text,
    pub error: extern "C" fn(u64, &mut Failure),
    pub source: extern "C" fn(u32, &mut Text, &mut usize),
    pub count: extern "C" fn(u32) -> u64,
}

type Put = extern "C" fn(*mut Vec<Vec<u8>>, Text);
type PutBytes = extern "C" fn(*mut Vec<u8>, Text);
type PutEntry = extern "C" fn(*mut Vec<(Vec<u8>, i32)>, Text, u32);

unsafe extern "C" {
    fn native_env(name: *const u8) -> *const u8;
    fn strlen(text: *const u8) -> usize;
    fn native_functions(functions: *const Functions);
    fn native_serve();
    fn native_last_answer();
    fn native_watch(limit: *mut usize);
    fn native_was_stopped() -> i32;
    fn native_end(text: *const u8, size: usize) -> !;
    fn native_end_careful(text: *const u8, size: usize) -> !;
    fn native_host_kind(path: Text, out: *mut u32) -> u64;
    fn native_host_read(path: Text, to: *mut Vec<u8>, put: PutBytes) -> u64;
    fn native_host_list(path: Text, to: *mut Vec<(Vec<u8>, i32)>, put: PutEntry) -> u64;
    fn native_host_locate(path: Text, to: *mut Vec<Vec<u8>>, put: Put) -> u64;
    fn native_host_references(path: Text, valid: *mut u32, to: *mut Vec<Vec<u8>>, put: Put) -> u64;
    fn native_host_add(object: *const Object);
    fn native_host_message(message: *const Message);
    fn native_host_name(name: u32) -> Text;
    fn native_host_force(id: u64, depth: u32, out: *mut Value) -> u64;
    fn native_host_call(id: u64, argument: *const Ref, depth: u32, out: *mut Value) -> u64;
    fn native_host_builtin(name: Text, arguments: *const Ref, count: usize, depth: u32, out: *mut Value) -> u64;
    fn native_host_realise(text: Text, contexts: *const Text, count: usize, to: *mut Vec<Vec<u8>>, put: Put) -> u64;
}

static HAS_HOST: AtomicBool = AtomicBool::new(false);
static WRITES: AtomicBool = AtomicBool::new(false);

pub fn set(writes: bool) {
    HAS_HOST.store(true, Relaxed);
    WRITES.store(writes, Relaxed);
}

#[inline(always)]
pub fn is_there() -> bool {
    HAS_HOST.load(Relaxed)
}

#[inline(always)]
pub fn has_files() -> bool {
    is_there()
}

/// `stop` makes this 0. Then the evaluator asks `was_stopped`.
pub fn watch(limit: &mut usize) {
    unsafe { native_watch(limit) }
}

/// Whether the host wants the end of the question that runs now.
pub fn was_stopped() -> bool {
    unsafe { native_was_stopped() != 0 }
}

/// Ends the evaluator. Without a host, this ends the process.
pub fn end(text: &str) -> ! {
    unsafe { native_end(text.as_ptr(), text.len()) }
}

/// Ends the evaluator. One that works in order can do this work.
pub fn end_careful(text: &str) -> ! {
    unsafe { native_end_careful(text.as_ptr(), text.len()) }
}

/// A library of Rattle does not see the environment of its process.
pub fn env(name: &[u8]) -> Option<Vec<u8>> {
    let name = [name, b"\0"].concat();
    let found = unsafe { native_env(name.as_ptr()) };
    if found.is_null() { None } else { Some(unsafe { std::slice::from_raw_parts(found, strlen(found)) }.to_vec()) }
}

/// The number of an error that the host keeps.
#[derive(Debug, Clone, Copy)]
pub struct HostError(pub u64);

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error {} of the host", self.0)
    }
}

impl std::error::Error for HostError {}

pub fn number_of(error: &Error) -> Option<u64> {
    error.get_ref()?.downcast_ref::<HostError>().map(|error| error.0)
}

fn checked(failure: u64) -> Result<()> {
    if failure == 0 { Ok(()) } else { Err(Error::other(HostError(failure))) }
}

extern "C" fn put_bytes(to: *mut Vec<u8>, part: Text) {
    unsafe { (*to).extend_from_slice(part.bytes()) }
}

extern "C" fn put_text(to: *mut Vec<Vec<u8>>, part: Text) {
    unsafe { (*to).push(part.bytes().to_vec()) }
}

extern "C" fn put_entry(to: *mut Vec<(Vec<u8>, i32)>, name: Text, kind: u32) {
    unsafe { (*to).push((name.bytes().to_vec(), kind as i32)) }
}

/// For each store object, its real folder if the evaluator can read it without the host.
static PLACES: RwLock<Option<HashMap<Vec<u8>, Option<Vec<u8>>>>> = RwLock::new(None);

const STORE: &[u8] = b"/nix/store/";

/// The path for the system if the host lets the evaluator read it. None: only the host can.
pub fn direct(path: &[u8]) -> Option<Cow<'_, [u8]>> {
    let rest = path.strip_prefix(STORE)?;
    let end = STORE.len() + rest.iter().position(|&c| c == b'/').unwrap_or(rest.len());
    let object = &path[..end];
    let known = PLACES.read().expect("no panic").as_ref().and_then(|places| places.get(object).cloned());
    let place = known.unwrap_or_else(|| {
        let mut found = Vec::new();
        let failure = unsafe { native_host_locate(Text::new(object), &mut found, put_text) };
        let place = found.pop().filter(|_| failure == 0);
        PLACES.write().expect("no panic").get_or_insert_default().insert(object.to_vec(), place.clone());
        place
    })?;
    Some(if place == object { path.into() } else { [&place[..], &path[end..]].concat().into() })
}

pub fn forget_places() {
    *PLACES.write().expect("no panic") = None;
}

/// An `ec_file_type`.
pub fn kind(path: &[u8]) -> Result<i32> {
    let mut kind = 0;
    checked(unsafe { native_host_kind(Text::new(path), &mut kind) })?;
    if kind == 0 { Err(ErrorKind::NotFound.into()) } else { Ok(kind as i32) }
}

pub fn read_all(path: &[u8]) -> Result<Vec<u8>> {
    let mut text = Vec::new();
    checked(unsafe { native_host_read(Text::new(path), &mut text, put_bytes) })?;
    Ok(text)
}

/// The size of the file. If it is over the length of `to`, the bytes are not there.
pub fn read(path: &[u8], to: &mut [u8]) -> Result<usize> {
    let text = read_all(path)?;
    if let Some(room) = to.get_mut(..text.len()) {
        room.copy_from_slice(&text);
    }
    Ok(text.len())
}

pub fn list(path: &[u8]) -> Result<Vec<(Vec<u8>, i32)>> {
    let mut names = Vec::new();
    checked(unsafe { native_host_list(Text::new(path), &mut names, put_entry) })?;
    for (name, kind) in &mut names {
        if *kind == 6 {
            *kind = self::kind(&[path, b"/", name].concat())?;
        }
    }
    Ok(names)
}

/// The references of a store object, or `None` if it is not valid.
pub fn references(path: &[u8]) -> Result<Option<Vec<Vec<u8>>>> {
    let (mut texts, mut valid) = (Vec::new(), 0);
    checked(unsafe { native_host_references(Text::new(path), &mut valid, &mut texts, put_text) })?;
    Ok((valid == 1).then_some(texts))
}

pub fn message(kind: u32, text: &[u8]) {
    let text = Text::new(text);
    unsafe { native_host_message(&Message { kind, zero: 0, text, pos: 0, trace_count: 0, traces: std::ptr::null() }) }
}

/// Whether the host wants the new objects of the store.
pub fn writes() -> bool {
    WRITES.load(Relaxed)
}

/// `ec_object`
#[repr(C)]
pub struct Object {
    kind: u32,
    is_filtered: u32,
    path: Text,
    text: Text,
    source: Text,
    reference_count: usize,
    references: *const Text,
    kept_count: usize,
    kept: *const Text,
}

/// Gives a new store object to the host: a text (kind 0), or what is at `source`.
pub fn add(kind: u32, path: &[u8], text: &[u8], source: &[u8], references: &[&[u8]], kept: Option<&[&[u8]]>) {
    let texts = |texts: &[&[u8]]| -> Vec<Text> { texts.iter().map(|text| Text::new(text)).collect() };
    let (references, names) = (texts(references), texts(kept.unwrap_or(&[])));
    let object = Object {
        kind,
        is_filtered: kept.is_some() as u32,
        path: Text::new(path),
        text: Text::new(text),
        source: Text::new(source),
        references: references.as_ptr(),
        kept: names.as_ptr(),
        reference_count: references.len(),
        kept_count: names.len(),
    };
    unsafe { native_host_add(&object) }
}

/// The text of a name of the host.
pub fn name(name: u32) -> &'static [u8] {
    unsafe { native_host_name(name).bytes() }
}

/// The answer points to memory of the host, which stays until the next call of a function here.
pub fn force(id: u64, depth: u32) -> std::result::Result<Value, u64> {
    let mut out = std::mem::MaybeUninit::<Value>::zeroed();
    match unsafe { native_host_force(id, depth, out.as_mut_ptr()) } {
        0 => Ok(unsafe { out.assume_init() }),
        number => Err(number),
    }
}

pub fn call(id: u64, argument: Ref, depth: u32) -> std::result::Result<Value, u64> {
    let mut out = std::mem::MaybeUninit::<Value>::zeroed();
    match unsafe { native_host_call(id, &argument, depth, out.as_mut_ptr()) } {
        0 => Ok(unsafe { out.assume_init() }),
        number => Err(number),
    }
}

pub fn builtin(name: &str, arguments: &[Ref], depth: u32) -> std::result::Result<Value, u64> {
    let mut out = std::mem::MaybeUninit::<Value>::zeroed();
    let (name, count) = (Text::new(name.as_bytes()), arguments.len());
    match unsafe { native_host_builtin(name, arguments.as_ptr(), count, depth, out.as_mut_ptr()) } {
        0 => Ok(unsafe { out.assume_init() }),
        number => Err(number),
    }
}

pub fn realise(text: &[u8], contexts: &[&[u8]]) -> std::result::Result<(), u64> {
    let contexts: Vec<Text> = contexts.iter().map(|text| Text::new(text)).collect();
    let mut out = Vec::new();
    match unsafe { native_host_realise(Text::new(text), contexts.as_ptr(), contexts.len(), &mut out, put_text) } {
        0 => Ok(()),
        number => Err(number),
    }
}

/// Answers questions until the end.
pub fn serve(functions: &Functions) {
    unsafe {
        native_functions(functions);
        native_serve();
    }
}

/// `serve` needs these before the first question.
pub fn offer(functions: &Functions) {
    unsafe { native_functions(functions) }
}

/// Tells the host that the evaluator has ended.
pub fn last_answer() {
    unsafe { native_last_answer() }
}

unsafe extern "C" {
    fn native_host_error(number: u64, out: *mut Failure);
}

/// Describes an error of the host.
pub fn error(number: u64, out: &mut std::mem::MaybeUninit<Failure>) {
    unsafe { native_host_error(number, out.as_mut_ptr()) }
}

unsafe extern "C" {
    fn native_host_place(pos: u64, to: *mut Vec<Vec<u8>>, put: Put, line: *mut u32, column: *mut u32);
}

/// The file, the line and the column of a place of the host.
pub fn place(pos: u64) -> Option<(Vec<u8>, u32, u32)> {
    let (mut path, mut line, mut column) = (Vec::new(), 0, 0);
    unsafe { native_host_place(pos, &mut path, put_text, &mut line, &mut column) };
    Some((path.pop()?, line, column))
}
