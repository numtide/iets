//! The front end against the answers of Nix in `cases/front.txt`, which `front.sh record` made.

use crate::exact::{self, Warning};
use crate::lex::Dialect;
use crate::padded::PaddedCopy;
use crate::parse::{SyntaxError, Tree, parse_to_show};
use crate::pos::line_col;
use crate::quick::Quick;
use crate::show::show;
use crate::sym::Syms;
use crate::word::{NONE, Sym};
use crate::words::each_name;

const GLOBALS: [&str; 15] = [
    "true",
    "false",
    "null",
    "builtins",
    "map",
    "import",
    "throw",
    "derivation",
    "removeAttrs",
    "__sub",
    "__mul",
    "__div",
    "__lessThan",
    "__findFile",
    "__nixPath",
];

/// The answer in the form of the file.
fn answer(text: &[u8]) -> String {
    let mut syms = exact::first_symbols();
    let base: Vec<Sym> = GLOBALS.iter().map(|name| syms.intern(name.as_bytes())).collect();
    let reading = exact::read(text, Dialect::default(), &mut syms, &base);
    let mut out = String::new();
    for warning in reading.warnings {
        let (Warning::OldOr { start: at, .. } | Warning::Lint { at, .. }) = warning;
        out.push_str(&format!("  warning at {}\n", place(text, at)));
    }
    match reading.result {
        Ok(()) => {
            let (mut tree, mut syms, mut printed) = (Tree::new(), Syms::new(), Vec::new());
            assert!(
                parse_to_show(PaddedCopy::new(text).text(), &mut syms, b"/x/y", &mut tree).is_ok(),
                "{}",
                text.escape_ascii()
            );
            show(&tree, &mut syms, &mut printed);
            out.push_str(&format!("  {}\n", str::from_utf8(&printed).unwrap()));
        }
        Err(error) => out.push_str(&message(text, &error)),
    }
    out
}

fn message(text: &[u8], error: &SyntaxError) -> String {
    let mut out = format!("  error: {}", str::from_utf8(error.msg.as_bytes()).unwrap());
    if let Some(other) = error.other {
        out.push_str(&place(text, other));
    }
    if error.byte != NONE {
        out.push_str(&format!(" @ {}", place(text, error.byte)));
    }
    out + "\n"
}

fn place(text: &[u8], byte: u32) -> String {
    let (line, column) = line_col(text, byte);
    format!("{line}:{column}")
}

/// The names that the parser of Nix makes from a text without an error, but `words.rs` does not find.
fn names_not_found(text: &str) -> Vec<String> {
    let mut syms = exact::first_symbols();
    let exact::Reading { result, mut made, .. } = exact::read(text.as_bytes(), Dialect::default(), &mut syms, &[]);
    let mut words = Vec::new();
    if result.is_err() || !each_name(text.as_bytes(), |word| words.push(word.to_vec())) {
        return Vec::new();
    }
    made.retain(|&name| !words.iter().any(|word| word == syms.text(name)));
    made.into_iter().map(|name| syms.text(name).escape_ascii().to_string()).collect()
}

#[test]
fn each_case_has_the_answer_of_nix() {
    let mut quick = Quick::new(GLOBALS.iter().map(|name| name.as_bytes()));
    let cases = include_str!("cases/front.txt").strip_prefix("> ").unwrap();
    quick.compare_skips = true;
    for case in cases.split("\n> ") {
        let (text, want) = case.split_once('\n').unwrap();
        let got = answer(text.as_bytes());
        assert_eq!(got.trim_end(), want.trim_end(), "{text}");
        let is_fine = !want.contains("  error: ") && !want.contains("  warning at ");
        let wrong = quick.skips.wrong;
        let is_good = quick.check(PaddedCopy::new(text.as_bytes()).text(), Dialect::default(), &[]);
        assert!(is_fine || !is_good, "{text}");
        assert!(!is_fine || quick.skips.wrong == wrong, "{text}");
        assert_eq!(names_not_found(text), Vec::<String>::new(), "{text}");
    }
}

#[test]
fn zero_bytes_and_line_ends() {
    let cases: [(&[u8], &str); 8] = [
        (b"1 \0 ) ) )", "  1\n"),
        (b"(1 \0", "  error: syntax error, unexpected end of file, expecting ')' @ 1:5\n"),
        (
            b"\"ab\0c\"",
            "  error: input string 'ab\u{2400}c' cannot be represented as Nix string because it contains null bytes @ 1:2\n",
        ),
        (
            b"''ab\0c''",
            "  error: input string 'ab\u{2400}c' cannot be represented as Nix string because it contains null bytes @ 1:3\n",
        ),
        (b"\"a\r\nb\rc\"", "  \"a\\nb\\nc\"\n"),
        (b"''\n  a\n    b\n  ''", "  \"a\\n  b\\n\"\n"),
        (b"# a\r1", "  1\n"),
        (b"1 # a\r)", "  error: syntax error, unexpected ')', expecting end of file @ 2:1\n"),
    ];
    for (text, want) in cases {
        assert_eq!(answer(text), want, "{}", text.escape_ascii());
    }
}

#[test]
fn a_text_can_nest_deeper_than_the_stack_allows() {
    for (open, close) in [("(", ")"), ("[", "]"), ("{a=", ";}"), ("-", ""), ("a: ", ""), ("\"${", "}\"")] {
        let text = [open.repeat(20_000).as_bytes(), b"1", close.repeat(20_000).as_bytes()].concat();
        let mut syms = Syms::new();
        assert!(exact::read(&text, Dialect::default(), &mut syms, &[SUB]).result.is_ok(), "{open}");
        let mut quick = Quick::new([&b"__sub"[..]].into_iter());
        assert!(!quick.check(PaddedCopy::new(&text).text(), Dialect::default(), &[]), "{open}");
        assert!(quick.check(PaddedCopy::new(b"1").text(), Dialect::default(), &[]));
    }
}

const SUB: Sym = crate::sym::SUB;
