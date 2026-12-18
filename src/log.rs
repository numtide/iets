//! Everything a command says on stderr goes through here: Nix's plain text,
//! or with `--log-format internal-json` one `@nix {...}` line per message in
//! the format of logging.cc:JSONLogger, plus `code` and `hint` on an error
//! (docs/reference/errors.md). The `json-log-path` file gets every record in either
//! format.
//!
//! The state is a [`Log`], which a [`crate::session::Session`] owns: the
//! functions here act on the one this thread entered.

use crate::sys::net::UnixStream;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{self, SystemTime};
use std::{env, iter, mem};

use serde_json::{Value, json};
use unicode_width::UnicodeWidthChar;

use crate::cli::help;
use crate::display::{Display, Size, Term, Tty, visible_width};
use crate::progress::{Board, Mode};
use crate::session::Session;
use crate::sys;
use crate::sys::fs::{create_mode, is_socket};
use crate::{config, error};

/// Where one session's messages go and what it saw on the way.
#[derive(Default)]
pub struct Log {
    json: AtomicBool,
    show_trace: AtomicBool,
    /// Under one of Nix's names stderr holds what Nix prints and nothing else.
    classic: AtomicBool,
    json_log_path: OnceLock<String>,
    sink: OnceLock<Option<Mutex<Box<dyn Write + Send>>>>,
    sid: OnceLock<String>,
    next_activity: AtomicU64,
    // Evaluator diagnostics for which a command entry has no replay record.
    diagnostic_lines: AtomicU64,
    mismatches: Mutex<Vec<(String, String)>>,
    /// Mismatches a build reported, before `resolve_mismatches` says which of
    /// them are about a fixed-output derivation the client planned.
    pending: Mutex<Vec<(String, String)>>,
    want_mismatch: Mutex<Option<String>>,
    /// Where messages go. `None` writes nowhere: a library says nothing
    /// unless the host asked for it. `iets` points it at stderr.
    err: Mutex<Out>,
    pub progress: Board,
}

#[derive(Default)]
struct Out {
    w: Option<Box<dyn Write + Send>>,
    /// The terminal the live view is drawn on. `None` is stderr's.
    term: Option<Box<dyn Term>>,
    status: String,
    /// Lines under the output, redrawn in place: the build renderer's view.
    region: Vec<String>,
    /// Drawn while a terminal answers.
    display: Option<Display>,
    /// What was written without its newline, until it has one.
    partial: Vec<u8>,
    /// The cursor after what went out since the display went down, for a
    /// terminal that does not answer `cursor`.
    landed: Option<(usize, usize)>,
}

/// Where the cursor is after `bytes` went out from column 1 of `row`. A
/// last line that fills its row exactly leaves the cursor past the edge,
/// waiting to wrap, so `col` is `cols + 1`.
fn landing(bytes: &[u8], mut row: usize, (cols, rows): Size) -> (usize, usize) {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.split('\n').peekable();
    let mut col = 1;
    while let Some(line) = lines.next() {
        let w = visible_width(line.trim_end_matches('\r'));
        let wrapped = w.div_ceil(cols).saturating_sub(1);
        if lines.peek().is_some() {
            row += wrapped + 1;
        } else {
            row += wrapped;
            col = w - wrapped * cols + 1;
        }
    }
    (row.min(rows), col)
}

impl Out {
    fn term(&self) -> &dyn Term {
        self.term.as_deref().unwrap_or(&Tty)
    }

    /// Output goes through the display while there is one.
    fn write(&mut self, bytes: &[u8]) {
        if self.display.is_none() {
            self.send(bytes);
            self.sync();
            return;
        }
        self.partial.extend_from_slice(bytes);
        let Some(end) = self.partial.iter().rposition(|b| *b == b'\n') else {
            return;
        };
        let rest = self.partial.split_off(end + 1);
        let done = String::from_utf8_lossy(&mem::replace(&mut self.partial, rest)).into_owned();
        let lines: Vec<String> = done
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect();
        self.paint(&lines);
    }

    fn send(&mut self, bytes: &[u8]) {
        if let Some(w) = self.w.as_mut() {
            let _ = w.write_all(bytes);
            let _ = w.flush();
        }
    }

    /// The lines under the output: the region, then the status line.
    fn live(&self) -> Vec<String> {
        let status = Some(&self.status).filter(|s| !s.is_empty());
        self.region.iter().chain(status).cloned().collect()
    }

    /// Brings the display in line with what is to be shown: starts it, ends it
    /// or redraws it. A new size redraws it too.
    fn sync(&mut self) {
        let landed = self.landed.take();
        if self.w.is_none() || (self.region.is_empty() && self.status.is_empty()) {
            return self.close();
        }
        let size = self.term().size();
        match (size, self.display.is_some()) {
            (Some(_), true) => self.paint(&[]),
            (Some((_, rows)), false) => {
                let (row, col) = self.term().cursor().or(landed).unwrap_or((rows, 1));
                // a line somebody has not ended must not be drawn over
                let origin = match col {
                    1 => row,
                    _ => {
                        self.send(b"\n");
                        (row + 1).min(rows)
                    }
                };
                self.display = Some(Display::new(origin));
                self.paint(&[]);
            }
            (None, true) => self.close(),
            (None, false) => {}
        }
    }

    fn paint(&mut self, output: &[String]) {
        let live = self.live();
        let (Some(size), Some(display)) = (self.term().size(), self.display.as_mut()) else {
            return self.close();
        };
        let frame = display.frame(size, output, &live);
        let top = display.top();
        self.send(frame.as_bytes());
        self.term().guard(top);
    }

    fn close(&mut self) {
        let Some(display) = self.display.take() else {
            return;
        };
        let mut bytes = display.close().into_bytes();
        bytes.extend(mem::take(&mut self.partial));
        self.send(&bytes);
        self.term().guard(0);
    }
}

impl Log {
    pub(crate) fn diagnostic_lines(&self) -> u64 {
        self.diagnostic_lines.load(Ordering::Relaxed)
    }

    /// Sends every message to `w`.
    pub fn write_to(&self, w: Box<dyn Write + Send>) {
        self.writer().w = Some(w);
    }

    fn writer(&self) -> MutexGuard<'_, Out> {
        self.err.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The status line under the output; empty takes it down.
    pub fn set_status(&self, line: String) {
        let mut o = self.writer();
        if o.status != line {
            o.status = line;
            o.sync();
        }
    }

    /// The lines above the status line that are redrawn in place. Empty takes
    /// them down.
    pub fn set_region(&self, lines: Vec<String>) {
        let mut o = self.writer();
        o.region = lines;
        o.sync();
    }

    /// Runs `write`, which puts `bytes` on the display's terminal without
    /// going through it: stdout on the same tty. The display goes down first
    /// and comes back under the bytes, as at its start.
    pub fn with_display_down<T>(&self, bytes: &[u8], write: impl FnOnce() -> T) -> T {
        let mut o = self.writer();
        let top = o.display.as_ref().map(Display::top);
        let mut went = o.partial.clone();
        o.close();
        let r = write();
        if let Some(top) = top
            && let Some(size) = o.term().size()
        {
            went.extend_from_slice(bytes);
            o.landed = Some(landing(&went, top, size));
        }
        o.sync();
        r
    }

    /// What `iets` itself does, and what a host that wants Nix's own
    /// behaviour does.
    pub fn write_to_stderr(&self) {
        self.write_to(Box::new(io::stderr()));
    }

    /// `bytes` as they are, for output a caller already formatted.
    pub fn err(&self, bytes: &[u8]) {
        self.writer().write(bytes);
    }

    /// One line, in place of `eprintln!`.
    pub fn errln(&self, text: &str) {
        self.writer().write(format!("{text}\n").as_bytes());
    }
}

fn cur() -> Arc<Session> {
    Session::current()
}

/// A `Write` onto this thread's session log, for code that must own its
/// destination: the build renderer takes a `Box<dyn Write + Send>`.
pub struct SessionOut(Arc<Session>);

impl Default for SessionOut {
    fn default() -> SessionOut {
        SessionOut(cur())
    }
}

