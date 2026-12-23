//! The names that the parser of Nix can make from a text, without a parse.
//!
//! `Filter` looks fast for words of the language in the whole text. `each_name` walks over the brackets, strings and comments as `skip.rs` does, and takes each word of the code between them.

use crate::lanes_scan::classes;
use crate::lex::{Lexer, WORDS, class, comment_end, is_class, line_end, wide};
use crate::scan::{Tables, tables};
use crate::skip::{Piece, each_piece};
use crate::strings::unescaped;
use crate::sym;
use crate::table::NumberMap;

/// Calls `see` for each name that the parser of Nix makes, and for a few other words. If the answer is `false`, the text has
/// something that is not clear here, and only `exact.rs` knows its names.
pub fn each_name(text: &[u8], mut see: impl FnMut(&[u8])) -> bool {
    let mut walk = Walk { text, before: 0, is_alone: false, depth: 0, inherit: None, is_clear: true };
    each_piece(text, |piece| match piece {
        Piece::Code { from, to } => walk.code(from, to, &mut see),
        Piece::String { from, to } => walk.string(from, to, &mut see),
        Piece::Mark { place, end } => walk.mark(place, end.is_some()),
    });
    walk.is_clear
}

/// The letters after which no word starts. See `Filter::has_word`.
static NO_START: Tables = tables([(b"ABCDFGHIJKLMNOabcdfghijklmno", 1), (b"PQRSTUVWXYZpqrstuvwxyz", 2), (b"_", 4)]);

/// Some words that the parser of Nix can make a name of.
pub(crate) struct Filter {
    words: Vec<Vec<u8>>,
    /// By the hash of a word.
    hashes: NumberMap,
    /// The first bytes of the words, the second ones and the third ones.
    first: Tables,
    second: Tables,
    third: Tables,
    /// A bit for the first two bytes of each word.
    starts: Vec<u64>,
}

impl Filter {
    /// `None` if one of the names is no word, such as `a.b`.
    pub(crate) fn new<'n>(names: impl Iterator<Item = &'n [u8]>) -> Option<Filter> {
        let nothing = Tables::new([0; 32], [0; 32]);
        let mut filter = Filter {
            words: Vec::new(),
            hashes: NumberMap::new(1 << 8),
            first: nothing,
            second: nothing,
            third: nothing,
            starts: vec![0; 1 << 10],
        };
        for name in names {
            if name.is_empty() || !name.iter().all(|&c| is_class(c, class::ID)) {
                return None;
            }
            filter.add(name);
        }
        Some(filter)
    }

    fn add(&mut self, word: &[u8]) {
        add_byte(&mut self.first, word[0]);
        // `"a\bc"` is the name `abc`.
        match word {
            [_, second, ..] => [*second, b'\\'].into_iter().for_each(|c| self.add_start(word[0], c)),
            _ => (0..=255).for_each(|c| self.add_start(word[0], c)),
        }
        match word {
            [_, second, third, ..] => [*second, *third, b'\\'].into_iter().for_each(|c| add_byte(&mut self.third, c)),
            _ => self.third = Tables::new([u8::MAX; 32], [u8::MAX; 32]),
        }
        self.hashes.set(sym::hash(word) as u64, 0);
        self.words.push(word.to_vec());
    }

    fn add_start(&mut self, first: u8, second: u8) {
        let start = first as usize | (second as usize) << 8;
        self.starts[start / 64] |= 1 << (start % 64);
        add_byte(&mut self.second, second);
    }

    /// If the answer is `false`, the parser of Nix makes none of the names from this text.
    pub(crate) fn may_have_name(&self, text: &[u8]) -> bool {
        let mut has_name = false;
        self.has_a_word(text) && {
            let is_clear = each_name(text, |name| has_name |= self.can_start(name, 0) && self.has(name));
            has_name || !is_clear
        }
    }

    fn has(&self, word: &[u8]) -> bool {
        self.hashes.get(sym::hash(word) as u64).is_some()
    }

    fn has_a_word(&self, text: &[u8]) -> bool {
        let (lanes, _) = text.as_chunks::<32>();
        let mut before = 0;
        for (i, lane) in lanes.iter().enumerate() {
            let second = classes(lane, &self.second, u8::MAX) >> 1 | 1 << 31;
            let third = classes(lane, &self.third, u8::MAX) >> 2 | 3 << 30;
            let letters = classes(lane, &NO_START, u8::MAX);
            let mut starts = classes(lane, &self.first, u8::MAX) & second & third & !(letters << 1 | before);
            before = letters >> 31;
            while starts != 0 {
                let at = i * 32 + starts.trailing_zeros() as usize;
                starts &= starts - 1;
                if self.has_word(text, at) {
                    return true;
                }
            }
        }
        (lanes.len() * 32..text.len()).any(|at| self.has_word(text, at))
    }

    #[inline(always)]
    fn has_word(&self, text: &[u8], at: usize) -> bool {
        // A word can start after a number or after `''`, but not after a letter.
        let is_start = at == 0 || !is_letter(text[at - 1]) || matches!(text[at - 1], b'e' | b'E');
        is_start && self.can_start(text, at) && self.is_word(text, at)
    }

    #[inline(always)]
    fn can_start(&self, text: &[u8], at: usize) -> bool {
        let start = text.get(at).map_or(0, |&c| c as usize) | text.get(at + 1).map_or(0, |&c| (c as usize) << 8);
        self.starts[start / 64] >> (start % 64) & 1 != 0
    }

    #[inline(never)]
    fn is_word(&self, text: &[u8], at: usize) -> bool {
        let word = &text[at..Lexer::new(text, at).word_end(at)];
        let is_part = matches!(text[at + word.len()..], [b'\\', next, ..] if is_class(next, class::ID));
        let quote = word.windows(2).position(|two| two == b"''").unwrap_or(word.len());
        self.has(word) || self.has(&word[..quote]) || is_part && self.words.iter().any(|whole| whole.starts_with(word))
    }
}

