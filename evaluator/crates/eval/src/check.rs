//! The checks of a whole file that Nix makes at its import: grammar, double names, free names.
//!
//! The evaluator does not wait for them. `quick.rs` says on a helper thread whether a text is good, and `exact.rs` finds
//! the message if it is not.

use std::sync::{Arc, Mutex};

use native::pool::{Pool, Ticket};

use crate::builtins::messages::{self, Message};
use crate::error::{Class, Failed, Msg};
use crate::exact::{self, Reading, Warning};
use crate::files::File;
use crate::git::own_folder;
use crate::lex::Dialect;
use crate::padded::Padded;
use crate::parse::SyntaxError;
use crate::passed::{Passed, hashed};
use crate::pos::{Pos, line_col};
use crate::quick::Quick;
use crate::sym::Syms;
use crate::sys::FileMap;
use crate::sys::MAX_SOURCE;
use crate::vm::{Options, Vm};
use crate::word::{FileId, Sym};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CheckMode {
    /// For measurements only. An error in a value that nobody uses stays hidden.
    Off,
    /// On helper threads, while the evaluation runs.
    Helpers,
    /// As `Helpers`, but not for a store file that passed in an earlier run.
    Cached,
    /// At the import, on the thread that imports the file.
    Import,
    /// The same, and the symbols get their numbers in the order of the parser of Nix.
    All,
}

/// Small files share a job, because it costs some microseconds to hand one over.
const JOB_BYTES: usize = 48 << 10;
const MAX_HELPERS: usize = 4;

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Checks {
    shared: Option<Arc<Shared>>,
    pool: Option<Pool<Job, Checked>>,
    /// In the order of the imports.
    tickets: Vec<Ticket>,
    waiting: Vec<Text>,
    waiting_bytes: usize,
    findings: Vec<Finding>,
    /// Files where `skip_value` gives a wrong end.
    exact_files: Vec<FileId>,
    /// Files with a warning, which each new import has to give again.
    warned: Vec<FileId>,
    /// The warnings of files that the main thread does not use yet.
    warnings: Vec<(FileId, Vec<Warning>)>,
    /// The first file with an error.
    error: Option<(FileId, SyntaxError)>,
    /// Only with `Cached`.
    passed: Option<Passed>,
    /// The keys of the texts that passed in this run.
    good: Vec<u64>,
}

/// What each check needs.
struct Shared {
    dialect: Dialect,
    /// As symbols of the evaluator and as texts.
    global_symbols: Vec<Sym>,
    globals: Vec<Vec<u8>>,
    /// The tables that no thread uses now.
    idle: Mutex<Vec<Quick>>,
    /// A hash of all of the above.
    seed: u64,
}

struct Text {
    file: FileId,
    bytes: Padded<'static>,
    map: Option<FileMap>,
    /// The names of `scopedImport`.
    extra: Vec<Vec<u8>>,
    /// For `passed`, if it may have this text.
    key: Option<u64>,
}

struct Job {
    shared: Arc<Shared>,
    texts: Vec<Text>,
}

/// A text that has an error, a warning or a wrong end.
struct Finding {
    text: Text,
    reading: Reading,
}

/// The answer for a job. A key is in `good` only if the whole check of its text found nothing. So a finding that nobody
/// reads cannot put a file into the cache.
#[derive(Default)]
struct Checked {
    good: Vec<u64>,
    findings: Vec<Finding>,
}

impl Shared {
    fn are_fine(&self, texts: &[Text]) -> Vec<bool> {
        let idle = self.idle.lock().unwrap().pop();
        let mut quick = idle.unwrap_or_else(|| Quick::new(self.globals.iter().map(Vec::as_slice)));
        let mut check = |text: &Text| {
            let is_fine = quick.check(text.bytes, self.dialect, &text.extra);
            // After this, the evaluator needs small parts of a large file at most.
            text.map.into_iter().for_each(FileMap::let_go);
            is_fine
        };
        let answers = texts.iter().map(&mut check).collect();
        self.idle.lock().unwrap().push(quick);
        answers
    }