impl Write for SessionOut {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.log.err(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// `--log-format F`, loggers.cc:parseLogFormat. Every format but
/// `internal-json` is plain text here.
pub fn set_format(f: &str) -> Result<(), String> {
    let s = cur();
    match f {
        "raw" | "raw-with-logs" => {
            s.log.json.store(false, Ordering::Relaxed);
            s.log.progress.set_mode(Mode::Lines);
        }
        "bar" | "bar-with-logs" => {
            s.log.json.store(false, Ordering::Relaxed);
            s.log.progress.set_mode(Mode::Bar);
        }
        "internal-json" => s.log.json.store(true, Ordering::Relaxed),
        _ => return Err(format!("option 'log-format' has an invalid value '{f}'")),
    }
    Ok(())
}

pub fn json() -> bool {
    cur().log.json.load(Ordering::Relaxed)
}

/// `--show-trace`: the text shows every frame of the trace, and a record
/// carries the trace only then, as in Nix.
pub fn set_show_trace() {
    cur().log.show_trace.store(true, Ordering::Relaxed);
}

pub fn show_trace() -> bool {
    cur().log.show_trace.load(Ordering::Relaxed)
}

/// This process answers to one of Nix's names (`cli::classic::dispatch`).
pub fn set_classic() {
    cur().log.classic.store(true, Ordering::Relaxed);
}

/// Whether this process answers to one of Nix's names.
pub fn classic() -> bool {
    cur().log.classic.load(Ordering::Relaxed)
}

/// `json-log-path` from the command line; it wins over nix.conf. Set it
/// before the first line goes out.
pub fn set_json_log_path(path: String) {
    let _ = cur().log.json_log_path.set(path);
}

/// `sid`, the session of every record: `IETS_SESSION_ID` when a parent
/// iets or the user set it, else a UUIDv7 made for this one. The
/// `eval-jobs` workers get their parent's, so one run's records share one
/// id (docs/reference/errors.md).
pub fn session_id() -> String {
    cur().log.sid().to_string()
}

impl Log {
    fn sid(&self) -> &str {
        self.sid.get_or_init(|| {
            env::var("IETS_SESSION_ID")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| uuid_v7(SystemTime::now()))
        })
    }
}

/// RFC 9562 version 7: 48 bits of Unix milliseconds, then random bits.
fn uuid_v7(now: SystemTime) -> String {
    let ms = now
        .duration_since(time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut b = [0u8; 16];
    b[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    sys::random(&mut b[6..]);
    b[6] = 0x70 | (b[6] & 0x0f);
    b[8] = 0x80 | (b[8] & 0x3f);
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

impl Log {
    /// A record as it goes out, with its `sid`.
    fn wire(&self, v: &Value) -> String {
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() {
            o.insert("sid".into(), self.sid().into());
        }
        v.to_string()
    }

    /// logging.cc:applyJSONLogger: a copy of `v`, without the `@nix ` prefix,
    /// to the `json-log-path` file or unix socket. A path that does not open
    /// is reported once and ignored, as Nix does.
    fn tee(&self, v: &Value) {
        if let Some(w) = self.sink() {
            let mut w = w.lock().unwrap_or_else(|e| e.into_inner());
            let _ = writeln!(w, "{}", self.wire(v));
        }
    }

    fn sink(&self) -> Option<&Mutex<Box<dyn Write + Send>>> {
        // Config::read, not load: a warning would re-enter this get_or_init
        self.sink
            .get_or_init(|| {
                let path = self.json_log_path.get().cloned().or_else(|| {
                    let c = config::Config::read(&[]).ok()?;
                    c.str("json-log-path").map(str::to_string)
                })?;
                match open_sink(Path::new(&path)) {
                    Ok(w) => Some(Mutex::new(w)),
                    Err(e) => {
                        let e = error::io_text(&e);
                        self.errln(&format!(
                            "error (ignored): opening log file \"{path}\": {e}"
                        ));
                        None
                    }
                }
            })
            .as_ref()
    }
}

pub(crate) fn open_sink(path: &Path) -> io::Result<Box<dyn Write + Send>> {
    if fs::metadata(path).is_ok_and(|m| is_socket(&m)) {
        return Ok(Box::new(UnixStream::connect(path)?));
    }
    let f = create_mode(OpenOptions::new().create(true).append(true), 0o644).open(path)?;
    Ok(Box::new(f))
}

impl Log {
    /// One record: `v` under internal-json, else `text` if any.
    fn out(&self, v: &Value, text: Option<&str>) {
        if self.json.load(Ordering::Relaxed) {
            self.errln(&format!("@nix {}", self.wire(v)));
        } else if let Some(t) = text {
            self.errln(&filter_ansi(t, !stderr_is_tty()));
        }
        self.tee(v);
    }
}

fn out(v: &Value, text: Option<&str>) {
    cur().log.out(v, text);
}

/// error.hh:Verbosity, and logging.hh:ActivityType and ResultType, the ones
/// iets emits itself.
pub const LVL_ERROR: u64 = 0;
pub const LVL_INFO: u64 = 3;
pub const LVL_TALKATIVE: u64 = 4;
pub const ACT_UNKNOWN: u64 = 0;
pub const ACT_COPY_PATH: u64 = 100;
pub const ACT_FILE_TRANSFER: u64 = 101;
pub const ACT_REALISE: u64 = 102;
pub const ACT_COPY_PATHS: u64 = 103;
pub const ACT_BUILDS: u64 = 104;
pub const ACT_BUILD: u64 = 105;
pub const ACT_SUBSTITUTE: u64 = 108;
pub const ACT_QUERY_PATH_INFO: u64 = 109;
pub const ACT_FETCH_TREE: u64 = 112;
pub const RES_BUILD_LOG_LINE: u64 = 101;
pub const RES_SET_PHASE: u64 = 104;
pub const RES_PROGRESS: u64 = 105;

/// Whether activity records go anywhere, so nobody builds one for nothing.
pub fn activities() -> bool {
    let s = cur();
    records(&s) || drawn(&s)
}

fn records(s: &Session) -> bool {
    s.log.json.load(Ordering::Relaxed) || s.log.sink().is_some()
}

/// Not under internal-json: its records carry the progress.
fn drawn(s: &Session) -> bool {
    s.log.progress.mode() != Mode::Off && !s.log.json.load(Ordering::Relaxed)
}

/// loggers.cc:makeDefaultLogger, unless `--log-format` chose.
pub fn show_progress() {
    let s = cur();
    if s.log.progress.mode() != Mode::Off {
        return;
    }
    s.log.progress.set_mode(match interactive() {
        true => Mode::Bar,
        false => Mode::Lines,
    });
}

/// logging.cc:Activity: the pid in the high half, a counter below.
pub fn activity_id() -> u64 {
    cur().log.next_activity.fetch_add(1, Ordering::Relaxed) + (u64::from(sys::process::id()) << 32)
}

fn fields(mut v: Value, f: Vec<Value>) -> Value {
    if !f.is_empty() {
        v["fields"] = f.into();
    }
    v
}

fn start_record(id: u64, level: u64, ty: u64, text: &str, f: Vec<Value>, parent: u64) -> Value {
    let v = json!({"action": "start", "id": id, "level": level, "parent": parent, "text": text, "type": ty});
    fields(v, f)
}

fn result_record(id: u64, ty: u64, f: Vec<Value>) -> Value {
    fields(json!({"action": "result", "id": id, "type": ty}), f)
}

/// logging.cc:JSONLogger::startActivity.
pub fn start(id: u64, level: u64, ty: u64, text: &str, f: Vec<Value>, parent: u64) {
    let s = cur();
    if drawn(&s)
        && let Some(line) = s.log.progress.start(id, level, ty, text, parent)
    {
        s.log.errln(&line);
    }
    if records(&s) {
        s.log
            .out(&start_record(id, level, ty, text, f, parent), None);
    }
}

/// logging.cc:JSONLogger::stopActivity.
pub fn stop(id: u64) {
    let s = cur();
    if drawn(&s) && s.log.progress.stop(id) {
        s.log.set_status(String::new());
    }
    if records(&s) {
        s.log.out(&json!({"action": "stop", "id": id}), None);
    }
}

/// logging.cc:JSONLogger::result.
pub fn result(id: u64, ty: u64, f: Vec<Value>) {
    let s = cur();
    if drawn(&s) {
        s.log.progress.result(id, ty, &f);
    }
    if records(&s) {
        s.log.out(&result_record(id, ty, f), None);
    }
}

/// An activity of iets's own; it stops when dropped.
pub struct Activity(pub u64);

impl Activity {
    pub fn new(level: u64, ty: u64, text: &str, f: Vec<Value>) -> Activity {
        Activity::under(0, level, ty, text, f)
    }

    pub fn under(parent: u64, level: u64, ty: u64, text: &str, f: Vec<Value>) -> Activity {
        let id = activity_id();
        start(id, level, ty, text, f, parent);
        Activity(id)
    }

    pub fn result(&self, ty: u64, f: Vec<Value>) {
        result(self.0, ty, f);
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        stop(self.0);
    }
}

/// `text` as it goes to stderr, without the newline: itself, or a `msg`
/// record at the verbosity its prefix implies.
pub fn format(text: &str) -> String {
    // the daemon's own messages arrive coloured, and the prefix is what says
    // how severe they are
    let plain = strip_ansi(text);
    let level = if plain.starts_with("error:") || plain.starts_with("trace:") {
        0
    } else if plain.starts_with("warning:") || plain.starts_with("evaluation warning:") {
        1
    } else {
        3
    };
    let v = json!({"action": "msg", "level": level, "msg": text});
    cur().log.render(&v, text)
}

impl Log {
    /// `v` as an `@nix` line under internal-json, else `text`; either way
    /// the `json-log-path` file gets the record.
    fn render(&self, v: &Value, text: &str) -> String {
        self.tee(v);
        if self.json.load(Ordering::Relaxed) {
            format!("@nix {}", self.wire(v))
        } else {
            text.to_string()
        }
    }
}

/// logging.cc:JSONLogger::log: `text` at `level`, whatever its prefix.
pub fn msg(level: u8, text: &str) {
    out(
        &json!({"action": "msg", "level": level, "msg": text}),
        Some(text),
    );
}

/// A line that is not an error record.
pub fn line(text: &str) {
    cur().log.diagnostic_lines.fetch_add(1, Ordering::Relaxed);
    evaluation_message(text);
}

/// A line that a cache hit may drop, so it does not block the cache write.
pub(crate) fn evaluation_message(text: &str) {
    cur().log.errln(&on_stderr(&format(text)));
}

fn stderr_is_tty() -> bool {
    io::stderr().is_terminal()
}

/// A terminal that takes cursor movement. `TERM=dumb` is one that does not.
pub fn interactive() -> bool {
    stderr_is_tty() && env::var("TERM").is_ok_and(|t| t != "dumb")
}

/// Colour goes to a terminal that wants it.
pub fn color() -> bool {
    interactive() && env::var_os("NO_COLOR").is_none() && !json()
}

/// logging.cc:SimpleLogger::log filters every line it writes; an
/// internal-json record keeps the bytes it was given.
pub fn on_stderr(text: &str) -> String {
    match json() {
        true => text.to_string(),
        false => filter_ansi(text, !stderr_is_tty()),
    }
}

/// A lint warning, `warning: [NAME] MSG` and maybe `\n  at POS`: the form
/// that goes to stderr, and the record that a cache entry keeps.
pub fn lint(text: &str, site: Option<Site>) -> (String, String) {
    let rest = text.strip_prefix("warning: ").unwrap_or(text);
    let (raw, pos) = match rest.split_once("\n  at ") {
        Some((raw, pos)) => (raw, Some(pos.to_string())),
        None => (rest, None),
    };
    let r = Report {
        level: 1,
        pos,
        site,
        ..Report::new("lint", raw)
    };
    let v = r.record(text);
    (cur().log.render(&v, text), v.to_string())
}

/// The warnings a cache entry recorded, one record on each line, as `lint`
/// puts them out.
pub fn replay_lints(bytes: &[u8]) -> Vec<u8> {
    let s = cur();
    let mut out = String::new();
    for v in String::from_utf8_lossy(bytes)
        .lines()
        .map(serde_json::from_str::<Value>)
    {
        let Ok(v) = v else { continue };
        out.push_str(&s.log.render(&v, v["msg"].as_str().unwrap_or_default()));
        out.push('\n');
    }
    out.into_bytes()
}

/// A place in a file as byte offsets, and the text to put there. The site
/// of a lint finding and the hash that `fix-hashes` wrote have this one
/// shape (docs/reference/errors.md).
#[derive(Debug, Clone, PartialEq)]
pub struct Site {
    pub start: u64,
    /// The offset after the last byte.
    pub end: u64,
    /// The text that replaces those bytes, when the record has an edit.
    pub replacement: Option<String>,
}

/// Source lines around a position, as an error's text shows them.
#[derive(Debug, Clone, PartialEq)]
pub struct Excerpt {
    /// The number of the first of `lines`, from 1.
    pub first_line: u32,
    pub lines: Vec<String>,
    /// The marked line, as an index into `lines`, then the mark's column
    /// and length in characters.
    pub mark: (usize, usize, usize),
}

/// ANSI styles for an error's text, or none.
#[derive(Clone, Copy)]
struct Paint(bool);

impl Paint {
    const ERROR: &str = "\x1b[1;31m";
    const STRONG: &str = "\x1b[1m";
    const FAINT: &str = "\x1b[2m";

    fn on(self, style: &str, s: &str) -> String {
        match self.0 {
            true => format!("{style}{s}\x1b[0m"),
            false => s.to_string(),
        }
    }
}

impl Excerpt {
    /// Each line after its number, right-aligned in `width` columns after
    /// `lead`, and the mark under the marked line, followed by `after` when
    /// there is one.
    fn write(&self, s: &mut String, lead: &str, width: usize, after: Option<&str>, p: Paint) {
        let (at, col, len) = self.mark;
        for (i, l) in self.lines.iter().enumerate() {
            let n = self.first_line as usize + i;
            let gutter = p.on(Paint::FAINT, &format!("{n:>width$} │"));
            let _ = write!(s, "\n{lead}{gutter}");
            if !l.is_empty() {
                let _ = write!(s, " {l}");
            }
            if i == at {
                // a tab stays a tab, so the mark lines up under it; a wide
                // character takes two columns and a combining one none. A
                // tab inside the mark is as wide as it is printed: to the
                // next stop of 8 from the start of the line (`filter_ansi`)
                let stop = |x: usize| x + 8 - x % 8;
                let mut x = visible_width(lead) + width + 3;
                let mut chars = l.chars();
                let mut pad = String::new();
                for c in chars.by_ref().take(col) {
                    match c {
                        '\t' => {
                            pad.push('\t');
                            x = stop(x);
                        }
                        c => {
                            let w = c.width().unwrap_or(0);
                            pad.extend(iter::repeat_n(' ', w));
                            x += w;
                        }
                    }
                }
                let from = x;
                for c in chars.take(len) {
                    x = match c {
                        '\t' => stop(x),
                        c => x + c.width().unwrap_or(1),
                    };
                }
                let mark = p.on(Paint::ERROR, &"^".repeat((x - from).max(1)));
                let gutter = p.on(Paint::FAINT, &format!("{:width$} │", ""));
                let _ = write!(s, "\n{lead}{gutter} {pad}{mark}");
                if let Some(a) = after {
                    let _ = write!(s, " {a}");
                }
            }
        }
    }

    /// The columns its largest line number takes.
    fn width(&self) -> usize {
        (self.first_line as usize + self.lines.len().saturating_sub(1))
            .to_string()
            .len()
    }
}

/// One line of an error's trace.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceLine {
    pub msg: String,
    /// `file:line:col`, as `Report::pos`.
    pub pos: Option<String>,
    /// Where the lambda of a call is.
    pub defined: Option<String>,
    /// What the frame was doing: `context`, `call`, `call-site`, `builtin`,
    /// `attr`, `list`, `thunk`, `derivation` or `entry` (the command's
    /// input); or a line about other frames: `repeat` (the frames before
    /// it repeat), `cycle` (they form the cycle of an infinite recursion),
    /// `hidden` (frames left out here).
    pub kind: &'static str,
    /// One of its positions is in the project the command evaluated.
    pub in_project: bool,
    /// The source line at `pos`.
    pub excerpt: Option<Excerpt>,
    /// `pos` by the path the evaluator read, when that is another one.
    pub evaluated: Option<String>,
}

impl TraceLine {
    pub fn new(kind: &'static str, msg: impl Into<String>, pos: Option<String>) -> TraceLine {
        TraceLine {
            msg: msg.into(),
            pos,
            defined: None,
            kind,
            in_project: false,
            excerpt: None,
            evaluated: None,
        }
    }

    /// A line about other frames, without a number of its own.
    pub fn is_marker(&self) -> bool {
        matches!(self.kind, "repeat" | "cycle" | "hidden")
    }
}

/// One tree an error's positions name, under the name the text gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceLine {
    /// The directory, input or search path entry the positions name.
    pub label: String,
    /// The tree the evaluator read for it.
    pub evaluated: String,
    /// The reference it was fetched from.
    pub remote: Option<String>,
    /// Its files are in the input store, not on disk.
    pub held: bool,
}

/// What an error's report adds about the values it is about.
#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub msg: String,
    /// Where the value was defined, `file:line:col`.
    pub pos: Option<String>,
}

/// One error (or, at level 1, warning) for stderr.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// The stable code of docs/reference/errors.md.
    pub code: &'static str,
    pub level: u8,
    /// The message, without `error: `.
    pub raw: String,
    /// `file:line:col`, as Nix prints a position.
    pub pos: Option<String>,
    /// Innermost first.
    pub trace: Vec<TraceLine>,
    /// What to do about it. The text shows it for a usage or unsupported error only.
    pub hint: Option<String>,
    /// Where it is in the file as bytes, and the edit, when they are known.
    pub site: Option<Site>,
    /// The working directory, for an evaluation error: its text names a
    /// file below it as `./rest`. `None` keeps Nix's layout.
    pub cwd: Option<String>,
    /// Frames left out of `trace`, which `--show-trace` shows; a `hidden`
    /// line in `trace` stands for each run of them.
    pub hidden: usize,
    /// The source lines at `pos`.
    pub excerpt: Option<Excerpt>,
    /// `pos` by the path the evaluator read, when that is another one.
    pub evaluated: Option<String>,
    /// The trees the positions name, when a position names its file by
    /// another path than the one the evaluator read.
    pub sources: Vec<SourceLine>,
    /// The names closest to the one the error is about: a guess, so never
    /// a `hint`.
    pub suggestions: Vec<String>,
    pub notes: Vec<Note>,
}

