//! The host of the evaluator, if it is a library in another program.
//!
//! The functions in `asking` run on the thread of the host that waits for the evaluator. Any thread can call the other ones.

mod context;
mod desk;
pub mod layout;
pub mod processor;
mod way_out;

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};

pub use crate::fault::{end, end_by_fault, end_to_begin_in_order};
pub use desk::{STOPPED_LIMIT, Seat, Work, open, serve, set_wishes, there, unwatch, was_stopped, watch, while_waiting};
pub(crate) use desk::{is_waker, on_end, on_end_to_begin_in_order, on_fault};
use layout::{Host, LINK_TEXT, Memory, Object, Text};

use crate::below::{Below, open_top};
use crate::files::OnDisk;
#[cfg(target_os = "macos")]
pub(crate) use way_out::{call, leave as leave_call};

static HAS_HOST: AtomicBool = AtomicBool::new(false);

/// Whether the evaluator works for a host. Then it has no other contact with the outside.
#[inline(always)]
pub fn is_there() -> bool {
    HAS_HOST.load(Relaxed)
}

/// The host is there, with this store folder and this folder for `~/`.
pub fn start(store: &[u8], home: Vec<u8>) {
    *places() = Some(Places { store: [store, b"/"].concat(), home, known: HashMap::new(), top: None });
    failures().clear();
    HAS_HOST.store(true, Relaxed);
}

/// How many processors the evaluator can use. The library of Rust reads files of /sys for each answer.
pub fn processors() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| {
        let all = std::thread::available_parallelism().map_or(1, |count| count.get());
        #[cfg(target_os = "macos")]
        let all = crate::macos::fast_processors().map_or(all, |fast| fast.min(all));
        all
    })
}

/// The folder of `~/`.
pub fn home() -> Vec<u8> {
    PLACES.read().expect("no panic").as_ref().map(|places| places.home.clone()).unwrap_or_default()
}

/// Who can do what this evaluator cannot do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum Other {
    /// `EC_CAREFUL`: an evaluator that works in order.
    InOrder = 100,
    /// `EC_DEAD`: only the host.
    Host = 101,
}

/// The questions from now on have no other answer than this.
pub fn refuse(other: Other, why: &str) {
    desk::refuse(other as u32, why)
}

/// Tells the host that the evaluator has ended. `why` is not empty if it did not start.
pub fn last_answer(why: &str) {
    HAS_HOST.store(false, Relaxed);
    *places() = None;
    desk::last_answer(why)
}

static FAILURES: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// The numbers of all errors of the host that did not go back with `asking::release`. The host must not work for the owner of the
/// lock: it can have a new error.
pub fn failures() -> MutexGuard<'static, Vec<u64>> {
    FAILURES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An error of the host is an `Error` with a number below 0.
pub fn number_of(error: &Error) -> Option<u64> {
    error.raw_os_error().filter(|&number| number < 0).map(|number| number.unsigned_abs() as u64)
}

/// `EC_LATER` of rule 6 has no way to the asking thread yet, and as the number of an error it would be a missing file.
fn now(failure: u64) -> u64 {
    assert!(failure != layout::LATER, "the host can answer this question only on its own thread");
    if failure != 0 {
        failures().push(failure);
    }
    failure
}

fn checked(failure: u64) -> Result<()> {
    if now(failure) == 0 { Ok(()) } else { Err(Error::from_raw_os_error(-(failure as i32))) }
}

fn address<T>(of: &mut T) -> *mut c_void {
    std::ptr::from_mut(of).cast()
}

extern "C" fn put_text(to: *mut c_void, part: Text) {
    unsafe { (*to.cast::<Vec<Vec<u8>>>()).push(part.bytes().to_vec()) }
}

extern "C" fn put_entry(to: *mut c_void, name: Text, kind: u32) {
    unsafe { (*to.cast::<Vec<(Vec<u8>, i32)>>()).push((name.bytes().to_vec(), kind as i32)) }
}