    /// Of two free names in a set, Nix reports the one that it made first. This gives the error if each order of the names
    /// gives the same one.
    fn sure_error(&self, text: &Text) -> Option<SyntaxError> {
        let mut syms = exact::first_symbols();
        let first = self.read_exactly(text, &mut syms);
        let mut reversed = Syms::empty(1 << 13);
        first.made.iter().rev().for_each(|&name| _ = reversed.intern(syms.text(name)));
        let second = self.read_exactly(text, &mut reversed);
        first.result.err().filter(|error| second.result.as_ref() == Err(error))
    }

    /// `syms` has the names that are older than the text, in the order of Nix.
    fn read_exactly(&self, text: &Text, syms: &mut Syms) -> Reading {
        let names = self.globals.iter().chain(&text.extra);
        let base: Vec<Sym> = names.map(|name| syms.intern(name)).collect();
        exact::read(&text.bytes, self.dialect, syms, &base)
    }
}

fn work(job: Job) -> Checked {
    let answers = job.shared.are_fine(&job.texts);
    let mut checked = Checked::default();
    for (text, is_fine) in job.texts.into_iter().zip(answers) {
        if !is_fine {
            let reading = job.shared.read_exactly(&text, &mut exact::first_symbols());
            if !reading.is_clean() {
                checked.findings.push(Finding { text, reading });
                continue;
            }
        }
        checked.good.extend(text.key);
    }
    checked
}

impl Checks {
    /// For a copy of the process, which has none of their threads. They must have nothing to do.
    pub fn forget_helpers(&mut self) {
        debug_assert!(self.tickets.is_empty());
        std::mem::forget(self.pool.take());
    }

    fn take_job(&mut self, shared: &Arc<Shared>) -> Job {
        self.waiting_bytes = 0;
        Job { shared: Arc::clone(shared), texts: std::mem::take(&mut self.waiting) }
    }

    fn send(&mut self, shared: &Arc<Shared>) {
        let job = self.take_job(shared);
        let pool = self.pool.get_or_insert_with(|| {
            let threads = std::thread::available_parallelism().map_or(1, |count| count.get());
            Pool::new(threads.saturating_sub(1).clamp(1, MAX_HELPERS), work)
        });
        self.tickets.push(pool.submit(job));
    }

    /// Waits for all jobs.
    fn finish(&mut self) {
        let Some(shared) = self.shared.clone() else { return };
        // This thread has nothing else to do, so it does the last job itself.
        let last = if self.waiting.is_empty() { Checked::default() } else { work(self.take_job(&shared)) };
        for ticket in std::mem::take(&mut self.tickets) {
            let checked = self.pool.as_mut().expect("a ticket comes from the pool").wait(ticket);
            self.keep(checked);
        }
        self.keep(last);
    }

    fn keep(&mut self, checked: Checked) {
        self.good.extend(checked.good);
        self.findings.extend(checked.findings);
    }
}

/// The check of one text, where `names` are defined. It interns names in the order of the parser of Nix.
pub fn check(t: &[u8], y: &mut Syms, names: &[Sym]) -> Result<(), SyntaxError> {
    exact::read(t, Dialect::default(), y, names).result
}

impl Vm {
    /// Whether `skip_value` gives a wrong end in this file, so no value of it may be late.
    pub(crate) fn is_exact(&self, f: FileId) -> bool {
        let _lock = self.checks.lock();
        self.checks.exact_files.contains(&f)
    }

