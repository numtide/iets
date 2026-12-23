//! Evaluates each input and prints each result.

use std::io::{Read, Write};

use nixeval::ctx::Union;
use nixeval::error::{Class, Failed, Msg, Place};
use nixeval::files::joined;
use nixeval::internal::inner_path;
use nixeval::ops::Coerce;
use nixeval::print::write_path;
use nixeval::print_xml::Xml;
use nixeval::sys;
use nixeval::vm::{Options, Vm};
use nixeval::word::{ERR, Sym, Word};

use crate::cli::args::{AutoArg, Command, Format, Task};
use crate::cli::select::{auto_call, select};
use crate::cli::settings::is_url;

/// Whether an input of `eval` is a flake, as iets decides it.
fn is_flake(input: &[u8]) -> bool {
    input.contains(&b'#') || input.starts_with(b"path:") || input.starts_with(b"git+")
}

pub struct Evaluation<'c> {
    pub vm: Vm,
    command: &'c Command,
    /// The folder for relative paths.
    here: Vec<u8>,
    /// The text of the standard input. The first one that reads it gets all.
    stdin: Vec<u8>,
    /// How many results an earlier evaluation of the same command has printed.
    skip: usize,
    /// How many results are printed.
    pub written: usize,
}

/// The standard input, if the command reads it.
pub fn read_stdin(command: &Command) -> std::io::Result<Vec<u8>> {
    let mut text = Vec::new();
    if command.from_stdin || command.auto_args.values().any(|arg| *arg == AutoArg::Stdin) {
        std::io::stdin().read_to_end(&mut text)?;
    }
    Ok(text)
}

