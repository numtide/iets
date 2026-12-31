//! Shows what the front end of the evaluator does with a text. `front.sh` compares it with Nix.

mod fuzz;

use std::collections::HashSet;
use std::io::Write;
use std::time::Instant;

use nixeval::exact::{self, Reading, Warning};
use nixeval::lex::{Dialect, Lexer, Tok};
use nixeval::padded::{Padded, PaddedCopy};
use nixeval::parse::{SyntaxError, Tree, parse, parse_to_show};
use nixeval::pos::line_col;
use nixeval::quick::Quick;
use nixeval::show::show;
use nixeval::skip::{groups_are_right, is_short_value, skip_group, skip_value};
use nixeval::sym::Syms;
use nixeval::word::{NONE, Sym};
use nixeval::words::each_name;

const USAGE: &str = "usage: frontprobe show|check FILE..   the tree, or the error, of each file
       frontprobe answer FILE..        what Nix printed, in the form of `show`
       frontprobe change SEED COUNT DIR FILE..  writes changed files as DIR/N.nix
       frontprobe compare FILE..       compares `show` for A.nix with the output of Nix in A.out
       frontprobe agree FILE..         the files where two parts of the front end disagree
       frontprobe ends SEED COUNT FILE..  pieces of changed files: the searches with and without zeros after a text agree
       frontprobe speed PART ROUNDS FILE..  the time for tokens, parse, late (a parse that skips) or check
  `--pipes` as the first word turns pipe operators on. NIX_GLOBALS names a file with the names that are defined
  everywhere.";

struct Probe {
    dialect: Dialect,
    globals: Vec<Vec<u8>>,
    quick: Quick,
}

fn main() {
    let mut words: Vec<String> = std::env::args().skip(1).collect();
    let pipes = words.first().is_some_and(|word| word == "--pipes");
    if pipes {
        words.remove(0);
    }
    let globals = std::env::var("NIX_GLOBALS").map_or(Vec::new(), |path| std::fs::read(path).expect("NIX_GLOBALS"));
    let globals: Vec<Vec<u8>> = globals.split(|&c| c == b'\n').filter(|n| !n.is_empty()).map(<[u8]>::to_vec).collect();
    let quick = Quick::new(globals.iter().map(Vec::as_slice));
    let mut probe = Probe { dialect: Dialect { pipes, ..Dialect::default() }, globals, quick };
    // An expression can nest deeper than the stack of the first thread allows.
    native::stack::with_stack(1 << 30, move || probe.run(&words));
}

impl Probe {
    fn run(&mut self, words: &[String]) {
        let Some((mode, rest)) = words.split_first() else { return eprintln!("{USAGE}") };
        let mut out = Vec::new();
        match (&**mode, rest) {
            ("show" | "check", files) => {
                for path in files {
                    let text = std::fs::read(path).expect("a file");
                    let dir = path.rsplit_once('/').map_or("/", |parts| parts.0);
                    self.report(&text, dir.as_bytes(), mode == "show", &mut out);
                }
            }
            ("answer", files) => {
                files.iter().for_each(|path| out.extend(fuzz::answer(&std::fs::read(path).expect("a file"))));
            }
            ("change", [seed, count, dir, files @ ..]) => {
                change(seed.parse().expect("a number"), count.parse().expect("a number"), dir, files);
            }
            ("ends", [seed, count, files @ ..]) => {
                self.ends(seed.parse().expect("a number"), count.parse().expect("a number"), files);
            }
            ("compare", files) => self.compare(files),
            ("agree", files) => self.agree(files),
            ("speed", [part, rounds, files @ ..]) => self.speed(part, rounds.parse().expect("a number"), files),
            _ => eprintln!("{USAGE}"),
        }
        std::io::stdout().write_all(&out).expect("standard output");
    }

    fn read_exactly(&self, text: &[u8]) -> (Reading, Syms) {
        let mut syms = exact::first_symbols();
        let base: Vec<Sym> = self.globals.iter().map(|name| syms.intern(name)).collect();
        let reading = exact::read(text, self.dialect, &mut syms, &base);
        (reading, syms)
    }