    /// Checks a file that is about to be compiled, or gives it to a helper.
    pub fn check_file(&mut self, f: FileId, extra: &[Sym]) -> Result<(), Failed> {
        if self.files.text(f).len() > MAX_SOURCE {
            return Err(self.failed(Class::Syntax, "the text of an expression is too large"));
        }
        self.note_file(f);
        if self.options.check == CheckMode::Off {
            return Ok(());
        }
        let shared = self.shared_for_checks();
        let File { text: bytes, map, .. } = self.files.file(f);
        let extra_texts = extra.iter().map(|&name| self.syms.text(name).to_vec()).collect();
        let key = if extra.is_empty() { self.passed_key(f, shared.seed) } else { None };
        let text = Text { file: f, bytes, map, extra: extra_texts, key };
        if self.options.check == CheckMode::Import && !shared.dialect.has_lints() {
            let text = [text];
            if shared.are_fine(&text)[0] {
                return Ok(());
            }
            self.go_on_ahead()?;
            let [text] = text;
            return self.check_now(text, extra, &shared);
        }
        if matches!(self.options.check, CheckMode::All | CheckMode::Import) || shared.dialect.has_lints() {
            return self.check_now(text, extra, &shared);
        }
        let _lock = self.checks.lock();
        if key.is_some_and(|key| self.has_passed(key)) {
            return Ok(());
        }
        self.checks.waiting_bytes += bytes.len();
        self.checks.waiting.push(text);
        if self.checks.waiting_bytes >= JOB_BYTES {
            self.checks.send(&shared);
        }
        Ok(())
    }

    fn shared_for_checks(&mut self) -> Arc<Shared> {
        let _lock = self.checks.lock();
        if let Some(shared) = &self.checks.shared {
            return Arc::clone(shared);
        }
        let global_symbols = self.generator.global_names();
        let globals: Vec<Vec<u8>> = global_symbols.iter().map(|&name| self.syms.text(name).to_vec()).collect();
        let pipes = self.options.features.iter().any(|feature| feature == "pipe-operators");
        let &Options {
            pure, lint_urls: urls, lint_short_paths: short_paths, lint_absolute_paths: absolute_paths, ..
        } = &self.options;
        let dialect = Dialect { pipes, pure, urls, short_paths, absolute_paths };
        let seed = globals.iter().fold(hashed(0, format!("{dialect:?}").as_bytes()), |seed, name| hashed(seed, name));
        let shared = Arc::new(Shared { dialect, global_symbols, globals, idle: Mutex::default(), seed });
        self.checks.shared = Some(Arc::clone(&shared));
        shared
    }

    fn passed_key(&self, file: FileId, seed: u64) -> Option<u64> {
        let stored = self.files.file(file).stored;
        (self.options.check == CheckMode::Cached && stored != 0).then_some(stored ^ seed)
    }

    /// Whether this text passed in an earlier run.
    fn has_passed(&mut self, key: u64) -> bool {
        self.checks.passed.get_or_insert_with(|| Passed::open(&own_folder())).has(key)
    }

    fn check_now(&mut self, text: Text, extra: &[Sym], shared: &Shared) -> Result<(), Failed> {
        let base: Vec<Sym> = shared.global_symbols.iter().chain(extra).copied().collect();
        let reading = exact::read(&text.bytes, shared.dialect, &mut self.syms, &base);
        if !reading.warnings.is_empty() {
            self.note_warned(text.file);
            self.give_warnings(text.file, reading.warnings);
        }
        self.go_on()?;
        self.go_on_ahead()?;
        if reading.result.is_err() {
            self.need_main()?;
            let error = self.error_of(&text);
            return Err(self.fail_syntax(text.file, error));
        }
        self.ranks.keep_names(text.file, reading.made);
        if !reading.skips_are_right {
            self.note_exact(text.file);
        }
        Ok(())
    }

    /// Prints the warnings of a file. If the main thread does not use the file yet, they wait for that.
    fn give_warnings(&mut self, file: FileId, warnings: Vec<Warning>) {
        if self.is_helper() || !self.is_file_noted(file) {
            let _lock = self.checks.lock();
            self.checks.warnings.push((file, warnings));
        } else if self.may_print() {
            self.print_warnings(file, &warnings);
        }
    }

    /// The main thread uses a file for the first time.
    pub(crate) fn say_warnings_of(&mut self, file: FileId) {
        let warnings = {
            let _lock = self.checks.lock();
            let at = self.checks.warnings.iter().position(|entry| entry.0 == file);
            at.map(|at| self.checks.warnings.swap_remove(at).1)
        };
        if let Some(warnings) = warnings {
            self.give_warnings(file, warnings);
        }
    }

