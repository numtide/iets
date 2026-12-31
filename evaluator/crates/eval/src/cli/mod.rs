//! The command line: options, settings, and what the program does with them.

mod args;
mod counts;
mod evaluation;
mod select;
mod settings;
mod stats;
mod threads;

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;

use args::{Command, Stop};
use evaluation::Evaluation;
use native::cache::{self, Folder, Place};
use nixeval::builtins::messages::{self, log};
use nixeval::check::CheckMode;
use nixeval::error::Class;
use nixeval::par;
use nixeval::sys;
use nixeval::vm::{Options, Vm};
use settings::{Settings, directory};
use threads::threads;

/// `arguments` starts with the name of the program. The result is the exit status.
pub fn run(mut arguments: Vec<Vec<u8>>) -> i32 {
    let program = String::from_utf8_lossy(&arguments.remove(0)).into_owned();
    let command = Settings::from_system().and_then(|settings| args::read(arguments, settings));
    let command = command.and_then(|command| options(&command).map(|options| (command, options)));
    let result = match command {
        Ok((command, options)) => execute(&command, options, &program),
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
fn execute(command: &Command, mut options: Options, program: &str) -> Result<(), Vec<u8>> {
    let cannot = |what: &str, error: std::io::Error| format!("error: cannot {what}: {error}\n").into_bytes();
    let stdin = evaluation::read_stdin(command).map_err(|error| cannot("read the standard input", error))?;
    counts::start();
    let mut written = 0;
    loop {
        let start = Evaluation::new(command, options.clone(), stdin.clone(), written);
        let mut evaluation = start.map_err(|error| cannot("start the evaluator", error))?;
        let mut result = evaluation.run();
        if result.is_err()
            && evaluation.vm.has_second_pass()
            && reason_to_start(&evaluation.vm, &options, false).is_none()
        {
            counts::note("# second pass");
            result = messages::quietly(|| evaluation.run_alone(stdin.clone()));
        }
        counts::note_work(&mut evaluation.vm);
        let class = evaluation.vm.error.current.class;
        if let Some(why) = reason_to_start(&evaluation.vm, &options, result.is_err()) {
            counts::note(&format!("again {why}\n# {}", evaluation.vm.reason_for_order()));
            let has_late_error = evaluation.vm.has_late_error();
            options.threads = par::Settings::with_threads(1);
            options.heap_step = usize::MAX;
            options.late &= !evaluation.vm.has_wrong_code();
            if has_late_error {
                options.check = CheckMode::All;
            }
            written = evaluation.printed();
            messages::start_again();
            continue;
        }
        if command.stats {
            eprint!("{}", stats::text(&mut evaluation.vm));
        }
        let is_usage = class == Class::Usage;
        // The folder is for tests, and most of their files are small.
        evaluation.vm.keep_image_if(|new, _| new != 0);
        par::wait_idle(&mut evaluation.vm);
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

/// Why the results of this evaluation are of no use, in one word.
fn reason_to_start(vm: &Vm, options: &Options, has_failed: bool) -> Option<&'static str> {
    if vm.has_wrong_code() {
        Some("code")
    } else if vm.has_late_error() && options.check != CheckMode::All {
        Some("error")
    } else if vm.needs_order() || has_failed && vm.has_forgotten() {
        Some("order")
    } else {
        None
    }
}

/// `Options::heap_step` in MiB.
const HEAP_STEP: &[u8] = b"NIXEVAL_HEAP_STEP";

fn heap_step() -> Option<usize> {
    number_in(HEAP_STEP)?.checked_mul(1 << 20)
}

fn number_in(variable: &[u8]) -> Option<usize> {
    String::from_utf8(sys::env(variable)?).ok()?.parse().ok()
}

/// A folder for compiled code. See `image.rs`.
const CODE: &[u8] = b"NIXEVAL_CODE";

/// `Options::collect_stress`.
const COLLECT_STRESS: &[u8] = b"NIXEVAL_COLLECT_STRESS";

fn options(command: &Command) -> Result<Options, Stop> {
    let code = sys::env(CODE).filter(|folder| !folder.is_empty());
    cache::set_place(code.map(|folder| Place::Folder(Folder::new(OsString::from_vec(folder).into()))));
    let default = Options::default();
    let mut options = Options {
        late: command.late,
        check: command.check.unwrap_or(CheckMode::Cached),
        read_only: command.read_only,
        show_trace: command.settings.show_trace,
        heap_step: heap_step().unwrap_or(default.heap_step),
        store_dir: directory(b"NIX_STORE_DIR", &directory(b"NIX_STORE", &default.store_dir)),
        store: command.settings.store(command.eval_store.as_deref())?,
        ..default
    };
    command.settings.fill(&mut options, &command.include);
    options.threads = threads(command, &options);
    options.collect_stress = number_in(COLLECT_STRESS).unwrap_or(0) as u32;
    Ok(options)
}
