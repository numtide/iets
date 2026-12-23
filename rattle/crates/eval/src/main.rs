//! The program: a part of the options of `nix-instantiate --eval`.
//!
//! STAND-IN (team G): the options of `USAGE`, and no others.

use std::io::Write;
use std::process::ExitCode;

use nixeval::check::CheckMode;
use nixeval::error::Failed;
use nixeval::files::joined;
use nixeval::ops::Coerce;
use nixeval::sys;
use nixeval::vm::{Options, Vm};
use nixeval::word::{ERR, Word};

const USAGE: &str = "usage: nixeval --eval [OPTION…] [FILE | -E EXPRESSION]
       nixeval eval [--json | --raw] [--impure] FLAKE#ATTRIBUTE
  --strict  --json  --raw  --xml  -A, --attr PATH  -I [PREFIX=]PATH  --readonly-mode  --pure-eval
  --show-trace  --trace-verbose  --extra-experimental-features NAMES
  --check off|helpers|all  --no-late  --stats
";

/// The evaluator uses native recursion, up to 10,000 levels.
const STACK: usize = 1 << 30;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Nix,
    Json,
    Raw,
    Xml,
}

struct Command {
    options: Options,
    format: Format,
    strict: bool,
    show_trace: bool,
    stats: bool,
    attribute: String,
    expression: bool,
    /// The input is a flake and an attribute.
    flake: bool,
    input: String,
}

fn main() -> ExitCode {
    let command = match read_args(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(problem) => {
            eprint!("error: {problem}\n{USAGE}");
            return ExitCode::from(1);
        }
    };
    native::fault::catch(1);
    native::stack::with_stack(STACK, move || run(command))
}

fn read_args(mut args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut command = Command {
        options: Options { lazy_print: true, ..Options::default() },
        format: Format::Nix,
        strict: false,
        show_trace: false,
        stats: false,
        attribute: String::new(),
        expression: false,
        flake: false,
        input: String::new(),
    };
    let mut search = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match &*arg {
            "--eval" | "--readonly-mode" | "--read-write-mode" => {}
            "eval" if command.input.is_empty() && !command.expression => {
                command.flake = true;
                command.options.pure = true;
                command.options.features.extend(["nix-command", "flakes"].map(String::from));
            }
            // This evaluator has no cache and one worker.
            "--no-cache" => {}
            "--workers" => drop(value()?),
            "--impure" => command.options.pure = false,
            "--strict" => command.strict = true,
            "--json" => command.format = Format::Json,
            "--raw" => command.format = Format::Raw,
            "--xml" => command.format = Format::Xml,
            "--pure-eval" => command.options.pure = true,
            "--show-trace" => command.show_trace = true,
            "--trace-verbose" => command.options.trace_verbose = true,
            "--no-late" => command.options.late = false,
            "--stats" => command.stats = true,
            "-E" | "--expr" => command.expression = true,
            "-A" | "--attr" => command.attribute = value()?,
            "-I" => search.push(value()?),
            "--extra-experimental-features" => {
                command.options.features.extend(value()?.split_whitespace().map(String::from));
            }
            "--check" => command.options.check = check_mode(&value()?)?,
            _ if arg.starts_with('-') && arg.len() > 1 => return Err(format!("unrecognised flag '{arg}'")),
            _ => command.input = arg,
        }
    }
    if command.strict || command.format != Format::Nix {
        command.options.lazy_print = false;
    }
    if !command.options.pure {
        let from_env = sys::env(b"NIX_PATH").unwrap_or_default();
        search
            .extend(String::from_utf8_lossy(&from_env).split(':').filter(|entry| !entry.is_empty()).map(String::from));
    }
    command.options.search_path = search.iter().map(|entry| search_entry(entry)).collect();
    Ok(command)
}

fn check_mode(name: &str) -> Result<CheckMode, String> {
    match name {
        "off" => Ok(CheckMode::Off),
        "helpers" => Ok(CheckMode::Helpers),
        "all" => Ok(CheckMode::All),
        _ => Err(format!("unknown mode '{name}' for --check")),
    }
}