impl<'c> Evaluation<'c> {
    pub fn new(command: &'c Command, options: Options, stdin: Vec<u8>, skip: usize) -> std::io::Result<Evaluation<'c>> {
        let here = sys::current_dir().unwrap_or(b"/".to_vec());
        Ok(Evaluation { vm: Vm::new(options)?, command, here, stdin, skip, written: 0 })
    }

    /// The error is a report for the user.
    pub fn run(&mut self) -> Result<(), Vec<u8>> {
        let result = self.evaluate();
        // An error of a file is older than an error of the evaluation: Nix would have stopped at the import.
        self.vm.finish_checks().and(result).map_err(|Failed| {
            let mut report = Vec::new();
            self.vm.report(&mut report, self.command.settings.show_trace);
            report
        })
    }

    fn evaluate(&mut self) -> Result<(), Failed> {
        let command = self.command;
        if command.settings.restrict {
            return Err(self.vm.unsupported("the setting restrict-eval"));
        }
        if command.task == Task::Instantiate {
            return Err(self.vm.unsupported("nix-instantiate without --eval, --parse or --find-file"));
        }
        let args = self.auto_args()?;
        match command.task {
            Task::Parse => return self.parse(),
            Task::FindFile => return self.find_files(),
            _ => {}
        }
        if command.from_stdin {
            let text = std::mem::take(&mut self.stdin);
            let cell = self.vm.eval_named("«stdin»".as_bytes(), &text, &self.here);
            self.input(cell, args)?;
        }
        for input in &command.inputs {
            let cell = if command.from_args { self.vm.eval_text(input, &self.here) } else { self.open(input)? };
            self.input(cell, args)?;
        }
        Ok(())
    }

    /// A set with the values of `--arg` and the like. A text is an expression that is not evaluated yet.
    fn auto_args(&mut self) -> Result<Word, Failed> {
        let command = self.command;
        let mut entries: Vec<(Sym, Word)> = Vec::new();
        for (name, arg) in &command.auto_args {
            let cell = match arg {
                AutoArg::Expression(text) => match self.vm.eval_text(text, &self.here) {
                    ERR => return Err(Failed),
                    cell => cell,
                },
                AutoArg::Text(text) => self.vm.heap.string(text, 0),
                AutoArg::Stdin => self.vm.heap.string(&std::mem::take(&mut self.stdin), 0),
                AutoArg::File(path) => match sys::read_file(path) {
                    Ok(text) => self.vm.heap.string(&text, 0),
                    Err(error) => return Err(self.cannot_open(path, error)),
                },
            };
            entries.push((self.vm.name_of(name), cell));
        }
        Ok(self.vm.set_of(&mut entries, 0))
    }

    fn cannot_open(&mut self, path: &[u8], error: std::io::Error) -> Failed {
        let text = error.to_string();
        let reason = text.split(" (os error").next().unwrap_or_default();
        let msg = match error.kind() {
            std::io::ErrorKind::IsADirectory => Msg::new("read of 65536 bytes: "),
            _ => Msg::new("opening file \"").bytes(path).text("\": "),
        };
        self.vm.failed(Class::Io, msg.text(reason))
    }

    fn parse(&mut self) -> Result<(), Failed> {
        let command = self.command;
        if command.from_stdin {
            let text = std::mem::take(&mut self.stdin);
            let mut out = Vec::new();
            self.vm.show_text("«stdin»", &text, &self.here, &mut out)?;
            self.write(&out)?;
        }
        for input in &command.inputs {
            let mut out = Vec::new();
            if command.from_args {
                self.vm.show_text("«string»", input, &self.here, &mut out)?;
            } else {
                let path = self.path_of(input)?;
                self.vm.show_file(&path, &mut out)?;
            }
            self.write(&out)?;
        }
        Ok(())
    }

    fn open(&mut self, input: &[u8]) -> Result<Word, Failed> {
        if self.command.is_eval && is_flake(input) {
            return self.flake(input);
        }
        let path = self.path_of(input)?;
        self.vm.main_file(&path)
    }

    /// `lookupFileArg` in N/../libcmd/common-eval-args.cc.
    fn path_of(&mut self, input: &[u8]) -> Result<Vec<u8>, Failed> {
        if let Some(name) = input.strip_prefix(b"<").and_then(|rest| rest.strip_suffix(b">"))
            && !name.is_empty()
        {
            return self.find_file(name);
        }
        if is_url(input) {
            return Err(self.vm.unsupported("a file from an URL"));
        }
        let dir = if input.starts_with(b"/") { b"/" } else { &self.here[..] };
        Ok(joined(dir, input))
    }

    /// The value of `FLAKE#ATTRIBUTE`.
    fn flake(&mut self, input: &[u8]) -> Result<Word, Failed> {
        self.vm.eval_installable(&String::from_utf8_lossy(input))
    }

    fn find_file(&mut self, name: &[u8]) -> Result<Vec<u8>, Failed> {
        let search = self.vm.eval_text(b"__nixPath", b"/");
        let search = self.vm.forced(search)?;
        let found = self.vm.find_file(search, name);
        let found = self.vm.forced(found)?;
        Ok(self.vm.heap.as_path(found).expect("a path").to_vec())
    }

    fn find_files(&mut self) -> Result<(), Failed> {
        for name in &self.command.inputs {
            let mut path = self.find_file(name)?;
            if inner_path(&path).is_some() {
                let mut msg = b"'".to_vec();
                write_path(&path, &mut msg);
                return Err(self.vm.failed(Class::Io, Msg::from(msg).text("' has no physical path")));
            }
            path.push(b'\n');
            self.write(&path)?;
        }
        Ok(())
    }

    fn input(&mut self, cell: Word, args: Word) -> Result<(), Failed> {
        let command = self.command;
        let root = self.vm.forced(cell)?;
        if command.attributes.is_empty() {
            return self.result(root, args);
        }
        for path in &command.attributes {
            let value = select(&mut self.vm, root, path, args)?;
            self.result(value, args)?;
        }
        Ok(())
    }

    fn result(&mut self, mut value: Word, args: Word) -> Result<(), Failed> {
        let at = self.vm.place_of_value(value);
        if !self.command.auto_args.is_empty() {
            value = auto_call(&mut self.vm, value, at, args)?;
        }
        let mut out = Vec::new();
        let result = self.format(value, at, &mut out);
        // Nix writes XML while it evaluates, so there is a part of it before an error.
        if result.is_ok() || matches!(self.command.format, Format::Json | Format::Xml) && !out.is_empty() {
            self.write(&out)?;
        }
        result
    }

    /// `at` is the place of the value, or of the function that gave it.
    fn format(&mut self, value: Word, at: Place, out: &mut Vec<u8>) -> Result<(), Failed> {
        let Command { strict, location, .. } = *self.command;
        let mut contexts = Union::default();
        match self.command.format {
            Format::Nix => {
                if strict {
                    self.vm.deep(value)?;
                }
                self.vm.print(value, out)?;
                out.push(b'\n');
            }
            Format::Json => {
                // `nix eval` prints a path as it is. `nix-instantiate` copies it to the store.
                if self.command.is_eval {
                    self.vm.eval_json(value, out, &mut contexts)?;
                } else {
                    self.vm.print_json(value, at, strict, out, &mut contexts)?;
                }
                out.push(b'\n');
            }
            Format::Raw => {
                let what = match self.command.is_eval {
                    true => "while generating the eval command output",
                    false => "while generating the nix-instantiate output",
                };
                self.vm.coerce_for(value, Coerce::COPY, what, out, &mut contexts)?;
            }
            Format::Xml => self.vm.print_xml(value, Xml { strict, location }, out, &mut contexts)?,
        }
        Ok(())
    }

    /// Prints a result when it is sure that no file has an error.
    fn write(&mut self, text: &[u8]) -> Result<(), Failed> {
        self.vm.finish_checks()?;
        if self.vm.has_wrong_code() {
            return Err(Failed);
        }
        self.written += 1;
        if self.written <= self.skip {
            return Ok(());
        }
        let written = std::io::stdout().write_all(text);
        written.map_err(|error| self.vm.failed(Class::Io, format!("cannot write to the standard output: {error}")))
    }
}