struct Places {
    /// With a slash at its end.
    store: Vec<u8>,
    home: Vec<u8>,
    /// For each store object, how the evaluator can read it without the host.
    known: HashMap<Vec<u8>, Option<Known>>,
    /// The folder of the store on the disk, if some files are forbidden.
    top: Option<Arc<File>>,
}

#[derive(Clone)]
enum Known {
    /// The path on the disk.
    Free(Vec<u8>),
    /// The folder of the store.
    Below(Arc<File>),
}

static PLACES: RwLock<Option<Places>> = RwLock::new(None);

fn places() -> std::sync::RwLockWriteGuard<'static, Option<Places>> {
    PLACES.write().expect("no panic")
}

/// The file on the disk if the host lets the evaluator read it. None: only the host can.
pub fn direct(path: &[u8]) -> Option<OnDisk<'_>> {
    let (start, end, known) = {
        let places = PLACES.read().expect("no panic");
        let places = places.as_ref()?;
        let rest = path.strip_prefix(&places.store[..])?;
        let end = places.store.len() + rest.iter().position(|&c| c == b'/').unwrap_or(rest.len());
        if leaves(&path[end..]) {
            return None;
        }
        (places.store.len(), end, places.known.get(&path[..end]).cloned())
    };
    let object = &path[..end];
    let known = known.unwrap_or_else(|| {
        let known = locate(object);
        if let Some(places) = places().as_mut() {
            places.known.insert(object.to_vec(), known.clone());
        }
        known
    });
    Some(match known? {
        Known::Free(place) if place == object => OnDisk::Free(path.into()),
        Known::Free(place) => OnDisk::Free([&place[..], &path[end..]].concat().into()),
        Known::Below(top) => OnDisk::Below(Below::new(top, path[start..].to_vec())?),
    })
}

/// Whether a path below a folder goes up. The host allows a folder, not what is beside it.
fn leaves(rest: &[u8]) -> bool {
    rest.split(|&c| c == b'/').any(|part| part == b"..")
}

fn locate(folder: &[u8]) -> Option<Known> {
    let mut found: Vec<Vec<u8>> = Vec::new();
    let ask = |host: &Host, folder| (host.locate)(host.own, folder, address(&mut found), put_text);
    if now(desk::any_with(folder, ask)) != 0 {
        return None;
    }
    let has_limits = found.len() > 1;
    let place = found.into_iter().next()?;
    if !has_limits {
        return Some(Known::Free(place));
    }
    let top = PLACES.read().expect("no panic").as_ref()?.top.clone();
    if let Some(top) = top {
        return Some(Known::Below(top));
    }
    let name = folder.iter().rposition(|&c| c == b'/').map(|slash| &folder[slash..])?;
    let top = Arc::new(open_top(place.strip_suffix(name)?).ok()?);
    Some(Known::Below(places().as_mut()?.top.insert(top).clone()))
}

pub fn forget_places() {
    if let Some(places) = places().as_mut() {
        places.known.clear();
        places.top = None;
    }
}

/// `EC_UNKNOWN`
const UNKNOWN: i32 = 6;

/// An `ec_file_type`.
pub fn kind(path: &[u8]) -> Result<i32> {
    let mut kind = 0;
    checked(desk::any_with(path, |host, path| (host.kind)(host.own, path, &mut kind)))?;
    if kind == 0 { Err(ErrorKind::NotFound.into()) } else { Ok(kind as i32) }
}

/// Gives the size of a file and a part of it, again and again. A file without bytes has one part, and a file with more than
/// `most` bytes has none. Returns the size. With `LINK_TEXT` as `most`, it is the text of a link.
pub fn read_parts(path: &[u8], most: u64, to: &mut dyn FnMut(usize, &[u8])) -> Result<usize> {
    struct Parts<'t> {
        size: u64,
        count: usize,
        to: &'t mut dyn FnMut(usize, &[u8]),
    }
    extern "C" fn put(parts: *mut c_void, part: Text) {
        // SAFETY: the host calls it only while `read_parts` waits, on the same thread.
        let parts = unsafe { &mut *parts.cast::<Parts>() };
        parts.count += 1;
        (parts.to)(parts.size as usize, unsafe { part.bytes() });
    }
    let mut parts = Parts { size: 0, count: 0, to };
    let all = &raw mut parts;
    // SAFETY: it is a field of `parts`.
    let size = unsafe { &raw mut (*all).size };
    checked(desk::any_with(path, |host, path| (host.read)(host.own, path, most, size, all.cast(), put)))?;
    let size = parts.size as usize;
    if parts.count == 0 && size as u64 <= most {
        (parts.to)(size, b"");
    }
    Ok(size)
}