fn search_entry(entry: &str) -> (Vec<u8>, Vec<u8>) {
    let (prefix, path) = entry.split_once('=').unwrap_or(("", entry));
    (prefix.as_bytes().to_vec(), path.as_bytes().to_vec())
}

fn run(command: Command) -> ExitCode {
    let mut vm = match Vm::new(command.options.clone()) {
        Ok(vm) => vm,
        Err(error) => {
            eprintln!("error: cannot start the evaluator: {error}");
            return ExitCode::from(1);
        }
    };
    let mut out = Vec::new();
    let result = evaluate(&mut vm, &command, &mut out);
    let result = vm.finish_checks().and(result);
    if command.stats {
        print_stats(&vm);
    }
    let code = match result {
        Ok(()) => {
            let written = std::io::stdout().write_all(&out);
            if written.is_ok() { 0 } else { 1 }
        }
        Err(Failed) => {
            let mut report = Vec::new();
            vm.report(&mut report, command.show_trace);
            let _ = std::io::stderr().write_all(&report);
            1
        }
    };
    // Nobody needs the memory again, so do not spend time on each table.
    std::process::exit(code)
}

fn evaluate(vm: &mut Vm, command: &Command, out: &mut Vec<u8>) -> Result<(), Failed> {
    let here = sys::current_dir().unwrap_or_else(|_| b"/".to_vec());
    let input = command.input.as_bytes();
    let cell = if command.flake {
        vm.eval_installable(&command.input)?
    } else if command.expression {
        vm.eval_text(input, &here)
    } else if input.starts_with(b"/") {
        vm.import(input)
    } else {
        vm.import(&joined(&here, input))
    };
    let mut value = vm.forced(cell)?;
    for name in command.attribute.split('.').filter(|name| !name.is_empty()) {
        value = select(vm, value, name)?;
    }
    value = auto_call(vm, value)?;
    let mut context = 0;
    match command.format {
        Format::Nix => {
            if command.strict {
                vm.deep(value)?;
            }
            vm.print(value, out)?;
            out.push(b'\n');
        }
        Format::Json => {
            vm.json(value, false, out, &mut context)?;
            out.push(b'\n');
        }
        Format::Raw => vm.coerce(value, Coerce::PLAIN, out, &mut context)?,
        Format::Xml => vm.xml(value, out, &mut context)?,
    }
    Ok(())
}

fn select(vm: &mut Vm, value: Word, name: &str) -> Result<Word, Failed> {
    let value = auto_call(vm, value)?;
    let set = vm.need_set(value)?;
    let name = vm.syms.intern(name.as_bytes());
    let cell = vm.need_attr(set, name)?;
    vm.forced(cell)
}

/// Calls a function that has a default for each name.
fn auto_call(vm: &mut Vm, value: Word) -> Result<Word, Failed> {
    let Some((body, _)) = vm.heap.lambda(value) else { return Ok(value) };
    let form = vm.code.body(body).form;
    let has_defaults = |form: &nixeval::code::Form| form.defaults.iter().all(|&default| default != nixeval::word::NONE);
    if form == nixeval::word::NONE || !has_defaults(&vm.code.forms[form as usize]) {
        return Ok(value);
    }
    match vm.call(value, &[nixeval::word::EMPTY_SET]) {
        ERR => Err(Failed),
        value => Ok(value),
    }
}

fn print_stats(vm: &Vm) {
    let (objects, thunks) = vm.heap.used();
    eprintln!("objects {} KB, thunks {} KB", objects >> 10, thunks >> 10);
    eprintln!("files {}, symbols {}, shapes {}", vm.files.len(), vm.syms.len(), vm.shapes.len());
    eprintln!("bodies {}, late {}, code words {}", vm.code.bodies.len(), vm.code.lates.len(), vm.code.len());
    eprintln!("derivations {}, bytes {}", vm.drvs.count, vm.drvs.bytes);
    #[cfg(feature = "stats")]
    eprintln!("{:?}", vm.heap.counts);
}