/// `classes` then finds the byte, and also the one with another first bit.
fn add_byte(tables: &mut Tables, byte: u8) {
    let (low, high) = ((byte & 15) as usize, (byte >> 4) as usize);
    for half in [0, 16] {
        tables.0[half + low] |= 1 << (high % 8);
        tables.1[half + high] |= 1 << (high % 8);
    }
}

struct Walk<'t> {
    text: &'t [u8],
    /// The last byte of the code before this place, without space and comments.
    before: u8,
    /// Whether nothing but `(` is between this place and the `${` around it.
    is_alone: bool,
    depth: u32,
    /// The depth of the `inherit` whose names come now.
    inherit: Option<u32>,
    is_clear: bool,
}

impl Walk<'_> {
    fn mark(&mut self, place: usize, closes: bool) {
        match self.text[place] {
            b'"' | b'\'' => {
                if closes {
                    (self.before, self.is_alone) = (b'"', false);
                }
            }
            bracket => {
                self.depth = if closes { self.depth.saturating_sub(1) } else { self.depth + 1 };
                self.is_alone = !closes && (self.text[..place].ends_with(b"$") || self.is_alone && bracket == b'(');
                self.before = bracket;
            }
        }
    }

    #[inline(always)]
    fn code(&mut self, from: usize, to: usize, see: &mut impl FnMut(&[u8])) {
        let code = self.text[from..to].trim_ascii_end();
        if code.is_empty() {
            return;
        }
        if self.inherit == Some(self.depth) && code.contains(&b';') {
            self.inherit = None;
        }
        // The end of the last word, path or URI.
        let mut done = from;
        for_each_word(self.text, from, to, |start, end| {
            if start < done {
                return;
            }
            let word = &self.text[start..end.unwrap_or(start + 1)];
            if end.is_none() || !is_letter(word[0]) || word == b"inherit" {
                done = self.word(from, start, see);
            } else {
                see(word);
            }
        });
        (self.before, self.is_alone) = (code[code.len() - 1], false);
    }

    /// `start` is the first byte of a word. The result is the end of what is there.
    #[inline(always)]
    fn word(&mut self, from: usize, start: usize, see: &mut impl FnMut(&[u8])) -> usize {
        let text = self.text;
        let end = Lexer::new(text, start).word_end(start);
        let word = &text[start..end];
        if !is_letter(word[0]) {
            self.word_after_number(word, see);
            return end;
        }
        let before = &text[from..start];
        if before.ends_with(b"/") && !before.ends_with(b"//") {
            return end;
        }
        let lexer = Lexer::new(text, start);
        if lexer.byte(end) == b'/' && lexer.is(end + 1, class::PATH) {
            return end;
        }
        if lexer.byte(end) == b':'
            && let Some(end) = lexer.uri_end(start)
        {
            // `{ ${x:y} = 1; }` makes a name.
            self.is_clear &= !matches!(text[space_end(text, end)..], [b'}' | b')', ..]);
            return end;
        }
        if before.ends_with(b"<")
            && let Some(end) = lexer.search_path_end(start - 1)
        {
            return end;
        }
        if word == b"inherit" {
            self.see_inherit(end);
        }
        see(word);
        end
    }

    /// The names of the language in a word that starts with no letter, such as `1-a` or the end of `1.5e3a`.
    #[inline(never)]
    fn word_after_number(&mut self, word: &[u8], see: &mut impl FnMut(&[u8])) {
        for at in (0..word.len()).filter(|&at| is_letter(word[at])) {
            see(&word[at..]);
            // A name goes on to the end of the word, but `e3` can be a part of the number.
            if !matches!(word[at], b'e' | b'E') {
                return;
            }
        }
    }

    #[inline(never)]
    fn see_inherit(&mut self, end: usize) {
        let rest = &self.text[end..];
        let code = rest.split(|c| matches!(c, b'"' | b'\'' | b'#' | b'(' | b'{')).next().unwrap_or_default();
        self.inherit = if code.contains(&b';') { None } else { Some(self.depth) };
    }

    #[inline(always)]
    fn string(&mut self, from: usize, to: usize, see: &mut impl FnMut(&[u8])) {
        let text = self.text;
        let mark = if text[from - 1] == b'"' { &b"\""[..] } else { b"''" };
        if !text[..from].ends_with(mark) || !text[to..].starts_with(mark) || !self.is_name(to + mark.len()) {
            return;
        }
        self.is_clear &= mark == b"\"";
        match text[from..to].iter().any(|c| matches!(c, b'\\' | b'\r')) {
            true => see(&unescaped(&text[from..to]).0),
            false => see(&text[from..to]),
        }
    }

    /// Whether the string that ends at `end` can be a name: `"a" =`, `x."a"`, `x ? "a"`, `${"a"}`, or a part of an `inherit`.
    fn is_name(&self, end: usize) -> bool {
        if self.inherit.is_some() || matches!(self.before, b'.' | b'?') {
            return true;
        }
        match self.text[space_end(self.text, end)..] {
            [b'.', ..] => true,
            [b'=', next, ..] => next != b'=',
            [b'}' | b')', ..] => self.is_alone,
            _ => false,
        }
    }
}

