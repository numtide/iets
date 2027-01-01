//! Lines on stderr, as the logger of Nix writes them.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

use super::width::first_char;
use crate::pos::Pos;

const ESCAPE: u8 = 0x1b;

thread_local! {
    /// How many `quietly` are active.
    static MUTED: Cell<u32> = const { Cell::new(0) };
}

/// A message of the evaluation. `Vm::say` prints it, or a host.
#[derive(Clone, Copy)]
pub(crate) enum Message<'m> {
    /// `builtins.trace`
    Trace(&'m [u8]),
    /// `builtins.warn`
    Evaluation(&'m [u8]),
    Warning(&'m [u8], Option<Pos>),
    /// A warning after a line about what the evaluator did.
    WarningWhile(&'m [u8], &'m [u8], Option<Pos>),
    /// A warning that has no position and no other form.
    Plain(&'m str),
}

/// A message of a helper. See `early.rs`.
pub(crate) enum Kept {
    Trace(Vec<u8>),
    Evaluation(Vec<u8>),
    Warning(Vec<u8>, Option<Pos>),
    WarningWhile(Vec<u8>, Vec<u8>, Option<Pos>),
    Plain(String),
}

impl Message<'_> {
    pub(crate) fn keep(self) -> Kept {
        match self {
            Message::Trace(text) => Kept::Trace(text.to_vec()),
            Message::Evaluation(text) => Kept::Evaluation(text.to_vec()),
            Message::Warning(text, at) => Kept::Warning(text.to_vec(), at),
            Message::WarningWhile(doing, text, at) => Kept::WarningWhile(doing.to_vec(), text.to_vec(), at),
            Message::Plain(text) => Kept::Plain(text.to_string()),
        }
    }
}

impl Kept {
    pub(crate) fn bytes(&self) -> usize {
        match self {
            Kept::Trace(text) | Kept::Evaluation(text) | Kept::Warning(text, _) => text.len(),
            Kept::WarningWhile(doing, text, _) => doing.len() + text.len(),
            Kept::Plain(text) => text.len(),
        }
    }

    pub(crate) fn message(&self) -> Message<'_> {
        match self {
            Kept::Trace(text) => Message::Trace(text),
            Kept::Evaluation(text) => Message::Evaluation(text),
            Kept::Warning(text, at) => Message::Warning(text, *at),
            Kept::WarningWhile(doing, text, at) => Message::WarningWhile(doing, text, *at),
            Kept::Plain(text) => Message::Plain(text),
        }
    }
}

/// Drops the lines of `run` in this thread. This is for something that Nix does not evaluate at this time, or that the program
/// evaluates a second time.
pub fn quietly<T>(run: impl FnOnce() -> T) -> T {
    MUTED.set(MUTED.get() + 1);
    let result = run();
    MUTED.set(MUTED.get() - 1);
    result
}

/// Prints the lines of `run`, if only one `quietly` is active: that of the second pass.
pub(crate) fn aloud<T>(run: impl FnOnce() -> T) -> T {
    let muted = MUTED.get();
    if muted == 1 {
        MUTED.set(0);
    }
    let result = run();
    MUTED.set(muted);
    result
}

pub(crate) fn is_muted() -> bool {
    MUTED.get() > 0
}

/// `Verbosity` in N/../libutil/include/nix/util/logging.hh.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum Level {
    Error,
    Warning,
    Notice,
    Info,
    Talkative,
    Chatty,
    Debug,
    Vomit,
}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);

/// Whether the command wants messages of this level. It always wants those of `Level::Error`.
pub fn shows(level: Level) -> bool {
    level as u8 <= LEVEL.load(Relaxed)
}

pub fn set_level(level: Level) {
    LEVEL.store(level as u8, Relaxed);
}

pub fn show_more() {
    LEVEL.store((LEVEL.load(Relaxed) + 1).min(Level::Vomit as u8), Relaxed);
}

pub fn show_less() {
    LEVEL.store(LEVEL.load(Relaxed).saturating_sub(1), Relaxed);
}

/// The messages of this command, as hashes. The program can evaluate a command a second time.
static MESSAGES: Mutex<Messages> = Mutex::new(Messages { now: Vec::new(), before: BTreeMap::new() });

struct Messages {
    now: Vec<u64>,
    /// How often the evaluations before wrote each message that this one did not repeat yet.
    before: BTreeMap<u64, u32>,
}

impl Messages {
    fn start_again(&mut self) {
        for message in std::mem::take(&mut self.now) {
            *self.before.entry(message).or_default() += 1;
        }
    }

    /// False if an evaluation before this one wrote the message.
    fn is_new(&mut self, message: u64) -> bool {
        self.now.push(message);
        match self.before.get_mut(&message) {
            Some(count) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => true,
        }
    }
}

