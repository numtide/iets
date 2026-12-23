//! What the program does: it evaluates each input and prints each result.

mod args;
mod select;
mod settings;
mod stats;

use std::io::{Read, Write};

use args::{AutoArg, Command, Format, Stop, Task};
use nixeval::error::{Class, Failed, Msg};
use nixeval::files::joined;
use nixeval::ops::Coerce;
use nixeval::print_xml::Xml;
use nixeval::sys;
use nixeval::vm::{Options, Vm};
use nixeval::word::{Sym, Word};
use settings::{Settings, directory};

/// `arguments` starts with the name of the program. The result is the exit status.
pub fn run(mut arguments: Vec<Vec<u8>>) -> i32 {
    let program = String::from_utf8_lossy(&arguments.remove(0)).into_owned();
    let command = Settings::from_system().map_err(Stop::Usage).and_then(|settings| args::read(arguments, settings));
    let command = match command {
        Ok(command) => command,
        Err(Stop::Help) => return print(args::USAGE.as_bytes()),
        Err(Stop::Version) => {
            return print(format!("{} (Nix) 2.36.0\n", program.rsplit('/').next().unwrap_or_default()).as_bytes());
        }
        Err(Stop::Usage(text)) => {
            eprintln!("error: {text}\nTry '{program} --help' for more information.");
            return 1;
        }
    };
    let mut vm = match Vm::new(options(&command)) {
        Ok(vm) => vm,
        Err(error) => {
            eprintln!("error: cannot start the evaluator: {error}");
            return 1;
        }
    };
    let result = evaluate(&mut vm, &command);
    // An error of a file is older than an error of the evaluation: Nix would have stopped at the import.
    let result = vm.finish_checks().and(result);
    if result.is_err() {
        let mut report = Vec::new();
        vm.report(&mut report, command.settings.show_trace);
        let _ = std::io::stderr().write_all(&report);
    }
    if command.stats {
        eprint!("{}", stats::text(&mut vm));
    }
    // Nobody needs the memory again, so do not spend time on each table.
    std::mem::forget(vm);
    result.is_err() as i32
}

fn print(text: &[u8]) -> i32 {
    std::io::stdout().write_all(text).is_err() as i32
}

fn options(command: &Command) -> Options {
    let default = Options::default();
    let mut options = Options {
        // Nix can then tell a value that is not evaluated from one that is.
        lazy_print: !command.strict && command.format != Format::Raw,
        late: command.late,
        check: command.check.unwrap_or(default.check),
        read_only: command.read_only,
        store_dir: directory(b"NIX_STORE_DIR", &directory(b"NIX_STORE", &default.store_dir)),
        ..default
    };
    command.settings.fill(&mut options, &command.include);
    options
}

fn evaluate(vm: &mut Vm, command: &Command) -> Result<(), Failed> {
    if command.settings.restrict {
        return Err(vm.unsupported("the setting restrict-eval"));
    }
    if command.task == Task::Instantiate {
        return Err(vm.unsupported("nix-instantiate without --eval, --parse or --find-file"));
    }
    let here = sys::current_dir().unwrap_or(b"/".to_vec());
    let args = auto_args(vm, command, &here)?;
    if command.task == Task::FindFile {
        return find_files(vm, command);
    }
    if command.from_stdin {
        let text = read_stdin(vm)?;
        let cell = vm.eval_named("«stdin»".as_bytes(), &text, &here);
        evaluate_input(vm, command, cell, args)?;
    }
    for input in &command.inputs {
        let cell = if command.from_args { vm.eval_text(input, &here) } else { open(vm, input, &here)? };
        evaluate_input(vm, command, cell, args)?;
    }
    Ok(())
}

/// A set with the values of `--arg` and the like. A text is an expression that is not evaluated yet.
fn auto_args(vm: &mut Vm, command: &Command, here: &[u8]) -> Result<Word, Failed> {
    let mut entries: Vec<(Sym, Word)> = Vec::new();
    for (name, arg) in &command.auto_args {
        let cell = match arg {
            AutoArg::Expression(text) => {
                let cell = vm.eval_text(text, here);
                if cell == nixeval::word::ERR {
                    return Err(Failed);
                }
                cell
            }
            AutoArg::Text(text) => vm.heap.string(text, 0),
            AutoArg::Stdin => {
                let text = read_stdin(vm)?;
                vm.heap.string(&text, 0)
            }
            AutoArg::File(path) => {
                let text = sys::read_file(path).map_err(|error| cannot_open(vm, path, error))?;
                vm.heap.string(&text, 0)
            }
        };
        entries.push((vm.syms.intern(name), cell));
    }
    Ok(vm.set_of(&mut entries, 0))
}

