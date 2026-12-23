//! The checks of a whole file that Nix makes at its import: grammar, double names, free names.
//!
//! The evaluator does not wait for them. `quick.rs` says on a helper thread whether a text is good, and `exact.rs` finds
//! the message if it is not.

use std::io::Write;
use std::sync::{Arc, Mutex};

use native::pool::{Pool, Ticket};

use crate::error::{Failed, Msg};
use crate::exact::{self, Reading, Warning};
use crate::lex::Dialect;
use crate::parse::SyntaxError;
use crate::pos::{Pos, line_col};
use crate::quick::Quick;
use crate::sym::Syms;
use crate::sys::drop_pages;
use crate::vm::{Options, Vm};
use crate::word::{FileId, Sym};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CheckMode {
    /// For measurements only.
    Off,
    /// On helper threads, while the evaluation runs.
    Helpers,
    /// At the import, on the thread of the evaluator. The symbols get their numbers in the order of the parser of Nix.
    All,
}

/// Small files share a job, because it costs some microseconds to hand one over.
const JOB_BYTES: usize = 48 << 10;
const MAX_HELPERS: usize = 4;

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Checks {
    shared: Option<Arc<Shared>>,
    pool: Option<Pool<Job, Vec<Finding>>>,
    /// In the order of the imports.
    tickets: Vec<Ticket>,
    waiting: Vec<Text>,
    waiting_bytes: usize,
    /// Files where `skip_value` gives a wrong end.
    exact_files: Vec<FileId>,
    /// The first file with an error.
    error: Option<(FileId, SyntaxError)>,
}

/// What each check needs.
struct Shared {
    dialect: Dialect,
    /// As symbols of the evaluator and as texts.
    global_symbols: Vec<Sym>,
    globals: Vec<Vec<u8>>,
    /// The tables that no thread uses now.
    idle: Mutex<Vec<Quick>>,
}

struct Text {
    file: FileId,
    bytes: &'static [u8],
    /// The names of `scopedImport`.
    extra: Vec<Vec<u8>>,
    is_mapped: bool,
}

struct Job {
    shared: Arc<Shared>,
    texts: Vec<Text>,
}

/// A text that `quick.rs` was not sure about.
struct Finding {
    file: FileId,
    reading: Reading,
}

impl Shared {
    fn are_fine(&self, texts: &[Text]) -> Vec<bool> {
        let idle = self.idle.lock().unwrap().pop();
        let mut quick = idle.unwrap_or_else(|| Quick::new(self.globals.iter().map(Vec::as_slice)));
        let answers = texts.iter().map(|text| quick.check(text.bytes, self.dialect, &text.extra)).collect();
        self.idle.lock().unwrap().push(quick);
        answers
    }

    fn read_exactly(&self, text: &Text) -> Reading {
        let mut syms = exact::first_symbols();
        let names = self.globals.iter().chain(&text.extra);
        let base: Vec<Sym> = names.map(|name| syms.intern(name)).collect();
        exact::read(text.bytes, self.dialect, &mut syms, &base)
    }
}

fn work(job: Job) -> Vec<Finding> {
    let answers = job.shared.are_fine(&job.texts);
    let unsure = job.texts.iter().zip(answers).filter(|(_, is_fine)| !is_fine);
    let findings =
        unsure.map(|(text, _)| Finding { file: text.file, reading: job.shared.read_exactly(text) }).collect();
    // After this, the evaluator needs small parts of a large file at most.
    job.texts.iter().filter(|text| text.is_mapped).for_each(|text| drop_pages(text.bytes));
    findings
}

impl Checks {
    /// Whether `skip_value` gives a wrong end in this file, so no value of it may be late.
    pub fn is_exact(&self, f: FileId) -> bool {
        !self.exact_files.is_empty() && self.exact_files.contains(&f)
    }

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

    fn findings(&mut self) -> Vec<Finding> {
        let Some(shared) = self.shared.clone() else { return Vec::new() };
        // This thread has nothing else to do, so it does the last job itself.
        let last = work(self.take_job(&shared));
        let mut findings = Vec::new();
        for ticket in std::mem::take(&mut self.tickets) {
            findings.extend(self.pool.as_mut().expect("a ticket comes from the pool").wait(ticket));
        }
        findings.extend(last);
        findings
    }
}

/// The check of one text, where `names` are defined. It interns names in the order of the parser of Nix.
pub fn check(t: &[u8], y: &mut Syms, names: &[Sym]) -> Result<(), SyntaxError> {
    exact::read(t, Dialect::default(), y, names).result
}