    fn note_warned(&mut self, file: FileId) {
        let _lock = self.checks.lock();
        self.checks.warned.push(file);
    }

    /// Whether the check of this file has to run again for each new import.
    pub(crate) fn has_finding(&self, f: FileId) -> bool {
        let _lock = self.checks.lock();
        self.checks.exact_files.contains(&f) || self.checks.warned.contains(&f)
    }

    fn note_exact(&mut self, file: FileId) {
        let _lock = self.checks.lock();
        self.checks.exact_files.push(file);
    }

    fn set_late_error(&mut self, error: Option<(FileId, SyntaxError)>) {
        let _lock = self.checks.lock();
        self.checks.error = error;
    }

    pub(crate) fn dialect(&mut self) -> Dialect {
        self.shared_for_checks().dialect
    }

    /// The error of a text that has one.
    fn error_of(&mut self, text: &Text) -> SyntaxError {
        let shared = self.shared_for_checks();
        if let Some(error) = shared.sure_error(text) {
            return error;
        }
        let reading = shared.read_exactly(text, &mut self.symbols_of_nix());
        reading.result.expect_err("the same text has an error again")
    }

    /// Whether a helper found an error. The evaluation was somewhere else then, so its traces are not those of Nix.
    pub fn has_late_error(&self) -> bool {
        self.checks.error.is_some()
    }

    /// Waits for all helpers. The caller must do this before it prints or writes anything. An error of a check wins over an
    /// error of the evaluation.
    pub fn finish_checks(&mut self) -> Result<(), Failed> {
        self.collect_findings();
        match self.checks.error.clone() {
            Some((file, error)) => Err(self.fail_syntax(file, error)),
            None => Ok(()),
        }
    }

    /// Whether the command wants a text, and no check says that Nix would not come to it.
    pub(crate) fn can_speak(&mut self) -> bool {
        if messages::is_muted() {
            return false;
        }
        let has_jobs = {
            let _lock = self.checks.lock();
            !self.checks.waiting.is_empty() || !self.checks.tickets.is_empty()
        };
        if has_jobs {
            self.collect_findings();
        }
        self.checks.error.is_none() && !self.has_wrong_code()
    }

    fn collect_findings(&mut self) {
        let findings = {
            // It waits with the lock. The pool needs no lock, and a helper with a new file can wait, too.
            let _lock = self.checks.lock();
            self.checks.finish();
            std::mem::take(&mut self.checks.findings)
        };
        for Finding { text, reading } in findings {
            if self.checks.error.is_some() {
                break;
            }
            if !reading.warnings.is_empty() {
                self.note_warned(text.file);
            }
            if !reading.warnings.is_empty() {
                self.give_warnings(text.file, reading.warnings);
            }
            match reading.result {
                // With several threads, only a new start gives the right one.
                Err(error) if !self.is_sequential() => self.set_late_error(Some((text.file, error))),
                Err(_) => {
                    let error = self.error_of(&text);
                    self.set_late_error(Some((text.file, error)));
                }
                Ok(()) if !reading.skips_are_right => self.note_exact(text.file),
                Ok(()) => {}
            }
        }
    }

    /// As `finish_checks`, at the end of a run. It tells the next runs which files passed.
    pub fn end_checks(&mut self) -> Result<(), Failed> {
        self.finish_checks()?;
        let _lock = self.checks.lock();
        let checks = &mut *self.checks;
        if let Some(passed) = &mut checks.passed {
            passed.write(&checks.good);
        }
        Ok(())
    }

    /// Whether a value that the parser skipped has another end, so the evaluation is of no use. Only the end of the checks shows it.
    pub fn has_wrong_code(&self) -> bool {
        let is_late = self.options.late && matches!(self.options.check, CheckMode::Helpers | CheckMode::Cached);
        is_late && !self.checks.exact_files.is_empty()
    }