impl Report {
    pub fn new(code: &'static str, raw: impl Into<String>) -> Report {
        Report {
            code,
            level: 0,
            raw: raw.into(),
            pos: None,
            trace: Vec::new(),
            hint: None,
            site: None,
            cwd: None,
            hidden: 0,
            excerpt: None,
            evaluated: None,
            sources: Vec::new(),
            suggestions: Vec::new(),
            notes: Vec::new(),
        }
    }

    /// `did you mean 'a', 'b' or 'c'?`
    fn did_you_mean(&self) -> Option<String> {
        let q: Vec<String> = self.suggestions.iter().map(|n| format!("'{n}'")).collect();
        let names = match &q[..] {
            [] => return None,
            [rest @ .., last] if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
            _ => q.concat(),
        };
        Some(format!("did you mean {names}?"))
    }

    /// The text Nix-style commands print, without the last newline
    /// (docs/reference/errors.md).
    pub fn text(&self) -> String {
        self.render(Paint(false))
    }

    fn render(&self, p: Paint) -> String {
        let short = |p: &str| shorten(p, self.cwd.as_deref());
        let all = show_trace();
        let mut s = format!("{} {}", p.on(Paint::ERROR, "error:"), self.raw);
        if self.excerpt.is_some() {
            s.push('\n');
        }
        if let Some(at) = &self.pos {
            let indent = if self.cwd.is_some() { "  " } else { "       " };
            let _ = write!(s, "\n{indent}at {}", short(at));
        }
        if let Some(e) = self.evaluated.as_ref().filter(|_| all) {
            let _ = write!(
                s,
                "\n  {}",
                p.on(Paint::FAINT, &format!("evaluated as {e}"))
            );
        }
        let guess = self.did_you_mean();
        match &self.excerpt {
            Some(x) => x.write(&mut s, "", 6, guess.as_deref(), p),
            None => {
                if let Some(g) = &guess {
                    let _ = write!(s, "\n  {g}");
                }
            }
        }
        for n in &self.notes {
            let _ = write!(s, "\n  note: {}", n.msg);
            if let Some(at) = &n.pos {
                let _ = write!(s, ", defined at {}", short(at));
            }
        }
        if !self.trace.is_empty() {
            self.write_trace(&mut s, p, &short, all);
        }
        if !self.sources.is_empty() {
            let mut t = String::from("sources");
            let labels: Vec<String> = self.sources.iter().map(|t| short(&t.label)).collect();
            let w = labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);
            for (src, l) in self.sources.iter().zip(&labels) {
                let mut parts: Vec<String> = src.remote.iter().cloned().collect();
                parts.push(format!("evaluated as {}", src.evaluated));
                if src.held {
                    parts.push("held in the input store".into());
                }
                let _ = write!(t, "\n    {l:<w$}  {}", parts.join(", "));
            }
            let _ = write!(s, "\n\n  {}", p.on(Paint::FAINT, &t));
        }
        if let Some(h) = self
            .hint
            .as_ref()
            .filter(|_| matches!(self.code, "usage" | "unsupported"))
        {
            s.push('\n');
            s.push_str(h);
        }
        s
    }

    /// The trace as a rail that joins the frames, from the error out to
    /// the command: each frame numbered on the rail, what is known of it
    /// hanging under it, and a dotted stretch where frames were left out.
    fn write_trace(&self, s: &mut String, p: Paint, short: &dyn Fn(&str) -> String, all: bool) {
        let frames = self.trace.iter().filter(|t| !t.is_marker()).count();
        let w = frames.to_string().len();
        let last = self.trace.iter().rposition(|t| !t.is_marker());
        let rail = |glyph: &str| p.on(Paint::FAINT, glyph);
        s.push_str("\n\n  trace, from the error out to the command");
        let mut n = 0;
        for (i, t) in self.trace.iter().enumerate() {
            // past the last frame the rail has nothing left to join
            let on = last.is_some_and(|l| i < l);
            let line = rail(if on { "│" } else { " " });
            if t.is_marker() {
                let glyph = if t.kind == "hidden" {
                    rail("┆")
                } else {
                    line
                };
                let msg = p.on(Paint::FAINT, &t.msg);
                let _ = write!(s, "\n  {glyph} {:w$}  {msg}", "");
                continue;
            }
            n += 1;
            let glyph = match (n, on) {
                (1, true) => "┌",
                (1, false) => "─",
                (_, true) => "├",
                (_, false) => "└",
            };
            let num = p.on(Paint::STRONG, &format!("{n:>w$}"));
            let mut lines = t.msg.lines();
            let head = format!("  {} {num}  {}", rail(glyph), lines.next().unwrap_or(""));
            let _ = write!(s, "\n{}", head.trim_end());
            // what hangs under a frame starts under its message, on the rail
            let under = format!("  {line} {:w$}  ", "");
            for l in lines {
                match l.trim() {
                    "" => {
                        let _ = write!(s, "\n{}", under.trim_end());
                    }
                    l => {
                        let _ = write!(s, "\n{under}{l}");
                    }
                }
            }
            if let Some(at) = &t.pos {
                let _ = write!(s, "\n{under}  at {}", short(at));
            }
            // a call made where its lambda is says the place once
            if let Some(d) = t.defined.as_ref().filter(|d| t.pos.as_ref() != Some(*d)) {
                let _ = write!(s, "\n{under}  defined at {}", short(d));
            }
            if let Some(e) = t.evaluated.as_ref().filter(|_| all) {
                let e = p.on(Paint::FAINT, &format!("evaluated as {e}"));
                let _ = write!(s, "\n{under}  {e}");
            }
            if let Some(x) = &t.excerpt {
                x.write(s, &format!("{under}  "), x.width(), None, p);
            }
        }
        if self.hidden > 0 {
            let hint = "--show-trace shows every frame";
            let _ = write!(s, "\n  {}", p.on(Paint::FAINT, hint));
        }
    }

    /// logging.cc:JSONLogger::logEI; `text` is the `msg` field.
    pub fn record(&self, text: &str) -> Value {
        let mut v = json!({
            "action": "msg",
            "code": self.code,
            "level": self.level,
            "msg": text,
            "raw_msg": self.raw,
        });
        let o = v.as_object_mut().expect("an object");
        // Nix 2.36 gives the place of a missing attribute as a trace line
        // ("while evaluating the attribute"), and the error has none
        let no_pos = classic() && self.code == "missing-attr";
        o.extend(pos_fields(self.pos.as_deref().filter(|_| !no_pos)));
        if let Some(e) = self.evaluated.as_ref().filter(|_| !no_pos) {
            o.insert("evaluated".into(), e.as_str().into());
        }
        if let Some(h) = &self.hint {
            o.insert("hint".into(), h.as_str().into());
        }
        // byte offsets mean nothing without the file they are in
        if let Some(s) = self.site.as_ref().filter(|_| !no_pos) {
            o.insert("start".into(), s.start.into());
            o.insert("end".into(), s.end.into());
            if let Some(r) = &s.replacement {
                o.insert("replacement".into(), r.as_str().into());
            }
        }
        if show_trace() && !self.trace.is_empty() {
            let t = self.trace.iter().map(|t| {
                let mut f = serde_json::Map::from_iter(pos_fields(t.pos.as_deref()));
                f.insert("raw_msg".into(), t.msg.as_str().into());
                f.insert("kind".into(), t.kind.into());
                f.insert("in_project".into(), t.in_project.into());
                if let Some(d) = &t.defined {
                    f.insert("defined".into(), d.as_str().into());
                }
                if let Some(e) = &t.evaluated {
                    f.insert("evaluated".into(), e.as_str().into());
                }
                Value::Object(f)
            });
            o.insert("trace".into(), t.collect());
        }
        if !self.sources.is_empty() {
            let t = self.sources.iter().map(|t| {
                let mut f = serde_json::Map::new();
                f.insert("label".into(), t.label.as_str().into());
                f.insert("evaluated".into(), t.evaluated.as_str().into());
                if let Some(r) = &t.remote {
                    f.insert("remote".into(), r.as_str().into());
                }
                if t.held {
                    f.insert("held".into(), true.into());
                }
                Value::Object(f)
            });
            o.insert("sources".into(), t.collect());
        }
        if !self.suggestions.is_empty() {
            o.insert("suggestions".into(), self.suggestions.clone().into());
        }
        if !self.notes.is_empty() {
            let t = self.notes.iter().map(|n| {
                let mut f = serde_json::Map::from_iter(pos_fields(n.pos.as_deref()));
                f.insert("raw_msg".into(), n.msg.as_str().into());
                Value::Object(f)
            });
            o.insert("notes".into(), t.collect());
        }
        v
    }

    /// Prints the report and returns the exit code. Classic mode always
    /// uses 1, as Nix does. A terminal that wants colour gets it; the
    /// record's `msg` stays plain.
    pub fn emit(&self) -> i32 {
        let text = self.text();
        let painted = color().then(|| self.render(Paint(true)));
        out(
            &self.record(&text),
            Some(painted.as_deref().unwrap_or(&text)),
        );
        match self.code {
            _ if help::command().is_none() => 1,
            "usage" => 2,
            "unsupported" => 3,
            _ => 1,
        }
    }
}

