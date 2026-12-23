//! Random Nix programs, and a comparison of two evaluators on them. `run.sh` is the usual way to call it.

mod data;
mod make;
mod outcome;
mod random;
mod reduce;
mod state;
mod tree;
mod types;

use std::collections::HashMap;
use std::io::Write;

use outcome::{Answer, Difference, Outcome, Programs, append, compare};
use tree::{Tree, to_text};
use types::{PLAIN, Signature};

const USAGE: &str = "usage: fuzz show SEED FIRST COUNT      prints programs
       fuzz hunt SEED FIRST COUNT      compares both evaluators, and makes the differences small
       fuzz text FILE..                compares both on the text of files
The environment has ORACLE, BATCH, WORK (a folder), GROUP, MODE, REPORT (a file), PLACES (1: compare traces, too)
and STATE (1: programs that show what an operation evaluated).";

/// So many programs go to the evaluators at once.
const ROUND: usize = 500;
/// So many differences of one kind get small.
const EXAMPLES: usize = 2;

fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let number = |text: &str| text.parse::<u64>().expect("a number");
    match words[..] {
        ["show", seed, first, count] => show(number(seed), number(first), number(count)),
        ["hunt", seed, first, count] => {
            std::process::exit(Hunt::new().run(number(seed), number(first), number(count)) as i32)
        }
        ["text", ref files @ ..] => compare_files(files),
        _ => eprintln!("{USAGE}"),
    }
}

fn variable(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or(default.to_string())
}

fn programs() -> Programs {
    Programs {
        oracle: variable("ORACLE", "oracle"),
        batch: variable("BATCH", "batch"),
        mode: variable("MODE", "helpers"),
        group: variable("GROUP", "1").parse().expect("a number"),
        work: variable("WORK", "."),
    }
}

/// The program with this number, as its format and a tree.
fn program(seed: u64, number: u64, signatures: &[Signature]) -> (char, Tree) {
    if is_on("STATE") { state::program(seed, number, signatures) } else { make::program(seed, number, signatures) }
}

fn is_on(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| value == "1")
}

fn signatures() -> Vec<Signature> {
    let more = if is_on("STATE") { state::MORE } else { "" };
    types::signatures(PLAIN).into_iter().chain(types::signatures(more)).collect()
}

fn source(seed: u64, number: u64, signatures: &[Signature]) -> String {
    let (format, tree) = program(seed, number, signatures);
    format!("{format}{}", to_text(&tree, make::style(seed, number)))
}

fn show(seed: u64, first: u64, count: u64) {
    let signatures = signatures();
    let mut out = std::io::stdout().lock();
    for number in first..first + count {
        writeln!(out, "{}", source(seed, number, &signatures)).expect("standard output");
    }
}

fn compare_files(files: &[&str]) {
    let texts: Vec<String> = files.iter().map(|path| std::fs::read_to_string(path).expect("a text")).collect();
    let (theirs, own) = programs().answers(&texts);
    for ((path, a), b) in files.iter().zip(&theirs).zip(&own) {
        println!("{path}: {:?}\n{}", compare(a, b), both(a, b, true));
    }
}

fn both(theirs: &Answer, own: &Answer, full: bool) -> String {
    let side = |answer: &Answer| {
        let mut text = answer.outcome.show();
        if let (true, Outcome::Error { report, .. }) = (full, &answer.outcome) {
            text = format!("{text}\n{}", String::from_utf8_lossy(report));
        }
        if !answer.lines.is_empty() {
            text = format!("{text}\n~ {}", String::from_utf8_lossy(&answer.lines).trim_end());
        }
        text
    };
    format!("  Nix: {}\n  own: {}", side(theirs), side(own))
}

/// The first words that are different, without the content of texts and numbers.
fn first_difference(a: &[u8], b: &[u8]) -> [String; 2] {
    let pairs = outcome::words(a).into_iter().zip(outcome::words(b));
    let (a, b) = pairs.into_iter().find(|(a, b)| a != b).unwrap_or((b"the end", b"the end"));
    [a, b].map(|word| match word[0] {
        b'"' => "a text".to_string(),
        b'0'..=b'9' | b'-' => "a number".to_string(),
        _ => String::from_utf8_lossy(word).into_owned(),
    })
}

struct Hunt {
    signatures: Vec<Signature>,
    programs: Programs,
    /// Programs that run alone.
    alone: Programs,
    report: String,
    places: bool,
    /// How often each kind of difference came.
    kinds: HashMap<String, usize>,
}

impl Hunt {
    fn new() -> Hunt {
        let mut alone = programs();
        alone.group = 1;
        Hunt {
            signatures: signatures(),
            programs: programs(),
            alone,
            report: variable("REPORT", "/dev/stdout"),
            places: is_on("PLACES"),
            kinds: HashMap::new(),
        }
    }

