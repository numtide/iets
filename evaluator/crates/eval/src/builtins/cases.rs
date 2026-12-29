//! Compares results with those of Nix. `src/cases/run.sh` records them. It also compares what this test does not: the
//! traces and the warnings.

use std::io::ErrorKind;

use crate::testing::{eval_as_program, many};
use crate::vm::Options;

const FILES: [(&str, &str); 18] = [
    ("basics", include_str!("../cases/basics.txt")),
    ("numbers", include_str!("../cases/numbers.txt")),
    ("lists", include_str!("../cases/lists.txt")),
    ("sets", include_str!("../cases/sets.txt")),
    ("strings", include_str!("../cases/strings.txt")),
    ("json", include_str!("../cases/json.txt")),
    ("regex", include_str!("../cases/regex.txt")),
    ("toml", include_str!("../cases/toml.txt")),
    ("random", include_str!("../cases/random.txt")),
    ("versions", include_str!("../cases/versions.txt")),
    ("xml", include_str!("../cases/xml.txt")),
    ("fuzz", include_str!("../cases/fuzz.txt")),
    ("order", include_str!("../cases/order.txt")),
    ("flakes", include_str!("../cases/flakes.txt")),
    ("state", include_str!("../cases/state.txt")),
    ("argument_order", include_str!("../cases/argument_order.txt")),
    ("toml_order", include_str!("../cases/toml_order.txt")),
    ("pure", include_str!("../cases/pure.txt")),
];

const PRELUDE: &str = include_str!("../cases/prelude.txt");
const RANDOM: &str = include_str!("../cases/random.nix");

fn complete(expression: &str) -> String {
    if expression.starts_with("random ") {
        format!("let random = {RANDOM}; in {expression}")
    } else {
        format!("{} {expression}", PRELUDE.trim_end())
    }
}

/// The value, or `error: ` and the message.
fn expected(result: &str) -> String {
    let lines = |mark: &str| {
        let lines: Vec<&str> = result.lines().filter_map(|line| line.strip_prefix(mark)).collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    };
    lines("= ").unwrap_or_else(|| format!("error: {}", lines("!").unwrap_or_default()))
}

/// The program writes spaces for a tab, and it cuts colors, and spaces at the end of a line.
fn words(text: &str) -> Vec<&str> {
    text.trim_end_matches("\x1b[0m").split_whitespace().collect()
}

fn is_same(result: &str, expected: &str) -> bool {
    if expected.starts_with("error: ") { words(result) == words(expected) } else { result == expected }
}

#[test]
fn recorded_results() {
    check_with(1);
}

#[test]
fn recorded_results_with_threads() {
    check_with(4);
}

fn check_with(threads: u32) {
    // As the program: a test thread has a small stack.
    native::stack::with_stack(1 << 30, move || check(&FILES, threads));
}

/// Nix recorded the cases with `/proc/1` as a user who cannot read it. In a build sandbox, that process is our own.
fn needs_a_foreign_process(expression: &str) -> bool {
    let is_foreign =
        || std::fs::read("/proc/1/environ").is_err_and(|error| error.kind() == ErrorKind::PermissionDenied);
    expression.contains("/proc/1/") && !is_foreign()
}

/// ARM gives the result of `inf - inf` no sign, and on Linux for ARM, a `char` has none.
fn of_this_processor(file: &str, result: &str) -> String {
    match file {
        "numbers" if cfg!(target_arch = "aarch64") => result.replace("-nan", "nan"),
        "regex" if std::ffi::c_char::MIN == 0 => result.replace("! invalid regular expression '[a-é]'", "= [ ]"),
        _ => result.to_string(),
    }
}

/// The result of Nix on macOS, if it is another one there.
fn on_macos(expression: &str) -> Option<&'static str> {
    if cfg!(not(target_os = "macos")) {
        return None;
    }
    let mut cases = include_str!("../cases/macos/results.txt").split("\n> ").skip(1);
    cases.find_map(|case| case.strip_prefix(expression)?.strip_prefix('\n'))
}

fn check(files: &[(&str, &str)], threads: u32) {
    let mut wrong = Vec::new();
    for (file, text) in files {
        for case in format!("\n{text}").split("\n> ").skip(1) {
            let (expression, result) = case.split_once('\n').unwrap_or((case, ""));
            if needs_a_foreign_process(expression) {
                continue;
            }
            let mut options = Options { threads: many(threads), ..Options::default() };
            for (mark, feature) in [("#timestamps", "parse-toml-timestamps"), ("#flakes", "flakes")] {
                if expression.contains(mark) {
                    options.features.push(feature.to_string());
                }
            }
            options.pure = expression.contains("#pure");
            let strict = !expression.contains("#lazy");
            let result = on_macos(expression).map_or_else(|| of_this_processor(file, result), str::to_string);
            let result = (expected(&result), eval_as_program(options, &complete(expression), strict));
            if !is_same(&result.1, &result.0) {
                wrong.push(format!("{file}: {expression}\n  Nix: {}\n  own: {}", result.0, result.1));
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong results\n{}", wrong.len(), wrong.join("\n"));
}