/// logging.cc:to_json(Pos): the line and column come off the end of `pos`.
fn pos_fields(pos: Option<&str>) -> [(String, Value); 3] {
    let lc = pos.and_then(|p| {
        let (rest, col) = p.rsplit_once(':')?;
        let (_, line) = rest.rsplit_once(':')?;
        Some((line.parse::<u32>().ok()?, col.parse::<u32>().ok()?))
    });
    [
        ("line".into(), lc.map(|l| l.0).into()),
        ("column".into(), lc.map(|l| l.1).into()),
        ("file".into(), pos.into()),
    ]
}

/// `pos` with the working directory `cwd` as `.`: `./rest` below it.
pub fn shorten(pos: &str, cwd: Option<&str>) -> String {
    let rest = cwd
        .filter(|c| *c != "/")
        .and_then(|c| pos.strip_prefix(c))
        .filter(|r| r.is_empty() || r.starts_with('/'));
    match rest {
        Some(r) => format!(".{r}"),
        None => pos.to_string(),
    }
}

/// build-result.cc:failingExitStatus of one failed build, from its
/// worker-protocol status. The daemon sends a hash mismatch as
/// OutputRejected, so its message tells it apart.
pub fn build_exit(status: u64, msg: &str) -> i32 {
    match status {
        // 10 is DependencyFailed: a goal of the run failed, which is the same
        // flag Nix's worker sets for the build that failed itself
        3 | 4 | 10 => 100,
        8 => 101,
        5 if msg.contains(MISMATCH) => 102,
        12 => 104,
        _ => 1,
    }
}