fn is_letter(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

/// The next byte that is no space and no comment.
fn space_end(text: &[u8], mut at: usize) -> usize {
    loop {
        at = crate::scan::space_end(text, at);
        at = match text[at.min(text.len())..] {
            [b'#', ..] => line_end(text, at),
            [b'/', b'*', ..] => match comment_end(text, at) {
                Some(end) => end,
                None => return at,
            },
            _ => return at.min(text.len()),
        };
    }
}

/// Marks that can make a word a part of a path or of a URI.
static OTHERS: Tables = tables([(b"/<", 1), (b":", 2)]);

/// Calls `see` for each word with its start and its end. There is no end if one of `OTHERS` is next to the word, or if the
/// word goes over the end of a lane.
#[inline(always)]
fn for_each_word(text: &[u8], from: usize, to: usize, mut see: impl FnMut(usize, Option<usize>)) {
    let (lanes, _) = text[from..to].as_chunks::<32>();
    // The last bits of the lane before.
    let (mut word_before, mut other_before) = (0, 0);
    for (i, lane) in lanes.iter().enumerate() {
        let (words, others) = (classes(lane, &WORDS, wide::ID), classes(lane, &OTHERS, u8::MAX));
        let mut starts = words & !(words << 1 | word_before);
        let ends = !words & (words << 1);
        let after_other = others << 1 | other_before;
        (word_before, other_before) = (words >> 31, others >> 31);
        while starts != 0 {
            let start = starts.trailing_zeros();
            starts &= starts - 1;
            let ends = ends & (u32::MAX << start);
            let is_plain = ends != 0 && (after_other >> start | others >> (ends.trailing_zeros() & 31)) & 1 == 0;
            let at = from + i * 32;
            see(at + start as usize, is_plain.then(|| at + ends.trailing_zeros() as usize));
        }
    }
    let is_word = |at: usize| is_class(text[at], class::ID);
    let starts = (from + lanes.len() * 32..to).filter(|&at| is_word(at) && (at == from || !is_word(at - 1)));
    starts.for_each(|start| see(start, None));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exact;
    use crate::lex::Dialect;
    use crate::sym::Syms;
    use crate::testing::Random;

    /// The words, or `None` if the text is not clear.
    fn names(text: &str) -> Option<String> {
        let mut names = Vec::new();
        let is_clear = each_name(text.as_bytes(), |name| names.push(String::from_utf8(name.to_vec()).unwrap()));
        is_clear.then(|| names.join(" "))
    }

    #[test]
    fn names_of_texts() {
        let far = format!("{}{{ abc = a-long-name-of-more-than-thirty-two-bytes; d'e''f = x; }}", " ".repeat(20));
        for (text, wanted) in [
            (&far[..], "abc a-long-name-of-more-than-thirty-two-bytes d'e''f x"),
            ("x //abc", "x abc"),
            ("abc/ 2 + b/2 + /c/d ./e ~/f <g/h> i<j", "abc i j"),
            ("a <b//c> d", "a b c d"),
            ("/* a */abc/* */ # d\n e", "abc e"),
            ("[ \"abc\" \"b\" ''abc'' ] == \"d\"", ""),
            ("f \"x abc\" \"abc${x}\" \"${x}abc\" (\"a\" + b) (\"c\")", "f x x b"),
            ("{ a = \"b\"; \"c\" = f \"d\"; }", "a c f"),
            ("{ inherit (x) \"abc\" \"b\" c; d = \"e\"; inherit; f = \"g\"; }", "inherit x abc b c d inherit f"),
            ("{ inherit ({ a = 1; }) \"b\"; }", "inherit a b"),
            ("x.\"a\" x . # a\n\"b\" x ? \"c\" { \"d\" /* a */ = 1; \"e\".f = 1; }", "x a x b x c d e f"),
            ("x.${\"a\"} x.${ (( \"b\") ) } \"${f \"c\"}${(''d'' + \"e\")}\"", "x a x b f"),
            ("1-a 1.5e3b .5e-3c -d", "a e3b b e-3c c d"),
            ("''a''b", "b"),
            ("[ http://a.b/c a.b:c ]", "a"),
            ("{ \"\" = 1; \"a\\nb\" = 1; \"c\r\n\" = 1; }", " a\nb c\n"),
        ] {
            assert_eq!(names(text).as_deref(), Some(wanted), "{text}");
        }
        for text in ["{ ${''a''} = 1; }", "{ ${x:y} = 1; }"] {
            assert_eq!(names(text), None, "{text}");
        }
    }

    #[test]
    fn filter_of_words() {
        let filter = Filter::new([&b"abc"[..], b"x", b"e3"].into_iter()).unwrap();
        for text in [
            "abc",
            "1-abc 2",
            "1.5e3x",
            ".5e3",
            "{ \"a\\bc\" = 1; }",
            "{ ${''abc''} = 1; }",
            &format!("{}abc", " ".repeat(70)),
        ] {
            assert!(filter.may_have_name(text.as_bytes()), "{text}");
        }
        for text in ["", "abcd", "xabc", "a b c", "ab\\ c", "\u{161}bc", "# abc", "\"abc\""] {
            assert!(!filter.may_have_name(text.as_bytes()), "{text}");
        }
        assert!(Filter::new([&b"a.b"[..]].into_iter()).is_none());
        assert!(Filter::new([&b""[..]].into_iter()).is_none());
    }

    #[test]
    fn it_finds_each_name_that_the_parser_makes() {
        let mut random = Random::new(3);
        let parts = [
            "a", "b", "ab", "\"c\"", "''d''", ".", "/", "\n", " ", " ", "-", "1", ".5e3", "{", "}", "${", "(", ")",
            "[", "]", "\"", "''", "=", ";", ":", "?", "inherit", "#", "/*", "*/", "<", ">", "x.", " = 1; ", "{ ", " }",
            "\\",
        ];
        let mut fine = 0;
        for _ in 0..if cfg!(miri) { 20 } else { 400_000 } {
            let count = 1 + random.below(9);
            let text: String = (0..count).map(|_| parts[random.below(parts.len() as u32) as usize]).collect();
            let mut syms = Syms::empty(1 << 6);
            let reading = exact::read(text.as_bytes(), Dialect::default(), &mut syms, &[]);
            let mut seen = Vec::new();
            if reading.result.is_err() || !each_name(text.as_bytes(), |name| seen.push(name.to_vec())) {
                continue;
            }
            fine += 1;
            for &made in &reading.made {
                let name = syms.text(made);
                let may_have =
                    Filter::new([name].into_iter()).is_none_or(|filter| filter.may_have_name(text.as_bytes()));
                assert!(may_have, "{} in {text:?}", name.escape_ascii());
                assert!(seen.iter().any(|seen| seen == name), "{} in {text:?}", name.escape_ascii());
            }
        }
        assert!(cfg!(miri) || fine > 10_000, "{fine}");
    }
}