pub fn read_all(path: &[u8]) -> Result<Vec<u8>> {
    whole(path, u64::MAX)
}

pub fn read_link(path: &[u8]) -> Result<Vec<u8>> {
    whole(path, LINK_TEXT)
}

fn whole(path: &[u8], most: u64) -> Result<Vec<u8>> {
    let mut text: Vec<u8> = Vec::new();
    let mut has_room = true;
    read_parts(path, most, &mut |size, part| {
        has_room = has_room && (text.capacity() >= size || text.try_reserve_exact(size).is_ok());
        if has_room {
            text.extend_from_slice(part);
        }
    })?;
    if has_room { Ok(text) } else { Err(ErrorKind::OutOfMemory.into()) }
}

/// The size of the file. If it is over the length of `to`, the bytes are not there.
pub fn read(path: &[u8], to: &mut [u8]) -> Result<usize> {
    let mut at = 0;
    read_parts(path, to.len() as u64, &mut |_, part| {
        to[at..at + part.len()].copy_from_slice(part);
        at += part.len();
    })
}

/// The names in a folder with an `ec_file_type`. A regular file can be executable: only `kind` tells it. A file can be away
/// already, so only one of an unknown type is asked for.
pub fn list(path: &[u8]) -> Result<Vec<(Vec<u8>, i32)>> {
    let mut names: Vec<(Vec<u8>, i32)> = Vec::new();
    checked(desk::any_with(path, |host, path| (host.list)(host.own, path, address(&mut names), put_entry)))?;
    for (name, kind) in names.iter_mut().filter(|(_, kind)| *kind == UNKNOWN) {
        *kind = self::kind(&[path, b"/", name].concat())?;
    }
    Ok(names)
}

/// A store object that is valid for the host.
pub struct Valid {
    pub references: Vec<Vec<u8>>,
    /// The host shows it, but the store does not have it.
    pub is_only_shown: bool,
}

/// `None` if the store object is not valid.
pub fn references(path: &[u8]) -> Result<Option<Valid>> {
    let (mut texts, mut is_valid): (Vec<Vec<u8>>, u32) = (Vec::new(), 0);
    checked(desk::any_with(path, |host, path| {
        (host.references)(host.own, path, &mut is_valid, address(&mut texts), put_text)
    }))?;
    Ok((is_valid != 0).then_some(Valid { references: texts, is_only_shown: is_valid == 2 }))
}