/// failingExitStatus over several builds: the flags of the special codes
/// combine, any other failure is 1.
pub fn combine_exit(a: i32, b: i32) -> i32 {
    if a >= 100 && b >= 100 {
        a | b
    } else {
        a.max(b)
    }
}

/// What every fixed-output hash mismatch message starts with.
pub const MISMATCH: &str = "hash mismatch in fixed-output derivation";

/// The `specified` and `got` hashes of a fixed-output hash mismatch
/// message.
pub fn mismatch(raw: &str) -> Option<(String, String)> {
    let field = |k: &str| {
        raw.lines()
            .find_map(|l| l.trim().strip_prefix(k))
            .map(|h| h.trim().to_string())
    };
    Some((field("specified:")?, field("got:")?))
}

/// `iets prefetch` builds a derivation whose hash is wrong on purpose: a
/// mismatch of a derivation called `name` is its answer, not a failure.
pub fn want_mismatch(name: &str) {
    *cur()
        .log
        .want_mismatch
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(format!("-{name}.drv"));
}

/// Whether `text` is about the derivation `want_mismatch` named.
fn wanted(log: &Log, text: &str) -> bool {
    let want = log.want_mismatch.lock().unwrap_or_else(|e| e.into_inner());
    want.as_ref().is_some_and(|n| text.contains(n.as_str()))
}

/// The daemon reports a resolved derivation's mismatch as a line of its own,
/// not as the build's result, so the line is read here too. The resolved copy
/// has a drv path of its own, so only the pair of hashes carries over; that
/// is all `fix-hashes` and `prefetch` need.
///
/// The pair is only a candidate: `resolve_mismatches` keeps the ones that name
/// a fixed-output derivation of the plan. Anything can print this text.
pub fn note_mismatch(text: &str) {
    if text.contains(MISMATCH)
        && let Some(m) = mismatch(&strip_ansi(text))
    {
        push_mismatch(&cur().log, m);
    }
}

/// One `(specified, got)` pair, skipping one that is already there: a
/// mismatch can reach both paths that note one.
fn push_mismatch(log: &Log, m: (String, String)) {
    let mut v = log.pending.lock().unwrap_or_else(|e| e.into_inner());
    if !v.contains(&m) {
        v.push(m);
    }
}

/// Decides the candidates: `planned` says whether a `specified` hash is the
/// output hash of a fixed-output derivation the client is building. Nothing
/// else counts, because a build log and an evaluation can print the same
/// text, and `fix-hashes` writes the answer into a file of the user.
/// Returns how many were kept.
pub fn resolve_mismatches(planned: &dyn Fn(&str) -> bool) -> usize {
    let log = &cur().log;
    let candidates = mem::take(&mut *log.pending.lock().unwrap_or_else(|e| e.into_inner()));
    let mut kept = 0;
    let mut v = log.mismatches.lock().unwrap_or_else(|e| e.into_inner());
    for m in candidates {
        if planned(&m.0) {
            kept += 1;
            if !v.contains(&m) {
                v.push(m);
            }
        }
    }
    kept
}

/// The `(specified, got)` pairs of the hash mismatches reported since the
/// last call.
pub fn take_mismatches() -> Vec<(String, String)> {
    mem::take(
        &mut cur()
            .log
            .mismatches
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    )
}

/// `warning: RAW`, a level-1 record with its own code.
pub fn warning(code: &'static str, raw: String) {
    let text = format!("warning: {raw}");
    let r = Report {
        level: 1,
        ..Report::new(code, raw)
    };
    out(&r.record(&text), Some(&text));
}

/// What made a tracing-cache entry stale, as `re-evaluating: RAW`. Level 3:
/// nothing is wrong, and an edit invalidates an entry on every normal run
/// (docs/reference/errors.md). In classic mode only `json-log-path`
/// gets it: Nix invalidates its own evaluation cache without a word
/// (docs/reference/divergences.md).
pub fn invalidated(raw: String) {
    let text = format!("re-evaluating: {raw}");
    let r = Report {
        level: 3,
        ..Report::new("cache-invalidated", raw)
    };
    let s = cur();
    if s.log.classic.load(Ordering::Relaxed) {
        s.log.tee(&r.record(&text));
    } else {
        out(&r.record(&text), Some(&text));
    }
}

/// A hash that `fix-hashes` rewrote at `pos`, `file:line:col`, which is
/// byte `at` of the file before the edit.
pub fn fixed(pos: &str, at: usize, old: &str, new: &str) {
    let text = format!("fixed: {pos}: '{old}' is now '{new}'");
    out(&fixed_report(pos, at, old, new).record(&text), Some(&text));
}

fn fixed_report(pos: &str, at: usize, old: &str, new: &str) -> Report {
    Report {
        level: 3,
        pos: Some(pos.to_string()),
        site: Some(Site {
            start: at as u64,
            end: (at + old.len()) as u64,
            replacement: Some(new.to_string()),
        }),
        ..Report::new("hash-fixed", format!("'{old}' is now '{new}'"))
    }
}