/// Starts another evaluation of the same command. It writes no message that those before wrote already.
pub fn start_again() {
    MESSAGES.lock().expect("no panic while it was locked").start_again();
}

/// How many messages this evaluation gave.
pub(crate) fn count() -> usize {
    MESSAGES.lock().expect("no panic while it was locked").now.len()
}

/// Writes whole lines. Nobody can use an error of this write.
pub fn write(message: &[u8]) {
    if is_muted() {
        return;
    }
    let mut hasher = DefaultHasher::new();
    message.hash(&mut hasher);
    let mut messages = MESSAGES.lock().expect("no panic while it was locked");
    if messages.is_new(hasher.finish()) {
        let _ = std::io::stderr().write_all(message);
    }
}

/// As `log`, for a warning.
pub fn log_warning(text: &[u8]) {
    if shows(Level::Warning) {
        log(text);
    }
}

/// Writes `text` and the end of the line.
pub fn log(text: &[u8]) {
    let mut line = filtered(text);
    line.push(b'\n');
    write(&line);
}

/// A warning with the text of an expression. The lines after the first one start below its text.
pub fn warn(text: &[u8]) {
    let prefix = b"evaluation warning: ";
    let shown = without_space_at_end(text);
    if text.starts_with(b"\n") {
        return log_warning(&[&prefix[..prefix.len() - 1], shown].concat());
    }
    let mut out = Vec::new();
    for (i, line) in shown.split(|&c| c == b'\n').enumerate().filter(|_| !shown.is_empty()) {
        let start = if i == 0 { &prefix[..] } else { &[b' '; 20] };
        out.extend_from_slice(if i == 0 { b"" } else { b"\n" });
        out.extend_from_slice(without_space_at_end(&[start, line].concat()));
    }
    log_warning(&out);
}

fn without_space_at_end(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|c| !b" \t\n\r".contains(c)).map_or(0, |last| last + 1);
    &text[..end]
}

/// Without escape sequences, and with spaces for tabs. The columns count from the start of the text, not of the line.
pub(crate) fn filtered(text: &[u8]) -> Vec<u8> {
    let (mut out, mut column, mut at) = (Vec::with_capacity(text.len() + 1), 0, 0);
    while let Some(&c) = text.get(at) {
        match c {
            ESCAPE => {
                at += escape_len(&text[at..]);
                continue;
            }
            b'\t' => {
                let spaces = 8 - column % 8;
                out.resize(out.len() + spaces, b' ');
                column += spaces;
            }
            b'\r' | 7 => {}
            _ => {
                let (columns, len) = first_char(&text[at..]);
                out.extend_from_slice(&text[at..at + len]);
                column += columns;
                at += len;
                continue;
            }
        }
        at += 1;
    }
    out
}

/// `text` starts with an escape character.
fn escape_len(text: &[u8]) -> usize {
    let count = |from: usize, is_part: fn(&u8) -> bool| text[from..].iter().take_while(|c| is_part(c)).count();
    let one = |at: usize, is_part: fn(&u8) -> bool| text.get(at).is_some_and(is_part) as usize;
    match text.get(1) {
        Some(b'[') => {
            let mut end = 2 + count(2, |c| (0x30..=0x3f).contains(c));
            end += count(end, |c| (0x20..=0x2f).contains(c));
            end + one(end, |c| (0x40..=0x7e).contains(c))
        }
        Some(b']') => {
            let end = 2 + count(2, |&c| c != ESCAPE && c != 7);
            match text.get(end) {
                None => end,
                Some(&ESCAPE) => end + 1 + one(end + 1, |&c| c == b'\\'),
                Some(_) => end + 1,
            }
        }
        _ => 1 + one(1, |c| (0x40..=0x5f).contains(c)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_comes_once_after_two_new_starts() {
        let mut messages = Messages { now: Vec::new(), before: BTreeMap::new() };
        assert!([1, 1, 2].iter().all(|&message| messages.is_new(message)));
        messages.start_again();
        assert!(!messages.is_new(1));
        messages.start_again();
        assert_eq!([1, 1, 2, 2, 1].map(|message| messages.is_new(message)), [false, false, false, true, true]);
    }

    #[test]
    fn filter() {
        for (text, expected) in [
            ("a\tb\n\tc", "a       b\n       c"),
            ("\t\t", "                "),
            ("é\tb", "é       b"),
            ("a\x1b[1;2mb\x1b[0", "ab"),
            ("a\x1b]8;;x\x1b\\b\x1b]8;;\x07c", "abc"),
            ("a\x1bMb\x1b", "ab"),
            ("a\r\n\x07", "a\n"),
        ] {
            assert_eq!(String::from_utf8_lossy(&filtered(text.as_bytes())), expected, "{text:?}");
        }
    }
}
