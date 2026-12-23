//! The command line: options, settings, and what the program does with them.

mod args;
mod evaluation;
mod select;
mod settings;
mod stats;

use std::io::Write;

use args::{Command, Stop};
use evaluation::Evaluation;
use nixeval::builtins::messages::{self, log};
use nixeval::check::CheckMode;
use nixeval::error::Class;
use nixeval::vm::Options;
use settings::{Settings, directory};

/// `arguments` starts with the name of the program. The result is the exit status.
pub fn run(mut arguments: Vec<Vec<u8>>) -> i32 {
    let program = String::from_utf8_lossy(&arguments.remove(0)).into_owned();
    let command = Settings::from_system().and_then(|settings| args::read(arguments, settings));
    let result = match command {
        Ok(command) => execute(&command, &program),
        Err(Stop::Help) => print(args::USAGE),
        Err(Stop::Version) => print(&format!("{} (Nix) 2.36.0\n", program.rsplit('/').next().unwrap_or_default())),
        Err(Stop::Usage(text)) => Err([format!("error: {text}\n"), help_text(&program)].concat().into_bytes()),
        Err(Stop::Failure(text)) => Err(format!("error: {text}\n").into_bytes()),
    };
    let Err(report) = result else { return 0 };
    log(report.strip_suffix(b"\n").unwrap_or(&report));
    1
}

fn help_text(program: &str) -> String {
    format!("Try '{program} --help' for more information.\n")
}

fn print(text: &str) -> Result<(), Vec<u8>> {
    std::io::stdout().write_all(text.as_bytes()).map_err(|error| format!("error: {error}\n").into_bytes())
}

/// The error is a report for the user.
fn execute(command: &Command, program: &str) -> Result<(), Vec<u8>> {
    let cannot = |what: &str, error: std::io::Error| format!("error: cannot {what}: {error}\n").into_bytes();
    let stdin = evaluation::read_stdin(command).map_err(|error| cannot("read the standard input", error))?;
    let mut options = options(command);
    let mut written = 0;
    loop {
        let start = Evaluation::new(command, options.clone(), stdin.clone(), written);
        let mut evaluation = start.map_err(|error| cannot("start the evaluator", error))?;
        let result = evaluation.run();
        let class = evaluation.vm.error.current.class;
        // Only the order of Nix gives the same first error. Without it, a failure is no sure result.
        let needs_order = result.is_err()
            && class != Class::Unsupported
            && options.check == CheckMode::Helpers
            && command.check.is_none();
        if evaluation.vm.has_wrong_code() || needs_order {
            options.late &= !evaluation.vm.has_wrong_code();
            if needs_order {
                options.check = CheckMode::All;
            }
            written = evaluation.written;
            messages::start_again();
            continue;
        }
        if command.stats {
            eprint!("{}", stats::text(&mut evaluation.vm));
        }
        let is_usage = class == Class::Usage;
        // Nobody needs the memory again, so do not spend time on each table.
        std::mem::forget(evaluation);
        return result.map_err(|mut report| {
            if is_usage {
                report.extend_from_slice(help_text(program).as_bytes());
            }
            report
        });
    }
}

fn options(command: &Command) -> Options {
    let default = Options::default();
    let mut options = Options {
        late: command.late,
        check: command.check.unwrap_or(default.check),
        read_only: command.read_only,
        store_dir: directory(b"NIX_STORE_DIR", &directory(b"NIX_STORE", &default.store_dir)),
        ..default
    };
    command.settings.fill(&mut options, &command.include);
    options
}