/// What a new store object is.
pub enum Source<'s> {
    Derivation(&'s [u8], Masked),
    Text(&'s [u8]),
    /// A path, and the files that a filter kept.
    Tree(&'s [u8], Option<&'s [&'s [u8]]>, Sum),
    Flat(&'s [u8], Sum),
}

/// What stands for a derivation in the hashes of others, so that the host need not read it for them.
#[derive(Clone, Copy)]
pub enum Masked {
    Unknown,
    Derivation([u8; 32]),
    Output([u8; 32]),
}

/// The SHA-256 of a source and the number of bytes that went into it. `None`: nobody read it.
pub type Sum = Option<([u8; 32], u64)>;

pub enum Given {
    Good,
    /// The source has changed. The store has it at this path.
    Changed(Vec<u8>),
    /// The host takes this object only if the evaluation needs it.
    TooEarly,
}

/// Gives a new store object to the host. With `is_early`, the evaluation perhaps does not need it: see `need`.
pub fn add(path: &[u8], references: &[&[u8]], source: Source, is_early: bool) -> Given {
    let texts = |texts: &[&[u8]]| -> Vec<Text> { texts.iter().map(|text| Text::new(text)).collect() };
    let (masked_kind, masked) = match &source {
        Source::Derivation(_, Masked::Derivation(hash)) => (1, &hash[..]),
        Source::Derivation(_, Masked::Output(hash)) => (2, &hash[..]),
        _ => (0, &b""[..]),
    };
    let (kind, text, source, kept, sum) = match source {
        Source::Derivation(text, _) => (1, text, &b""[..], None, None),
        Source::Text(text) => (2, text, &b""[..], None, None),
        Source::Tree(source, kept, sum) => (3, &b""[..], source, kept, sum),
        Source::Flat(source, sum) => (4, &b""[..], source, None, sum),
    };
    let (references, names) = (texts(references), texts(kept.unwrap_or(&[])));
    let object = Object {
        kind,
        is_filtered: kept.is_some() as u32,
        path: Text::new(path),
        text: Text::new(text),
        source: Text::new(source),
        reference_count: references.len(),
        references: references.as_ptr(),
        kept_count: names.len(),
        kept: names.as_ptr(),
        is_early: is_early as u32,
        masked_kind,
        source_size: sum.map_or(0, |(_, size)| size),
        source_hash: Text::new(sum.as_ref().map_or(&[], |(hash, _)| hash)),
        masked: Text::new(masked),
    };
    let mut answers: Vec<Vec<u8>> = Vec::new();
    now(desk::any(|host| (host.add)(host.own, &object, address(&mut answers), put_text)));
    match answers.pop() {
        None => Given::Good,
        Some(path) if path.is_empty() => Given::TooEarly,
        Some(path) => Given::Changed(path),
    }
}

/// Whether the host keeps bytes for later processes.
pub fn has_cache() -> bool {
    desk::has(|host| host.recall.is_some())
}

/// See `cache.rs`.
pub(crate) fn recall(key: &[u8; 32], offset: u64, to: &mut [u8]) -> usize {
    let (room, size) = (to.as_mut_ptr().cast(), to.len());
    let ask = |host: &Host| host.recall.map_or(0, |recall| recall(host.own, key.as_ptr(), offset, room, size));
    let count = if desk::is_copy() { desk::asking(ask) } else { desk::any(ask) };
    count.min(size)
}

/// The SHA-256 of a source that cannot have changed since the host learned it.
pub fn known_hash(source: &[u8], is_tree: bool) -> Option<[u8; 32]> {
    let mut hash = [0; 32];
    let kind = if is_tree { 3 } else { 4 };
    let is_known =
        desk::any(|host| host.known.map_or(0, |known| known(host.own, Text::new(source), kind, hash.as_mut_ptr())));
    (is_known != 0).then_some(hash)
}

/// What the system can still give to this process. `None`: nobody knows it.
pub fn memory() -> Option<Memory> {
    let mut memory = Memory::default();
    let ask = |host: &Host| host.memory.map(|ask| ask(host.own, &mut memory));
    desk::at_once(ask).filter(|()| memory.free != u64::MAX)?;
    Some(memory)
}

/// Says that the evaluation needs an object that was early.
pub fn need(path: &[u8]) {
    desk::any(|host| (host.need)(host.own, Text::new(path)))
}

/// What only the asking thread can call: in `there`, or in one of `Functions` that says so. What an answer points to stays until
/// the next call of `force`, `call`, `builtin` or `realise`.
pub mod asking {
    use std::ffi::c_void;

    use super::layout::{Failure, Message, MessageKind, Put, Ref, Text, Trace, Value};
    use super::{address, desk, now, put_text};
    use crate::cache::Write;

    /// The value, or the number of an error of the host.
    pub type Answer = Result<Value, u64>;

    fn answer(ask: impl FnOnce(&mut Value) -> u64) -> Answer {
        let mut value = Value::default();
        match now(ask(&mut value)) {
            0 => Ok(value),
            number => Err(number),
        }
    }

    pub fn force(id: u64, pos: u64, depth: u32) -> Answer {
        answer(|out| desk::asking(|host| (host.values.force)(host.own, id, pos, depth, out)))
    }

    pub fn call(id: u64, argument: Ref, pos: u64, depth: u32) -> Answer {
        answer(|out| desk::asking(|host| (host.values.call)(host.own, id, &argument, pos, depth, out)))
    }

    pub fn builtin(name: &str, arguments: &[Ref], pos: u64, depth: u32) -> Answer {
        let (name, at, count) = (Text::new(name.as_bytes()), arguments.as_ptr(), arguments.len());
        answer(|out| desk::asking(|host| (host.builtin)(host.own, name, pos, at, count, depth, out)))
    }

    /// The text with the paths of the outputs.
    pub fn realise(text: &[u8], contexts: &[Vec<u8>]) -> Result<Vec<u8>, u64> {
        let contexts: Vec<Text> = contexts.iter().map(|text| Text::new(text)).collect();
        let mut out: Vec<Vec<u8>> = Vec::new();
        let (at, count, to) = (contexts.as_ptr(), contexts.len(), address(&mut out));
        match now(desk::asking(|host| (host.realise)(host.own, Text::new(text), at, count, to, put_text))) {
            0 => Ok(out.pop().unwrap_or_default()),
            number => Err(number),
        }
    }

    /// This side has no use for these values and errors any more.
    pub fn release(values: &[u64], errors: &[u64]) {
        desk::asking(|host| {
            if let Some(release) = host.values.release {
                release(host.own, values.as_ptr(), values.len(), errors.as_ptr(), errors.len());
            }
        });
    }

    /// See `cache.rs`.
    pub(crate) fn keep(key: &[u8; 32], mut write: &mut Write) {
        extern "C" fn write_parts(from: *mut c_void, to: *mut c_void, put: Put) -> i32 {
            // SAFETY: the host calls it only while `keep` waits, or in a copy of the process that was made then.
            let write = unsafe { &mut *from.cast::<&mut Write>() };
            let is_whole = desk::on_this_thread(|| write(&mut |part| put(to, Text::new(part))));
            if is_whole == Some(true) { 0 } else { 1 }
        }
        desk::asking(|host| {
            if let Some(keep) = host.keep {
                keep(host.own, key.as_ptr(), address(&mut write), write_parts)
            }
        })
    }

    /// An `ec_state`.
    pub fn look(id: u64) -> i32 {
        desk::asking(|host| (host.values.look)(host.own, id))
    }

    pub fn name(name: u32) -> Vec<u8> {
        let text = desk::asking(|host| (host.values.name)(host.own, name));
        // SAFETY: the name stays until the end.
        unsafe { text.bytes() }.to_vec()
    }

    pub fn error(number: u64) -> Failure {
        let mut out = Failure::default();
        desk::asking(|host| (host.values.error)(host.own, number, &mut out));
        out
    }

    pub fn message(kind: MessageKind, text: &[u8], pos: u64, traces: &[Trace]) {
        let (kind, text) = (kind as u32, Text::new(text));
        let (trace_count, traces) = (traces.len(), traces.as_ptr());
        let message = Message { kind, zero: 0, text, pos, trace_count, traces };
        desk::asking(|host| (host.message)(host.own, &message))
    }

    /// The file, the line and the column of a place of the host.
    pub fn place(pos: u64) -> Option<(Vec<u8>, u32, u32)> {
        let (mut path, mut line, mut column): (Vec<Vec<u8>>, u32, u32) = (Vec::new(), 0, 0);
        desk::asking(|host| (host.place)(host.own, pos, address(&mut path), put_text, &mut line, &mut column));
        Some((path.pop()?, line, column))
    }
}

#[cfg(test)]
mod tests {
    use super::leaves;

    #[test]
    fn paths_that_go_up() {
        for path in ["/..", "/../b", "/a/..", "/a/../b", "/a/b/../..", "//../"] {
            assert!(leaves(path.as_bytes()), "{path}");
        }
        for path in ["", "/", "/a", "/..a/b", "/a../b", "/a/...", "/a/.b/.", "/a/b..c"] {
            assert!(!leaves(path.as_bytes()), "{path}");
        }
    }
}