    fn print_warnings(&mut self, file: FileId, warnings: &[Warning]) {
        for warning in warnings {
            match warning {
                &Warning::OldOr { start, end } => self.warn_of_old_or(file, start, end),
                Warning::Lint { at, msg } => self.say(Message::Warning(msg.as_bytes(), Some(Pos { file, byte: *at }))),
            }
        }
    }

    /// `ExprCall::warnIfCursedOr` in N/nixexpr.cc.
    fn warn_of_old_or(&mut self, file: FileId, start: u32, end: u32) {
        let file = self.files.file(file);
        let text = text_of_old_or(file.shown, &file.text, start, end, self.origins.is_below_link(file.path));
        let text = text.as_bytes().trim_ascii_end();
        if native::host::is_there() {
            self.say(Message::Warning(text, None));
        } else {
            messages::log_warning(&[b"warning: ", text].concat());
        }
    }
}

fn text_of_old_or(shown: &[u8], text: &[u8], start: u32, end: u32, is_below_link: bool) -> Msg {
    let (line, column) = if is_below_link { (1, start + 1) } else { line_col(text, start) };
    let part = with_line_feeds(&text[start as usize..end as usize]);
    Msg::new("at ")
        .bytes(shown)
        .text(&format!(":{line}:{column}: "))
        .text("This expression uses `or` as an identifier in a way that will change in a future Nix release.\n")
        .text("Wrap this entire expression in parentheses to preserve its current meaning:\n    (")
        .bytes(if is_below_link { b"could not read expression" } else { &part })
        .text(")\nGive feedback at https://github.com/NixOS/nix/pull/11121\n")
}

