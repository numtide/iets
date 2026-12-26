//! Changed programs, and the comparison with what Nix said about them.

use nixeval::lex::{Lexer, Tok};
use nixeval::sym::Syms;

/// Each one changes what a parser has to do, or stands at the edge of a rule.
const BITS: &[&str] = &[
    "a",
    "b",
    "or",
    "if",
    "then",
    "else",
    "let",
    "in",
    "rec",
    "inherit",
    "with",
    "assert",
    "__curPos",
    "{",
    "}",
    "(",
    ")",
    "[",
    "]",
    ";",
    ":",
    "@",
    ",",
    ".",
    "...",
    "=",
    "==",
    "!=",
    "<",
    ">",
    "<=",
    ">=",
    "&&",
    "||",
    "->",
    "//",
    "/",
    "+",
    "++",
    "-",
    "*",
    "!",
    "?",
    "\"",
    "''",
    "${",
    "$${",
    "$",
    "\\",
    "'",
    "~/",
    "./a",
    "./a/",
    "./",
    "/a/${b}/c",
    "a/b",
    "<a>",
    "<a/b>",
    "x:y",
    "http://a.b/c",
    "1",
    "1.5",
    ".5",
    "1e5",
    "99999999999999999999",
    "1.0e999",
    "#",
    "/*",
    "*/",
    "\n",
    "\r",
    "\r\n",
    " ",
    "\t",
    "{ a }: ",
    "{ a = 1; }",
    "{ a = 1; a.b = 2; }",
    "a.b = 1;",
    "a = { b = 1; };",
    "a = rec { b = 1; };",
    "inherit a;",
    "inherit (a) b;",
    "${a} = 1;",
    "\"${a}\" = 1;",
    "''$",
    "''\\",
    "'''",
    "|>",
    "<|",
    "|",
    "a@{ b, ... }: ",
    "\0",
];

pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % limit
    }
}

/// The text with one to three changes.
pub fn change(text: &[u8], random: &mut Random) -> Vec<u8> {
    let mut text = text.to_vec();
    for _ in 0..1 + random.below(3) {
        text = change_once(&text, random);
    }
    text
}

fn change_once(text: &[u8], random: &mut Random) -> Vec<u8> {
    let tokens = tokens(text);
    if tokens.len() < 2 {
        return [text, BITS[random.below(BITS.len())].as_bytes()].concat();
    }
    let i = random.below(tokens.len() - 1);
    let ((start, end), (next, next_end)) = (tokens[i], tokens[i + 1]);
    let bit = BITS[random.below(BITS.len())].as_bytes();
    match random.below(7) {
        0 => [&text[..start], &text[end..]].concat(),
        1 => [&text[..end], b" ", &text[start..]].concat(),
        2 => [&text[..start], &text[next..next_end], &text[end..next], &text[start..end], &text[next_end..]].concat(),
        3 => [&text[..start], bit, &text[end..]].concat(),
        4 => [&text[..start], bit, &text[start..]].concat(),
        5 => [&text[..end], b" ", bit, b" ", &text[end..]].concat(),
        _ => {
            let at = random.below(text.len());
            [&text[..at], &text[at + 1..]].concat()
        }
    }
}

/// The inside of strings gives tokens too. That is good enough here.
fn tokens(text: &[u8]) -> Vec<(usize, usize)> {
    let (mut lexer, mut syms, mut all) = (Lexer::new(text, 0), Syms::new(), Vec::new());
    loop {
        let token = lexer.token(&mut syms);
        if token.kind == Tok::Eof {
            return all;
        }
        all.push((token.at as usize, token.end as usize));
    }
}

/// What `nix-instantiate --parse` printed, in the form of `Probe::report`.
pub fn answer(printed: &[u8]) -> Vec<u8> {
    let printed = String::from_utf8_lossy(printed);
    let (mut out, mut message, mut place) = (String::new(), None::<String>, None);
    let mut lines = printed.lines();
    while let Some(line) = lines.next() {
        if let Some(at) = line.strip_prefix("warning: at ") {
            out.push_str(&format!("warning at {}\n", position(at).unwrap_or_default()));
            lines.by_ref().find(|line| line.starts_with("Give feedback at"));
        } else if let Some(text) = line.strip_prefix("error: ") {
            message = Some(text.to_owned());
        } else if let Some(message) = &mut message {
            let text = line.trim_start();
            if place.is_none() && text.starts_with("at ") && text.ends_with(':') {
                place = position(&text[3..]);
            } else if place.is_none() && !text.is_empty() {
                message.push('\n');
                message.push_str(line.strip_prefix("       ").unwrap_or(line));
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    let Some(message) = message else { return out.into_bytes() };
    out.push_str("error: ");
    match message.rsplit_once(" already defined at ") {
        Some((start, at)) => {
            out.push_str(&format!("{start} already defined at {}", position(at).unwrap_or_default()));
        }
        None => out.push_str(&message),
    }
    if let Some(place) = place {
        out.push_str(&format!(" @ {place}"));
    }
    out.push('\n');
    out.into_bytes()
}

/// `LINE:COLUMN` of `FILE:LINE:COLUMN` or `FILE:LINE:COLUMN: …`.
fn position(text: &str) -> Option<String> {
    let mut parts = text.split(": ").next()?.trim_end_matches(':').rsplitn(3, ':');
    let (column, line) = (parts.next()?, parts.next()?);
    Some(format!("{line}:{column}"))
}

/// The words of a report. Nix changes the space in a message when it prints it, and `answer` loses bytes that are not UTF-8.
pub fn words(report: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(report).replace('\r', "").split_whitespace().map(str::to_owned).collect()
}
