//! Shows what the front end of the evaluator does with a text. `../front.sh` compares it with Nix.

mod fuzz;

use std::io::Write;
use std::time::Instant;

use nixeval::exact::{self, Warning};
use nixeval::lex::{Dialect, Lexer, Tok};
use nixeval::parse::{SyntaxError, Tree, parse_to_show};
use nixeval::pos::line_col;
use nixeval::quick::{Quick, Verdict};
use nixeval::show::show;
use nixeval::sym::Syms;
use nixeval::word::{NONE, Sym};

const USAGE: &str = "usage: frontprobe show|check FILE..   the tree, or the error, of each file
       frontprobe answer FILE..        what Nix printed, in the form of `show`
       frontprobe change SEED COUNT DIR FILE..  writes changed files as DIR/N.nix
       frontprobe compare FILE..       compares `show` for A.nix with the output of Nix in A.out
       frontprobe agree FILE..         the files where two parts of the front end disagree
       frontprobe speed ROUNDS FILE..  nanoseconds and bytes for each part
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
    let mut probe = Probe { dialect: Dialect { pipes, pure: false }, globals, quick };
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
            ("compare", files) => self.compare(files),
            ("agree", files) => self.agree(files),
            ("speed", [rounds, files @ ..]) => self.speed(rounds.parse().expect("a number"), files),
            _ => eprintln!("{USAGE}"),
        }
        std::io::stdout().write_all(&out).expect("standard output");
    }

    fn read_exactly(&self, text: &[u8]) -> (Vec<Warning>, Result<(), SyntaxError>) {
        let mut syms = Syms::new();
        let base: Vec<Sym> = self.globals.iter().map(|name| syms.intern(name)).collect();
        let reading = exact::read(text, self.dialect, &mut syms, &base);
        (reading.warnings, reading.result)
    }

    fn report(&mut self, text: &[u8], dir: &[u8], with_tree: bool, out: &mut Vec<u8>) {
        let (warnings, result) = self.read_exactly(text);
        for warning in warnings {
            let (line, column) = line_col(text, warning.start);
            out.extend_from_slice(format!("warning at {line}:{column}\n").as_bytes());
        }
        match result {
            Ok(()) if with_tree => {
                let (mut syms, mut tree) = (Syms::new(), Tree::new());
                match parse_to_show(text, &mut syms, dir, &mut tree) {
                    Ok(()) => show(&tree, &syms, out),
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
        for path in files {
            let text = std::fs::read(path).expect("a file");
            let (warnings, result) = self.read_exactly(&text);
            let is_fine = warnings.is_empty() && result.is_ok();
            let mut tree = Tree::new();
            let parsed = parse_to_show(&text, &mut Syms::new(), b"/", &mut tree);
            match self.quick.check(&text, self.dialect, &[]) {
                Verdict::Fine { .. } if !is_fine => println!("{path}: quick.rs accepts it, exact.rs does not"),
                Verdict::Fine { skips_are_right: false } => println!("{path}: skip.rs is wrong"),
                Verdict::Fine { .. } => {}
                Verdict::Unsure if is_fine => unsure += 1,
                Verdict::Unsure => refused += 1,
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
    }

    fn speed(&mut self, rounds: u32, files: &[String]) {
        let texts: Vec<Vec<u8>> = files.iter().map(|path| std::fs::read(path).expect("a file")).collect();
        let bytes: usize = texts.iter().map(Vec::len).sum();
        let mut syms = Syms::new();
        let mut tree = Tree::new();
        let dialect = self.dialect;
        let quick = &mut self.quick;
        let mut best = [f64::MAX; 4];
        for _ in 0..rounds {
            let times = [
                time(|| texts.iter().for_each(|text| read_tokens(text, &mut syms))),
                time(|| texts.iter().for_each(|text| drop(parse_to_show(text, &mut syms, b"/", &mut tree)))),
                time(|| texts.iter().for_each(|text| parse_late(text, &mut syms, &mut tree))),
                time(|| texts.iter().for_each(|text| _ = quick.check(text, dialect, &[]))),
            ];
            for (best, time) in best.iter_mut().zip(times) {
                *best = best.min(time);
            }
        }
        for (name, time) in ["tokens", "parse", "parse late", "check"].iter().zip(best) {
            println!("{name:<10} {:8.2} ms  {:6.0} MB/s", time / 1e6, bytes as f64 * 1e3 / time);
        }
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

fn is_free_name(error: &SyntaxError) -> bool {
    error.msg.as_bytes().starts_with(b"undefined variable")
}

fn time(mut work: impl FnMut()) -> f64 {
    let start = Instant::now();
    work();
    start.elapsed().as_nanos() as f64
}

/// The inside of strings goes through the lexer too, so the numbers of tokens are not exact.
fn read_tokens(text: &[u8], syms: &mut Syms) {
    let mut lexer = Lexer::new(text, 0);
    while lexer.token(syms).kind != Tok::Eof {}
}

fn parse_late(text: &[u8], syms: &mut Syms, tree: &mut Tree) {
    drop(nixeval::parse::parse(text, syms, b"/", true, tree));
}

fn write_error(text: &[u8], error: &SyntaxError, out: &mut Vec<u8>) {
    out.extend_from_slice(b"error: ");
    out.extend_from_slice(error.msg.as_bytes());
    if let Some(other) = error.other {
        let (line, column) = line_col(text, other);
        out.extend_from_slice(format!(" at {line}:{column}").as_bytes());
    }
    if error.byte != NONE {
        let (line, column) = line_col(text, error.byte);
        out.extend_from_slice(format!(" @ {line}:{column}").as_bytes());
    }
}