    fn report(&mut self, text: &[u8], dir: &[u8], with_tree: bool, out: &mut Vec<u8>) {
        let (Reading { warnings, result, .. }, _) = self.read_exactly(text);
        for warning in warnings {
            let (Warning::OldOr { start: at, .. } | Warning::Lint { at, .. }) = warning;
            let (line, column) = line_col(text, at);
            out.extend_from_slice(format!("warning at {line}:{column}\n").as_bytes());
        }
        match result {
            Ok(()) if with_tree => {
                let (mut syms, mut tree) = (Syms::new(), Tree::new());
                match parse_to_show(PaddedCopy::new(text).text(), &mut syms, dir, &mut tree) {
                    Ok(()) => show(&tree, &mut syms, out),
                    Err(error) => write_error(text, &error, out),
                }
                out.push(b'\n');
            }
            Ok(()) => out.extend_from_slice(b"ok\n"),
            Err(error) => {
                write_error(text, &error, out);
                out.push(b'\n');
            }
        }
    }

    fn compare(&mut self, files: &[String]) {
        let mut different = 0;
        for path in files {
            let text = std::fs::read(path).expect("a file");
            let want = fuzz::answer(&std::fs::read(path.replace(".nix", ".out")).expect("the output of Nix"));
            let (mut got, dir) = (Vec::new(), path.rsplit_once('/').map_or("/", |parts| parts.0));
            self.report(&text, dir.as_bytes(), true, &mut got);
            if fuzz::words(&got) != fuzz::words(&want) {
                different += 1;
                let (got, want) = (String::from_utf8_lossy(&got), String::from_utf8_lossy(&want));
                println!("{path}\n  got  {got}  want {want}");
            }
        }
        println!("{different} of {} files are different", files.len());
    }

    fn agree(&mut self, files: &[String]) {
        let (mut unsure, mut refused) = (0, 0);
        self.quick.compare_skips = true;
        for path in files {
            let text = std::fs::read(path).expect("a file");
            let (Reading { warnings, result, skips_are_right, made }, syms) = self.read_exactly(&text);
            let is_fine = warnings.is_empty() && result.is_ok();
            let mut tree = Tree::new();
            let padded = PaddedCopy::new(&text);
            let parsed = parse_to_show(padded.text(), &mut Syms::new(), b"/", &mut tree);
            let wrong = self.quick.skips.wrong;
            let accepts = self.quick.check(padded.text(), self.dialect, &[]);
            match (accepts, is_fine) {
                (true, true) => {}
                (true, false) => println!("{path}: quick.rs accepts it, exact.rs does not"),
                (false, true) => {
                    println!("{path}: too hard for quick.rs");
                    unsure += 1;
                }
                (false, false) => refused += 1,
            }
            if self.quick.skips.wrong > wrong || !skips_are_right {
                match (accepts, is_fine) {
                    (true, _) => println!("{path}: quick.rs accepts it, but skip.rs is wrong"),
                    (false, true) => println!("{path}: skip.rs is wrong"),
                    (false, false) => {}
                }
            }
            if result.is_ok() && !words_are_found(&text, &made, &syms) {
                println!("{path}: words.rs does not find a name");
            }
            if !groups_are_right(&text) {
                println!("{path}: skip_group and find_marks give different ends");
            }
            match (parsed, result) {
                (Ok(()), Ok(())) => {}
                // `exact.rs` stops at a pipe operator, and `parse.rs` does not.
                (_, Err(error)) if error.msg.as_bytes().starts_with(b"experimental") => {}
                (Ok(()), Err(error)) if is_free_name(&error) => {}
                (Err(_), Err(error)) if !is_free_name(&error) => {}
                (Err(_), _) => println!("{path}: parse.rs refuses it"),
                (Ok(()), Err(_)) => println!("{path}: parse.rs accepts it"),
            }
        }
        println!(
            "{} files, {refused} with an error or a warning, {unsure} good ones too hard for quick.rs",
            files.len()
        );
        println!("bindings: {:?}", self.quick.skips);
    }

    fn ends(&mut self, seed: u64, count: usize, files: &[String]) {
        let texts: Vec<Vec<u8>> = files.iter().map(|path| std::fs::read(path).expect("a file")).collect();
        let (mut random, mut tree, mut different) = (fuzz::Random(seed | 1 << 40), Tree::new(), 0);
        for i in 0..count {
            let mut text = fuzz::change(&texts[random.below(texts.len())], &mut random);
            text.drain(..random.below(text.len() + 1));
            let most = if random.below(4) == 0 { text.len() } else { 130 };
            text.truncate(random.below(most + 1));
            let padded = PaddedCopy::new(&text);
            if !has_same_parts(&text, padded.text()) {
                println!("/{i}: {}", text.escape_ascii());
                different += 1;
            }
            // These have to end, with any result.
            let mut syms = Syms::new();
            let _ = parse_to_show(padded.text(), &mut syms, b"/", &mut tree);
            let _ = parse(padded.text(), &mut syms, b"/", true, &mut tree);
            self.quick.check(padded.text(), self.dialect, &[]);
        }
        println!("{different} of {count} files are different");
    }

