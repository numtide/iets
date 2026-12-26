//! How many threads evaluate, and what the tests can set.

use nixeval::builtins::messages::{self, Level};
use nixeval::check::CheckMode;
use nixeval::par::Settings;
use nixeval::sys;
use nixeval::vm::{Lint, Options};

use super::args::{Command, Task};

/// The number of threads for a command without `--workers`.
const WORKERS: &[u8] = b"NIXEVAL_WORKERS";
/// `Settings::batch` and `Settings::start`. With 1 and 0, nearly each cell is a task of its own.
const BATCH: &[u8] = b"NIXEVAL_BATCH";
const START: &[u8] = b"NIXEVAL_START";

fn number(name: &[u8]) -> Option<u32> {
    String::from_utf8(sys::env(name)?).ok()?.parse().ok()
}

pub fn threads(command: &Command, options: &Options) -> Settings {
    // Some things need the order of a sequential evaluation all the time.
    let is_ordered = command.task != Task::Eval
        || options.check == CheckMode::All
        || [options.lint_urls, options.lint_short_paths, options.lint_absolute_paths] != [Lint::Ignore; 3]
        || messages::shows(Level::Talkative);
    // Each thread needs its own part of the address space.
    if is_ordered || sys::has_address_limit() {
        return Settings::with_threads(1);
    }
    let processors = || std::thread::available_parallelism().map_or(1, |count| count.get());
    let settings = match command.workers.or_else(|| number(WORKERS)) {
        Some(count) => Settings::with_threads(count),
        None => Settings::for_processors(processors()),
    };
    Settings {
        batch: number(BATCH).filter(|&batch| batch > 0).unwrap_or(settings.batch),
        start: number(START).unwrap_or(settings.start),
        ..settings
    }
}