/// Each line end as LF.
fn with_line_feeds(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for (i, &c) in text.iter().enumerate() {
        match c {
            b'\r' => out.push(b'\n'),
            b'\n' if i > 0 && text[i - 1] == b'\r' => {}
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::padded::PaddedCopy;
    use crate::testing::vm_with;
    use crate::vm::Options;

    const MODES: [CheckMode; 2] = [CheckMode::Helpers, CheckMode::All];

    fn checked<T>(vm: &mut Vm, evaluate: impl FnOnce(&mut Vm) -> Result<T, Failed>) -> Result<T, Failed> {
        let result = evaluate(vm);
        vm.finish_checks().and(result)
    }

    fn message_of(check: CheckMode, features: &[&str], text: &str) -> String {
        let features = features.iter().map(|feature| feature.to_string()).collect();
        let (_lock, mut vm) = vm_with(Options { check, features, ..Options::default() });
        let result = checked(&mut vm, |vm| {
            let cell = vm.eval_text(text.as_bytes(), b"/");
            vm.forced(cell)
        });
        match result {
            Ok(_) => String::new(),
            Err(Failed) => String::from_utf8_lossy(vm.error.current.msg.as_bytes()).into_owned(),
        }
    }

    #[test]
    fn an_error_in_a_value_that_nobody_uses() {
        for mode in MODES {
            for (text, message) in [
                ("{ a = 1; b = x; }.a", "undefined variable 'x'"),
                ("{ a = 1; b = { c = 1; c = 2; }; }.a", "attribute 'c' already defined at «string»:1:16"),
                ("builtins.tryEval (throw a)", "undefined variable 'a'"),
                ("throw \"${toString (x: x + y)}\"", "undefined variable 'y'"),
                ("{ a = 1; b = 1 2; ; }.a", "syntax error, unexpected ';', expecting 'inherit'"),
                ("1", ""),
            ] {
                assert_eq!(message_of(mode, &[], text), message, "{mode:?} {text}");
            }
        }
    }

    #[test]
    fn pipe_operators_need_a_feature() {
        let message = "experimental Nix feature 'pipe-operators' is disabled; \
                       add '--extra-experimental-features pipe-operators' to enable it";
        for mode in MODES {
            assert_eq!(message_of(mode, &[], "1 |> (x: x)"), message);
            assert_eq!(message_of(mode, &["pipe-operators"], "1 |> (x: x)"), "");
        }
    }

    #[test]
    fn many_files_give_the_error_of_the_first_one() {
        let (_lock, mut vm) = vm_with(Options { check: CheckMode::Helpers, ..Options::default() });
        let padding = "# padding\n".repeat(1000);
        let result = checked(&mut vm, |vm| {
            for i in 0..100 {
                let name = if i < 40 { "null".to_owned() } else { format!("x{i}") };
                vm.eval_text(format!("{padding}{{ a = 1; b = {name}; }}").as_bytes(), b"/");
            }
            Ok(())
        });
        assert_eq!(result, Err(Failed));
        assert_eq!(vm.error.current.msg.as_bytes(), b"undefined variable 'x40'");
        assert_eq!(vm.finish_checks(), Err(Failed));
    }

    /// The answer for a store file with this text and time.
    fn import_from_store(check: CheckMode, text: &str, time: u64) -> Result<(), Failed> {
        let folder = std::env::temp_dir().join(format!("check-{}", std::process::id()));
        let file = folder.join("00000000000000000000000000000000-a.nix");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&file, text).unwrap();
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(time);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
        let store_dir = folder.to_str().unwrap().as_bytes().to_vec();
        let (_lock, mut vm) = vm_with(Options { check, store_dir: store_dir.clone(), ..Options::default() });
        vm.checks.passed = Some(Passed::open(&store_dir));
        let cell = vm.import(file.to_str().unwrap().as_bytes());
        let result = vm.forced(cell).map(|_| ());
        vm.end_checks().and(result)
    }

    #[test]
    fn a_store_file_is_checked_until_it_passes() {
        // The value is long, so the evaluator itself does not read it.
        let list = |name: &str| format!("[ {name} ] ++ ").repeat(9) + "[ ]";
        let text = |name: &str| format!("{{ a = 1; b = {{ long = {}; }}; }}.a", list(name));
        let (good, bad) = (&text("2"), &text("x"));
        for _ in 0..2 {
            assert_eq!(import_from_store(CheckMode::Cached, bad, 1), Err(Failed));
        }
        for time in [2, 1] {
            assert_eq!(import_from_store(CheckMode::Cached, good, time), Ok(()));
            // The key of the cache is the text, so another text with the same path, size and time is checked.
            assert_eq!(import_from_store(CheckMode::Cached, bad, time), Err(Failed));
        }
        for mode in MODES {
            assert_eq!(import_from_store(mode, bad, 1), Err(Failed));
        }
        std::fs::remove_dir_all(std::env::temp_dir().join(format!("check-{}", std::process::id()))).unwrap();
    }

    #[test]
    fn only_a_text_without_findings_is_good() {
        let (_lock, mut vm) = vm_with(Options::default());
        let shared = vm.shared_for_checks();
        let texts = ["x", "1", "[ (x: x) or ]", "[ 1 ]", "{ a = 1; a = 2; }"];
        let text = |(text, key): (&'static str, u64)| Text {
            file: 0,
            bytes: Box::leak(Box::new(PaddedCopy::new(text.as_bytes()))).text(),
            map: None,
            extra: Vec::new(),
            key: Some(key),
        };
        let checked = work(Job { shared, texts: texts.into_iter().zip(0..).map(text).collect() });
        assert_eq!(checked.good, [1, 3]);
        assert_eq!(checked.findings.len(), 3);
        let reading = Reading { warnings: Vec::new(), result: Ok(()), skips_are_right: false, made: Vec::new() };
        assert!(!reading.is_clean());
    }

    #[test]
    fn the_warning_has_the_text_of_the_call() {
        let text = b"# a\n[ (a)\r\n  or ]";
        let printed = text_of_old_or(b"/f.nix", text, 6, 15, false);
        let printed = str::from_utf8(printed.as_bytes()).unwrap();
        assert!(printed.starts_with("at /f.nix:2:3: This expression uses `or` as an identifier"), "{printed}");
        assert!(printed.contains("meaning:\n    ((a)\n  or)\nGive"), "{printed}");
    }
}