    /// Whether there is a difference.
    fn run(&mut self, seed: u64, first: u64, count: u64) -> bool {
        let (mut values, mut errors, mut unknown, mut repeated, mut late) = (0, 0, 0, 0, 0);
        let mut at = first;
        while at < first + count {
            let round = ROUND.min((first + count - at) as usize);
            let texts: Vec<String> = (0..round as u64).map(|i| source(seed, at + i, &self.signatures)).collect();
            let (theirs, own) = self.programs.answers(&texts);
            // The group of a program without an answer. Then only one of the two starts again without the names from before.
            let mut broken = None;
            for i in 0..round {
                let group = i / self.programs.group;
                if !theirs[i].outcome.has_answer() {
                    broken = Some(group);
                }
                match theirs[i].outcome {
                    Outcome::Value(_) => values += 1,
                    Outcome::Error { .. } => errors += 1,
                    _ => unknown += 1,
                }
                let Some(difference) = compare(&theirs[i], &own[i]) else {
                    continue;
                };
                if broken == Some(group) && theirs[i].outcome.has_answer() {
                    let (theirs, own) = self.alone.answers(&texts[i..=i]);
                    if compare(&theirs[0], &own[0]).is_none() {
                        continue;
                    }
                }
                repeated += (difference == Difference::Repeated) as usize;
                late += (difference == Difference::LateCheck) as usize;
                if self.is_wanted(difference) {
                    self.examine(seed, at + i as u64, &texts[i], difference, &theirs[i], &own[i]);
                }
            }
            at += round as u64;
        }
        let found: usize = self.kinds.values().sum();
        println!(
            "seed {seed}, {first}+{count}: {values} values, {errors} errors, {unknown} without an answer, {repeated} «repeated», {late} with a late check, {found} different"
        );
        let mut kinds: Vec<_> = self.kinds.iter().collect();
        kinds.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
        for (kind, count) in kinds {
            println!("  {count:5} {kind}");
        }
        found > 0
    }

    fn is_wanted(&self, difference: Difference) -> bool {
        difference < Difference::Place || self.places && difference == Difference::Place
    }

    fn examine(&mut self, seed: u64, number: u64, text: &str, difference: Difference, theirs: &Answer, own: &Answer) {
        let kind = kind_of(difference, theirs, own);
        let count = self.kinds.entry(kind.clone()).or_default();
        *count += 1;
        if *count > EXAMPLES {
            return;
        }
        let (format, tree) = program(seed, number, &self.signatures);
        let start = format!("{format}{}", to_text(&tree, None));
        let (a, b) = self.alone.answers(&[text.to_string(), start]);
        let again: Vec<bool> =
            (0..2).map(|i| compare(&a[i], &b[i]).is_some_and(|found| kind_of(found, &a[i], &b[i]) == kind)).collect();
        let head = format!("## seed {seed}, number {number}: {kind}\n");
        let small = match again[..] {
            [_, true] => {
                let (tree, a, b) = self.reduced(tree, format, &kind, (a[1].clone(), b[1].clone()));
                format!("{format} {}\n{}\n", to_text(&tree, None), both(&a, &b, difference == Difference::Place))
            }
            [true, _] => format!("only with this white space: {text}\n{}\n", both(theirs, own, false)),
            _ => format!("only after other programs: {text}\n{}\n", both(theirs, own, false)),
        };
        append(&self.report, &format!("{head}{small}\n"));
    }

    fn reduced(
        &self,
        mut tree: Tree,
        format: char,
        kind: &str,
        mut answers: (Answer, Answer),
    ) -> (Tree, Answer, Answer) {
        loop {
            let size = reduce::size(&tree);
            let steps: Vec<Tree> =
                reduce::smaller(&tree).into_iter().filter(|step| reduce::size(step) < size).collect();
            let mut next = None;
            for steps in steps.chunks(100) {
                let texts: Vec<String> = steps.iter().map(|step| format!("{format}{}", to_text(step, None))).collect();
                let (theirs, own) = self.alone.answers(&texts);
                next = (0..steps.len()).find(|&i| {
                    compare(&theirs[i], &own[i]).is_some_and(|found| kind_of(found, &theirs[i], &own[i]) == kind)
                });
                if let Some(i) = next {
                    tree = steps[i].clone();
                    answers = (theirs[i].clone(), own[i].clone());
                    break;
                }
            }
            if next.is_none() {
                return (tree, answers.0, answers.1);
            }
        }
    }
}

/// Differences with the same text here have probably the same cause.
fn kind_of(difference: Difference, theirs: &Answer, own: &Answer) -> String {
    if let (Difference::Value, Outcome::Value(a), Outcome::Value(b)) = (difference, &theirs.outcome, &own.outcome) {
        let [a, b] = first_difference(a, b);
        return format!("{difference:?}: {a} | {b}");
    }
    let side = |answer: &Answer| match &answer.outcome {
        Outcome::Value(_) => "a value".to_string(),
        Outcome::Error { class, message, .. } => {
            let message = String::from_utf8_lossy(message);
            let words =
                message.split([' ', '\'', '"', ':']).filter(|word| word.chars().all(|c| c.is_ascii_lowercase()));
            format!("{class} {}", words.take(6).collect::<Vec<_>>().join(" "))
        }
        Outcome::Slow => "slow".to_string(),
        Outcome::Crash => "crash".to_string(),
    };
    format!("{difference:?}: {} | {}", side(theirs), side(own))
}