    fn speed(&mut self, part: &str, rounds: u32, files: &[String]) {
        let read = |path: &String| PaddedCopy::new(&std::fs::read(path).expect("a file"));
        let texts: Vec<PaddedCopy> = files.iter().map(read).collect();
        let bytes: usize = texts.iter().map(|text| text.text().len()).sum();
        let (mut syms, mut tree) = (Syms::new(), Tree::new());
        let dialect = self.dialect;
        let quick = &mut self.quick;
        let mut work: Box<dyn FnMut(Padded)> = match part {
            "tokens" => Box::new(|text| read_tokens(text, &mut syms)),
            "parse" => Box::new(|text| drop(parse_to_show(text, &mut syms, b"/", &mut tree))),
            "late" => Box::new(|text| drop(parse(text, &mut syms, b"/", true, &mut tree))),
            "check" => Box::new(|text| _ = quick.check(text, dialect, &[])),
            _ => return eprintln!("{USAGE}"),
        };
        let mut best = f64::MAX;
        for _ in 0..rounds {
            let start = Instant::now();
            texts.iter().for_each(|text| work(text.text()));
            best = best.min(start.elapsed().as_nanos() as f64);
        }
        println!("{part:<7} {:8.2} ms  {:6.0} MB/s", best / 1e6, bytes as f64 * 1e3 / best);
    }
}

fn change(seed: u64, count: usize, dir: &str, files: &[String]) {
    let texts: Vec<Vec<u8>> = files.iter().map(|path| std::fs::read(path).expect("a file")).collect();
    let mut random = fuzz::Random(seed | 1 << 40);
    for i in 0..count {
        let text = fuzz::change(&texts[random.below(texts.len())], &mut random);
        std::fs::write(format!("{dir}/{i}.nix"), text).expect("a folder");
    }
}

/// Whether `words.rs` finds the names that the parser of Nix makes, or says that the text is not clear.
fn words_are_found(text: &[u8], made: &[Sym], syms: &Syms) -> bool {
    let mut words = HashSet::new();
    let is_clear = each_name(text, |word| _ = words.insert(word.to_vec()));
    !is_clear || made.iter().all(|&name| words.contains(syms.text(name)))
}

fn is_free_name(error: &SyntaxError) -> bool {
    error.msg.as_bytes().starts_with(b"undefined variable")
}

/// Compares the tokens, and the ends of the groups and values that start at them.
fn has_same_parts(text: &[u8], padded: Padded) -> bool {
    let (mut one, mut other) = (Lexer::new(text, 0), Lexer::new(padded, 0));
    let (mut syms, mut other_syms) = (Syms::new(), Syms::new());
    loop {
        let (x, y) = (one.token(&mut syms), other.token(&mut other_syms));
        let is_group = matches!(x.kind, Tok::ParenOpen | Tok::BraceOpen | Tok::BracketOpen | Tok::Str);
        let is_same = (x.kind, x.at, x.end, x.sym, one.next) == (y.kind, y.at, y.end, y.sym, other.next)
            && (!is_group || skip_group(text, x.at) == skip_group(padded, x.at))
            && skip_value(text, x.at) == skip_value(padded, x.at)
            && is_short_value(text, x.at, 48) == is_short_value(padded, x.at, 48);
        if x.kind == Tok::Eof || !is_same {
            return is_same;
        }
    }
}

/// The inside of strings goes through the lexer too, so the numbers of tokens are not exact.
fn read_tokens(text: Padded, syms: &mut Syms) {
    let mut lexer = Lexer::new(text, 0);
    while lexer.token(syms).kind != Tok::Eof {}
}

fn write_error(text: &[u8], error: &SyntaxError, out: &mut Vec<u8>) {
    out.extend_from_slice(b"error: ");
    out.extend_from_slice(error.msg.as_bytes());
    if let Some(other) = error.other {
        let (line, column) = line_col(text, other);
        out.extend_from_slice(format!("{line}:{column}").as_bytes());
    }
    if error.byte != NONE {
        let (line, column) = line_col(text, error.byte);
        out.extend_from_slice(format!(" @ {line}:{column}").as_bytes());
    }
}