impl Vm {
    /// Checks a file that is about to be compiled, or gives it to a helper.
    pub fn check_file(&mut self, f: FileId, extra: &[Sym]) -> Result<(), Failed> {
        if self.options.check == CheckMode::Off {
            return Ok(());
        }
        let shared = self.shared_for_checks();
        let bytes = self.files.text(f);
        let extra_texts = extra.iter().map(|&name| self.syms.text(name).to_vec()).collect();
        let text = Text { file: f, bytes, extra: extra_texts, is_mapped: self.files.is_mapped(f) };
        if self.options.check == CheckMode::All || shared.dialect.has_lints() {
            return self.check_now(text, extra, &shared);
        }
        self.checks.waiting_bytes += bytes.len();
        self.checks.waiting.push(text);
        if self.checks.waiting_bytes >= JOB_BYTES {
            self.checks.send(&shared);
        }
        Ok(())
    }

    fn shared_for_checks(&mut self) -> Arc<Shared> {
        if let Some(shared) = &self.checks.shared {
            return Arc::clone(shared);
        }
        // Later, a file of `scopedImport` can hide some of them for a while.
        let global_symbols: Vec<Sym> = self.generator.global_names().collect();
        let globals = global_symbols.iter().map(|&name| self.syms.text(name).to_vec()).collect();
        let pipes = self.options.features.iter().any(|feature| feature == "pipe-operators");
        let &Options {
            pure, lint_urls: urls, lint_short_paths: short_paths, lint_absolute_paths: absolute_paths, ..
        } = &self.options;
        let dialect = Dialect { pipes, pure, urls, short_paths, absolute_paths };
        let shared = Arc::new(Shared { dialect, global_symbols, globals, idle: Mutex::default() });
        self.checks.shared = Some(Arc::clone(&shared));
        shared
    }

    fn check_now(&mut self, text: Text, extra: &[Sym], shared: &Shared) -> Result<(), Failed> {
        let base: Vec<Sym> = shared.global_symbols.iter().chain(extra).copied().collect();
        let reading = exact::read(text.bytes, shared.dialect, &mut self.syms, &base);
        self.print_warnings(text.file, &reading.warnings);
        if reading.result.is_err() {
            // The symbols of the evaluator are not in the order of Nix, so they can give another free name.
            let error = shared.read_exactly(&text).result.err();
            return Err(self.fail_syntax(text.file, error.expect("the same text has an error again")));
        }
        if !reading.skips_are_right {
            self.checks.exact_files.push(text.file);
        }
        Ok(())
    }

    /// Waits for all helpers. The caller must do this before it prints or writes anything. An error of a check wins over an
    /// error of the evaluation.
    pub fn finish_checks(&mut self) -> Result<(), Failed> {
        for Finding { file, reading } in self.checks.findings() {
            if self.checks.error.is_some() {
                break;
            }
            self.print_warnings(file, &reading.warnings);
            match reading.result {
                Err(error) => self.checks.error = Some((file, error)),
                Ok(()) if !reading.skips_are_right => self.checks.exact_files.push(file),
                Ok(()) => {}
            }
        }
        match self.checks.error.clone() {
            Some((file, error)) => Err(self.fail_syntax(file, error)),
            None => Ok(()),
        }
    }

    /// Whether a value that the parser skipped has another end, so the evaluation is of no use. Only `finish_checks` finds it.
    pub fn has_wrong_code(&self) -> bool {
        self.options.late && self.options.check == CheckMode::Helpers && !self.checks.exact_files.is_empty()
    }

    fn print_warnings(&self, file: FileId, warnings: &[Warning]) {
        for warning in warnings {
            match warning {
                &Warning::OldOr { start, end } => self.warn_of_old_or(file, start, end),
                Warning::Lint { at, msg } => self.warn_at(msg.as_bytes(), Some(Pos { file, byte: *at })),
            }
        }
    }

    /// `ExprCall::warnIfCursedOr` in N/nixexpr.cc.
    fn warn_of_old_or(&self, file: FileId, start: u32, end: u32) {
        let file = self.files.file(file);
        let text = text_of_old_or(file.shown, file.text, start, end);
        // Nobody can use an error of this write.
        let _ = std::io::stderr().write_all(text.as_bytes());
    }
}

fn text_of_old_or(shown: &[u8], text: &[u8], start: u32, end: u32) -> Msg {
    let (line, column) = line_col(text, start);
    Msg::new("warning: at ")
        .bytes(shown)
        .text(&format!(":{line}:{column}: "))
        .text("This expression uses `or` as an identifier in a way that will change in a future Nix release.\n")
        .text("Wrap this entire expression in parentheses to preserve its current meaning:\n    (")
        .bytes(&with_line_feeds(&text[start as usize..end as usize]))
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

    #[test]
    fn the_warning_has_the_text_of_the_call() {
        let text = b"# a\n[ (a)\r\n  or ]";
        let printed = text_of_old_or(b"/f.nix", text, 6, 15);
        let printed = str::from_utf8(printed.as_bytes()).unwrap();
        assert!(printed.starts_with("warning: at /f.nix:2:3: This expression uses `or` as an identifier"), "{printed}");
        assert!(printed.contains("meaning:\n    ((a)\n  or)\nGive"), "{printed}");
    }
}