fn cannot_open(vm: &mut Vm, path: &[u8], error: std::io::Error) -> Failed {
    let text = error.to_string();
    let reason = text.split(" (os error").next().unwrap_or_default();
    vm.failed(Class::Io, Msg::new("opening file \"").bytes(path).text("\": ").text(reason))
}

fn read_stdin(vm: &mut Vm) -> Result<Vec<u8>, Failed> {
    let mut text = Vec::new();
    match std::io::stdin().read_to_end(&mut text) {
        Ok(_) => Ok(text),
        Err(error) => Err(vm.failed(Class::Io, format!("reading the standard input: {error}"))),
    }
}

/// The cell of a file. `lookupFileArg` in N/../libcmd/common-eval-args.cc.
fn open(vm: &mut Vm, input: &[u8], here: &[u8]) -> Result<Word, Failed> {
    if let Some(name) = input.strip_prefix(b"<").and_then(|rest| rest.strip_suffix(b">"))
        && !name.is_empty()
    {
        let path = find_file(vm, name)?;
        return Ok(vm.import(&path));
    }
    if settings::is_url(input) {
        return Err(vm.unsupported("a file from an URL"));
    }
    let path = if input.starts_with(b"/") { joined(b"/", input) } else { joined(here, input) };
    Ok(vm.import(&path))
}

fn find_file(vm: &mut Vm, name: &[u8]) -> Result<Vec<u8>, Failed> {
    let search = vm.eval_text(b"__nixPath", b"/");
    let search = vm.forced(search)?;
    let found = vm.find_file(search, name);
    let found = vm.forced(found)?;
    Ok(vm.heap.as_path(found).expect("a path").to_vec())
}

fn find_files(vm: &mut Vm, command: &Command) -> Result<(), Failed> {
    for name in &command.inputs {
        let mut path = find_file(vm, name)?;
        path.push(b'\n');
        write(vm, &path)?;
    }
    Ok(())
}

fn evaluate_input(vm: &mut Vm, command: &Command, cell: Word, args: Word) -> Result<(), Failed> {
    if command.task == Task::Parse {
        // The cell is an error if the text is not correct.
        return if cell == nixeval::word::ERR { Err(Failed) } else { Err(vm.unsupported("--parse")) };
    }
    let root = vm.forced(cell)?;
    let whole = [Vec::new()];
    let paths = if command.attributes.is_empty() { &whole[..] } else { &command.attributes[..] };
    for path in paths {
        let mut value = select::select(vm, root, path, args)?;
        if !command.auto_args.is_empty() {
            value = select::auto_call(vm, value, args)?;
        }
        let mut out = Vec::new();
        let result = format(vm, command, value, &mut out);
        if result.is_err() && command.format != Format::Xml {
            return result;
        }
        // Nix writes XML while it evaluates, so there is a part of it before an error.
        write(vm, &out)?;
        result?;
    }
    Ok(())
}

fn format(vm: &mut Vm, command: &Command, value: Word, out: &mut Vec<u8>) -> Result<(), Failed> {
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
            vm.print_json(value, command.strict, out, &mut context)?;
            out.push(b'\n');
        }
        Format::Raw => {
            let result = vm.coerce(value, Coerce::COPY, out, &mut context);
            vm.explain(result, "while generating the nix-instantiate output")?;
        }
        Format::Xml => {
            let how = Xml { strict: command.strict, location: command.location };
            vm.print_xml(value, how, out, &mut context)?;
        }
    }
    Ok(())
}

/// Writes a result when it is sure that no file has an error.
fn write(vm: &mut Vm, text: &[u8]) -> Result<(), Failed> {
    vm.finish_checks()?;
    let written = std::io::stdout().write_all(text);
    written.map_err(|error| vm.failed(Class::Io, format!("writing to the standard output: {error}")))
}