/// A failed build as a record; `reason` is `status N: MSG` or a plain
/// message, `pos` where the derivation was defined.
fn build_report(pos: Option<String>, reason: &str, exit: i32) -> Report {
    let msg = match reason.split_once(": ") {
        Some((s, m)) if s.starts_with("status ") => m,
        _ => reason,
    };
    let raw = strip_ansi(msg);
    let (code, hint) = match mismatch(&raw) {
        Some((_, got)) if exit == 102 => (
            "hash-mismatch",
            Some(format!("set the expected hash to '{got}'")),
        ),
        _ => ("build-failed", None),
    };
    Report {
        pos,
        hint,
        ..Report::new(code, raw.trim_end())
    }
}

/// A failed build: its record under internal-json, else `text`, if any;
/// the renderer prints its own.
pub fn build_failed(pos: Option<String>, reason: &str, exit: i32, text: Option<&str>) {
    let r = build_report(pos, reason, exit);
    let s = cur();
    // the two hashes and what to do about them do not fit the renderer's
    // one-line verdict, and nix prints them
    let mut own = None;
    if r.code == "hash-mismatch"
        && let Some(m) = mismatch(&r.raw)
    {
        push_mismatch(&s.log, m);
        if wanted(&s.log, &r.raw) {
            return;
        }
        own = Some(match &r.hint {
            Some(h) => format!("{}\n       {h}", r.text()),
            None => r.text(),
        });
    }
    s.log.out(&r.record(&r.text()), text.or(own.as_deref()));
}

/// A build result's message as one line: its first line, and the two hashes
/// of a fixed-output mismatch, which say what to fix.
pub fn reason_line(raw: &str) -> String {
    let first = raw.lines().next().unwrap_or_default().trim_end();
    match mismatch(raw) {
        Some((specified, got)) => format!("{first} specified: {specified}, got: {got}"),
        None => first.to_string(),
    }
}

/// Scans a CSI sequence from the byte after `ESC [`: parameter bytes,
/// intermediate bytes, one final byte. Gives the index after it and the final
/// byte, 0 when there is none.
fn csi(b: &[u8], mut i: usize) -> (usize, u8) {
    while b.get(i).is_some_and(|c| (0x30..=0x3f).contains(c)) {
        i += 1;
    }
    while b.get(i).is_some_and(|c| (0x20..=0x2f).contains(c)) {
        i += 1;
    }
    match b.get(i) {
        Some(c) if (0x40..=0x7e).contains(c) => (i + 1, *c),
        _ => (i, 0),
    }
}

/// Text a peer sent, safe to print: no escape sequences and no control
/// characters, so it can neither move the cursor nor start a new line.
pub fn plain(s: &str) -> String {
    filter_ansi(s, true)
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

/// `s` without its ECMA-048 escape sequences.
pub fn strip_ansi(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != 0x1b {
            let start = i;
            while i < b.len() && b[i] != 0x1b {
                i += 1;
            }
            out.push_str(&String::from_utf8_lossy(&b[start..i]));
            continue;
        }
        i += 1;
        match b.get(i) {
            Some(b'[') => {
                (i, _) = csi(b, i + 1);
            }
            // 7-bit C1 Fe other than CSI
            Some(c) if (0x40..=0x5a).contains(c) || (0x5c..=0x5f).contains(c) => i += 1,
            _ => {}
        }
    }
    out
}

/// terminal.cc:eatEscape: the index after the escape sequence at `i`, and
/// the final byte of a CSI sequence, else 0.
fn eat_escape(b: &[u8], mut i: usize) -> (usize, u8) {
    i += 1;
    match b.get(i) {
        Some(b'[') => csi(b, i + 1),
        Some(b']') => {
            i += 1;
            while b.get(i).is_some_and(|c| *c != 0x1b && *c != 0x07) {
                i += 1;
            }
            if let Some(v) = b.get(i).copied() {
                i += 1;
                if v == 0x1b && b.get(i) == Some(&b'\\') {
                    i += 1;
                }
            }
            (i, 0)
        }
        Some(c) if (0x40..=0x5f).contains(c) => (i + 1, 0),
        _ => (i, 0),
    }
}

/// terminal.cc:stripANSIEscapes: `s` without the sequences that Nix reads
/// as an escape. A tab and a carriage return stay.
pub fn strip_escapes(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            0x1b => (i, _) = eat_escape(s, i),
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// terminal.cc:filterANSIEscapes, what every line Nix writes to stderr goes
/// through: only a colour sequence survives, and only when the reader is a
/// terminal. Cursor movement, a clear screen and an OSC string never do.
pub fn filter_ansi(s: &str, filter_all: bool) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    // the column the line being written has reached, counted up to
    // `counted` in `out`: the rest is counted only when a tab comes
    let (mut col, mut counted) = (0usize, 0usize);
    // every cut below falls before or after an ASCII byte (an escape, its
    // final byte, a tab, CR or BEL), never inside a character, so `s`
    // slices there as it is
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            0x1b => {
                let start = i;
                let last;
                (i, last) = eat_escape(b, i);
                if !filter_all && last == b'm' {
                    out.push_str(&s[start..i]);
                }
            }
            b'\t' => {
                i += 1;
                col += columns(&out[counted..]);
                let pad = 8 - col % 8;
                out.extend(iter::repeat_n(' ', pad));
                col += pad;
                counted = out.len();
            }
            b'\r' | 0x07 => i += 1,
            _ => {
                let start = i;
                while i < b.len() && !matches!(b[i], 0x1b | b'\t' | b'\r' | 0x07) {
                    i += 1;
                }
                let chunk = &s[start..i];
                if let Some(n) = chunk.rfind('\n') {
                    col = 0;
                    counted = out.len() + n + 1;
                }
                out.push_str(chunk);
            }
        }
    }
    out
}

/// The columns `s` takes on a terminal, as Nix's `widechar_wcwidth`
/// counts them: two for a wide character, none for a combining one or a
/// colour code.
fn columns(s: &str) -> usize {
    let mut n = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            n += c.width().unwrap_or(0);
        } else if chars.next() == Some('[') {
            for t in chars.by_ref() {
                if ('@'..='~').contains(&t) {
                    break;
                }
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use crate::display::Size;
    use crate::display::tests::Emu;

    /// A terminal of a given size, and the screen what is written shows.
    #[derive(Clone)]
    struct Screen {
        emu: Arc<Mutex<Emu>>,
        size: Arc<Mutex<Option<Size>>>,
        guards: Arc<Mutex<Vec<usize>>>,
        answers: Arc<AtomicBool>,
    }

    impl Write for Screen {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.emu.lock().unwrap().feed(&String::from_utf8_lossy(b));
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Term for Screen {
        fn size(&self) -> Option<Size> {
            *self.size.lock().unwrap()
        }
        fn cursor(&self) -> Option<(usize, usize)> {
            if !self.answers.load(Ordering::Relaxed) {
                return None;
            }
            let (row, col) = self.emu.lock().unwrap().cursor();
            Some((row + 1, col + 1))
        }
        fn guard(&self, top: usize) {
            self.guards.lock().unwrap().push(top);
        }
    }

    impl Screen {
        fn log(cols: usize, rows: usize) -> (Log, Screen) {
            let s = Screen {
                emu: Arc::new(Mutex::new(Emu::new(rows, cols))),
                size: Arc::new(Mutex::new(Some((cols, rows)))),
                guards: Arc::default(),
                answers: Arc::new(AtomicBool::new(true)),
            };
            let log = Log::default();
            log.write_to(Box::new(s.clone()));
            log.writer().term = Some(Box::new(s.clone()));
            (log, s)
        }

        fn rows(&self) -> Vec<String> {
            self.emu.lock().unwrap().rows()
        }

        fn resize(&self, cols: usize, rows: usize) {
            *self.size.lock().unwrap() = Some((cols, rows));
            self.emu.lock().unwrap().resize(rows, cols);
        }
    }

    #[test]
    fn a_region_stays_under_the_output_that_scrolls_above_it() {
        let (log, s) = Screen::log(40, 8);
        log.set_region(vec!["one".into(), "two".into()]);
        for i in 0..12 {
            log.errln(&format!("out {i}"));
        }
        let rows = s.rows();
        assert_eq!(
            rows[..6],
            (6..12).map(|i| format!("out {i}")).collect::<Vec<_>>()[..]
        );
        assert_eq!(rows[6..], ["one", "two"]);
        log.set_region(Vec::new());
        log.errln("end");
        let rows = s.rows();
        assert!(rows.iter().all(|r| r != "one" && r != "two"), "{rows:?}");
        assert!(rows.contains(&"end".to_string()), "{rows:?}");
        // nothing is left to clear on a signal
        assert_eq!(s.guards.lock().unwrap().last(), Some(&0));
    }

    /// `iets eval --raw` on a cache miss (#279): the value has no newline
    /// and lands on the region's top row. Without an answer to `cursor`
    /// the region starts on the bottom row, and the newline under the value
    /// scrolls the screen.
    #[rstest::rstest]
    fn stdout_under_the_region_stays_when_the_region_goes(
        #[values(true, false)] answers: bool,
        #[values("/nix/store/x-a.drv", "/nix/store/a-value-that-fills-the-row-xy")] value: &str,
    ) {
        let (log, mut s) = Screen::log(40, 8);
        s.answers.store(answers, Ordering::Relaxed);
        log.set_region(vec!["evaluating".into()]);
        log.with_display_down(value.as_bytes(), || s.write_all(value.as_bytes()))
            .unwrap();
        let rows = s.rows();
        let at = rows.iter().position(|r| r == value).expect("the value");
        assert_eq!(rows[at + 1], "evaluating", "{rows:?}");
        log.set_region(Vec::new());
        let rows = s.rows();
        assert_eq!(rows[at], value, "{rows:?}");
        assert!(!rows.contains(&"evaluating".to_string()), "{rows:?}");
    }

    #[test]
    fn a_landing_counts_rows_lines_and_wraps() {
        assert_eq!(landing(b"", 3, (10, 24)), (3, 1));
        assert_eq!(landing(b"abc", 3, (10, 24)), (3, 4));
        assert_eq!(landing(b"abc\n", 3, (10, 24)), (4, 1));
        assert_eq!(landing(b"abc\r\nde\n", 3, (10, 24)), (5, 1));
        assert_eq!(landing(b"0123456789abc", 3, (10, 24)), (4, 4));
        assert_eq!(landing(b"0123456789", 3, (10, 24)), (3, 11));
        assert_eq!(landing(b"0123456789\n", 3, (10, 24)), (4, 1));
        assert_eq!(landing(b"0123456789\nabc", 3, (10, 24)), (4, 4));
        assert_eq!(landing(b"a\nb\nc\n", 23, (10, 24)), (24, 1));
    }

    #[test]
    fn the_status_line_goes_under_the_region() {
        let (log, s) = Screen::log(40, 8);
        log.set_region(vec!["region".into()]);
        log.set_status("status".into());
        assert_eq!(s.rows()[..2], ["region", "status"]);
        log.set_status(String::new());
        assert_eq!(s.rows()[..2], ["region", ""]);
    }

    /// A shrinking terminal redraws what it damaged, and only once.
    #[test]
    fn a_resize_redraws_the_region_once() {
        let (log, s) = Screen::log(40, 10);
        log.set_region(vec!["HEADER".into(), "run".into()]);
        for i in 0..6 {
            log.errln(&format!("out {i}"));
        }
        s.resize(20, 6);
        log.set_region(vec!["HEADER".into(), "run".into()]);
        log.set_region(vec!["HEADER".into(), "run".into()]);
        let rows = s.rows();
        assert_eq!(
            rows.iter().filter(|r| *r == "HEADER").count(),
            1,
            "{rows:?}"
        );
        assert_eq!(rows[4..], ["HEADER", "run"]);
        assert_eq!(rows[3], "out 5");
    }

    #[test]
    fn a_half_line_waits_for_its_newline() {
        let (log, s) = Screen::log(40, 8);
        log.set_region(vec!["region".into()]);
        log.err(b"abc");
        assert!(s.rows().iter().all(|r| !r.contains("abc")));
        log.err(b"def\n");
        assert_eq!(s.rows()[0], "abcdef");
        log.set_region(Vec::new());
        assert_eq!(s.rows().iter().filter(|r| r.contains("abcdef")).count(), 1);
    }

    #[test]
    fn without_a_terminal_output_is_plain() {
        let (log, s) = Screen::log(40, 8);
        *s.size.lock().unwrap() = None;
        log.set_region(vec!["region".into()]);
        log.errln("plain");
        assert_eq!(s.rows()[0], "plain");
        assert!(s.rows().iter().all(|r| r != "region"));
    }

    #[test]
    fn escapes_go_and_a_tab_stays() {
        assert_eq!(
            strip_escapes(b"a\x1b[31mb\x1b[0m\tc\rd \x1b]8;;u\x07e\x1b]8;;\x1b\\ \x1bMf\x1b"),
            b"ab\tc\rd e f"
        );
    }

    #[test]
    fn ansi_stripping() {
        assert_eq!(strip_ansi("\x1b[1;32mgreen\x1b[0m"), "green");
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(plain("a\x1b[2Jb\n@nix {}\r"), "ab@nix {}");
        let link = "\x1b]8;;https://host\x1b\\build\x1b]8;;\x07";
        assert_eq!(plain(link), "build");
        // `]` is one of the 7-bit C1 Fe bytes, so it goes with the ESC
        assert_eq!(strip_ansi("a\x1b]0;titl"), "a0;titl");
    }

    #[test]
    fn record_is_nix_log_ei_plus_code_and_hint() {
        let r = Report {
            pos: Some("/a/b.nix:3:7".into()),
            trace: vec![TraceLine::new(
                "call",
                "while calling 'f'",
                Some("«string»:1:9".into()),
            )],
            hint: Some("did you mean 'abc'?".into()),
            cwd: Some("/a".into()),
            ..Report::new("missing-attr", "attribute 'abd' missing")
        };
        let text = r.text();
        assert_eq!(
            text,
            "error: attribute 'abd' missing\n  at ./b.nix:3:7\n\n  trace, from the error out to the command\n  ─ 1  while calling 'f'\n         at «string»:1:9"
        );
        let want = r#"{"action":"msg","code":"missing-attr","column":7,"file":"/a/b.nix:3:7","hint":"did you mean 'abc'?","level":0,"line":3,"msg":"error: attribute 'abd' missing\n  at ./b.nix:3:7\n\n  trace, from the error out to the command\n  ─ 1  while calling 'f'\n         at «string»:1:9","raw_msg":"attribute 'abd' missing"}"#;
        assert_eq!(r.record(&text).to_string(), want);
        let s = Session::new();
        let _entered = s.enter();
        s.log.show_trace.store(true, Ordering::Relaxed);
        let v = r.record(&text);
        let t = r#"[{"column":9,"file":"«string»:1:9","in_project":false,"kind":"call","line":1,"raw_msg":"while calling 'f'"}]"#;
        assert_eq!(v["trace"].to_string(), t);
    }

    #[test]
    fn text_shows_the_hint_of_an_unsupported_error() {
        let r = Report {
            hint: Some("use builtins.fetchTree".into()),
            ..Report::new("unsupported", "builtins.fetchGit is not supported")
        };
        assert_eq!(
            r.text(),
            "error: builtins.fetchGit is not supported\nuse builtins.fetchTree"
        );
    }

    #[test]
    fn a_session_id_is_a_uuid_v7() {
        let t = time::UNIX_EPOCH + Duration::from_millis(0x019e_037b_f603);
        let (a, b) = (uuid_v7(t), uuid_v7(t));
        assert!(a.starts_with("019e037b-f603-7"), "{a}");
        assert!(matches!(&a[19..20], "8" | "9" | "a" | "b"), "{a}");
        assert_eq!(
            a.split('-').map(str::len).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert_ne!(a, b);
        let s = Session::new();
        let _entered = s.enter();
        let v: Value = serde_json::from_str(&s.log.wire(&json!({"action": "msg"}))).unwrap();
        assert_eq!(v["sid"], session_id());
    }

    #[test]
    fn record_without_position() {
        let r = Report::new("usage", "unknown flag '--x'");
        let want = r#"{"action":"msg","code":"usage","column":null,"file":null,"level":0,"line":null,"msg":"m","raw_msg":"unknown flag '--x'"}"#;
        assert_eq!(r.record("m").to_string(), want);
    }

    #[test]
    fn lint_warning_is_a_level_1_record() {
        let s = Session::new();
        let _entered = s.enter();
        let text = "warning: [url-literal] URL literal\n  at /a.nix:2:5";
        let want = r#"{"action":"msg","code":"lint","column":5,"file":"/a.nix:2:5","level":1,"line":2,"msg":"warning: [url-literal] URL literal\n  at /a.nix:2:5","raw_msg":"[url-literal] URL literal"}"#;
        assert_eq!(lint(text, None), (text.to_string(), want.to_string()));
        let site = Site {
            start: 9,
            end: 19,
            replacement: Some("\"http://a.b\"".into()),
        };
        let (_, record) = lint(text, Some(site));
        let tail =
            r#""raw_msg":"[url-literal] URL literal","replacement":"\"http://a.b\"","start":9}"#;
        assert!(
            record.contains(r#""end":19,"#) && record.ends_with(tail),
            "{record}"
        );
        // a cache entry gives the text back, or the records under internal-json
        let kept = format!("{want}\n{record}\n");
        let twice = format!("{text}\n{text}\n");
        assert_eq!(replay_lints(kept.as_bytes()), twice.as_bytes());
        s.log.json.store(true, Ordering::Relaxed);
        let replayed = String::from_utf8(replay_lints(kept.as_bytes())).unwrap();
        assert!(replayed.starts_with("@nix {") && replayed.contains(r#""start":9"#));
        assert_eq!(replayed.lines().count(), 2);
    }

    #[test]
    fn a_fixed_hash_has_the_shape_of_a_finding_with_an_edit() {
        let r = fixed_report("/a.nix:2:11", 12, "sha256-A=", "sha256-BB=");
        let want = r#"{"action":"msg","code":"hash-fixed","column":11,"end":21,"file":"/a.nix:2:11","level":3,"line":2,"msg":"m","raw_msg":"'sha256-A=' is now 'sha256-BB='","replacement":"sha256-BB=","start":12}"#;
        assert_eq!(r.record("m").to_string(), want);
    }

    #[test]
    fn activity_records_are_nix_json_logger_records() {
        let f = vec!["/nix/store/x.drv".into(), "".into(), 1.into(), 1.into()];
        let want = r#"{"action":"start","fields":["/nix/store/x.drv","",1,1],"id":7,"level":3,"parent":0,"text":"building '/nix/store/x.drv'","type":105}"#;
        let v = start_record(7, 3, ACT_BUILD, "building '/nix/store/x.drv'", f, 0);
        assert_eq!(v.to_string(), want);
        let want = r#"{"action":"start","id":8,"level":0,"parent":7,"text":"","type":102}"#;
        assert_eq!(
            start_record(8, 0, ACT_REALISE, "", vec![], 7).to_string(),
            want
        );
        let p = vec![1.into(), 2.into(), 1.into(), 0.into()];
        let want = r#"{"action":"result","fields":[1,2,1,0],"id":8,"type":105}"#;
        assert_eq!(result_record(8, RES_PROGRESS, p).to_string(), want);
        assert_eq!(activity_id() >> 32, u64::from(sys::process::id()));
        assert_ne!(activity_id(), activity_id());
    }

    #[test]
    fn exit_status_flags_combine_like_nix() {
        assert_eq!(build_exit(3, ""), 100);
        assert_eq!(build_exit(8, ""), 101);
        assert_eq!(
            build_exit(5, "hash mismatch in fixed-output derivation 'x':"),
            102
        );
        assert_eq!(build_exit(5, "output rejected"), 1);
        assert_eq!(build_exit(12, ""), 104);
        assert_eq!(build_exit(10, "Build failed due to failed dependency"), 100);
        assert_eq!(combine_exit(100, 101), 101);
        assert_eq!(combine_exit(100, 104), 108);
        assert_eq!(combine_exit(1, 102), 102);
        assert_eq!(combine_exit(0, 1), 1);
        assert_eq!(combine_exit(0, 0), 0);
    }

    #[test]
    fn a_resolved_copy_reports_its_mismatch_as_a_line() {
        let s = Session::new();
        let _entered = s.enter();
        let a = "sha256-AoAoAoAoAo=";
        let line = format!(
            "error: hash mismatch in fixed-output derivation '/nix/store/r-x.drv':\n         specified: {a}\n            got:    sha256-BoBoBoBoBo="
        );
        note_mismatch(&line);
        note_mismatch(&line);
        assert_eq!(resolve_mismatches(&|s| s == a), 1);
        assert_eq!(
            take_mismatches(),
            vec![(a.to_string(), "sha256-BoBoBoBoBo=".to_string())]
        );
        note_mismatch("error: build of resolved derivation '/nix/store/r-x.drv' failed");
        assert_eq!(resolve_mismatches(&|_| true), 0);
        assert_eq!(take_mismatches(), Vec::new());
    }

    /// A build log, a `builtins.trace` or any other text can print the same
    /// words: a mismatch that names no planned fixed-output derivation is
    /// dropped, so `fix-hashes` never writes it into a file of the user.
    #[test]
    fn a_forged_mismatch_is_dropped() {
        let s = Session::new();
        let _entered = s.enter();
        let line = format!(
            "{MISMATCH} 'x':\n  specified: sha256-AoAoAoAoAo=\n     got:    sha256-BoBoBoBoBo="
        );
        note_mismatch(&line);
        assert_eq!(resolve_mismatches(&|_| false), 0);
        assert_eq!(take_mismatches(), Vec::new());
        // the same text through `format`, as a build log line reaches stderr
        let _ = format(&line);
        assert_eq!(resolve_mismatches(&|_| true), 0);
        assert_eq!(take_mismatches(), Vec::new());
    }

    #[test]
    fn escapes_are_filtered_the_way_nix_filters_them() {
        let coloured = "\x1b[31;1merror:\x1b[0m boom";
        assert_eq!(filter_ansi(coloured, true), "error: boom");
        assert_eq!(filter_ansi(coloured, false), coloured);
        // cursor movement, clear screen and OSC never survive
        assert_eq!(filter_ansi("a\x1b[2Jb\x1b[3Dc", false), "abc");
        assert_eq!(filter_ansi("a\x1b]0;title\x07b", false), "ab");
        assert_eq!(filter_ansi("a\x1b]8;;http://x\x1b\\b", false), "ab");
        assert_eq!(filter_ansi("a\rb\x07", false), "ab");
        assert_eq!(filter_ansi("a\tb", false), "a       b");
        // a tab stop counts from the start of its own line
        assert_eq!(filter_ansi("abc\n\tb", false), "abc\n        b");
        // an escape cut short by a character beyond ASCII keeps the character
        assert_eq!(filter_ansi("a\x1bé\x1b[1ébc\x1b]é\x07d", true), "aéébcd");
    }

    #[test]
    fn a_coloured_error_is_an_error_record() {
        let s = Session::new();
        let _entered = s.enter();
        s.log.json.store(true, Ordering::Relaxed);
        let out = format("\x1b[31;1merror:\x1b[0m boom");
        assert!(out.contains(r#""level":0"#), "{out}");
    }

    #[test]
    fn a_mismatch_reason_keeps_both_hashes() {
        let raw = "status 5: hash mismatch in fixed-output derivation '/nix/store/x.drv':\n  specified: sha256-AAAA=\n     got:    sha256-BBBB=";
        assert_eq!(
            reason_line(raw),
            "status 5: hash mismatch in fixed-output derivation '/nix/store/x.drv': specified: sha256-AAAA=, got: sha256-BBBB="
        );
        assert_eq!(
            reason_line("status 3: Cannot build 'x'.\nmore"),
            "status 3: Cannot build 'x'."
        );
    }

    #[test]
    fn a_hash_mismatch_names_the_hash_it_got() {
        let reason = "status 5: hash mismatch in fixed-output derivation '/nix/store/x.drv':\n  specified: sha256-AAAA=\n     got:    sha256-BBBB=";
        let r = build_report(Some("/a.nix:4:3".into()), reason, 102);
        assert_eq!(r.code, "hash-mismatch");
        assert_eq!(
            r.hint.as_deref(),
            Some("set the expected hash to 'sha256-BBBB='")
        );
        assert!(
            r.raw
                .starts_with("hash mismatch in fixed-output derivation")
        );
        assert_eq!(
            build_report(None, "status 3: Cannot build", 100).code,
            "build-failed"
        );
    }

    #[test]
    fn a_mark_counts_the_columns_a_character_takes() {
        // a tab, two wide emoji, an `e` with a combining accent, a space
        let line = "\t🚀🚀e\u{301} x";
        let marked = |col, len| {
            let x = Excerpt {
                first_line: 1,
                lines: vec![line.to_string()],
                mark: (0, col, len),
            };
            let mut s = String::new();
            x.write(&mut s, "", 1, None, Paint(false));
            s.lines().last().unwrap().to_string()
        };
        assert_eq!(marked(6, 1), "  │ \t      ^");
        assert_eq!(marked(1, 2), "  │ \t^^^^");
    }

    #[test]
    fn a_tab_stop_counts_the_columns_before_it() {
        // a wide character takes two columns, a colour code none
        assert_eq!(filter_ansi("日\ta\tb", true), "日      a       b");
        assert_eq!(
            filter_ansi("x\n\x1b[1m日\x1b[0m\ty", false),
            "x\n\x1b[1m日\x1b[0m      y"
        );
    }
}
