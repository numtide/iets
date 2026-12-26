//! The names that the parser of Nix can make from a text, without a parse.
//!
//! `Filter` looks for some words in the whole text. `each_name` walks over the text as `skip.rs` does, and takes each word.

use crate::code::Late;
use crate::lanes_scan::{classes, three_in_a_row};
use crate::lex::{Lexer, WORDS, class, comment_end, is_class, line_end, wide};
use crate::scan::{Tables, tables};
use crate::skip::{Piece, each_piece};
use crate::strings::unescaped;
use crate::sym;
use crate::table::NumberMap;

/// Calls `see` for each name that the parser of Nix makes, and for a few other words. If the answer is `false`, the text has
/// something that is not clear here, and only `exact.rs` knows its names.
pub fn each_name(text: &[u8], see: impl FnMut(&[u8])) -> bool {
    walk(text, |_| 0, see)
}

/// `each_name` for the parts of the text that have a wanted word. `find` gives the start of the first one from a place on. The
/// word `inherit` is always one.
#[inline(always)]
fn walk(text: &[u8], find: impl FnMut(usize) -> usize, mut see: impl FnMut(&[u8])) -> bool {
    let mut walk = Walk { text, find, next: 0, before: 0, is_alone: false, depth: 0, inherit: None, is_clear: true };
    walk.next = (walk.find)(0);
    each_piece(text, |piece| match piece {
        Piece::Code { from, to } => walk.code(from, to, &mut see),
        Piece::String { from, to } => walk.string(from, to, &mut see),
        Piece::Mark { place, end } => walk.mark(place, end.is_some()),
    });
    walk.is_clear
}

/// Some words that the parser of Nix can make a name of.
pub(crate) struct Filter {
    /// In the order of their bytes. One of them is `inherit`, also if nobody asked for it.
    words: Vec<Vec<u8>>,
    /// By the hash of a word: how many words with this hash somebody asked for.
    hashes: NumberMap,
    /// The first three bytes of the words. Each word is in one of 8 classes, and similar words are in the same one.
    prefixes: [Tables; 3],
    /// A bit for the first two bytes of each word.
    starts: Vec<u64>,
}

impl Filter {
    /// `None` if one of the names is no word, such as `a.b`.
    pub(crate) fn new<'n>(names: impl Iterator<Item = &'n [u8]>) -> Option<Filter> {
        let mut filter = Filter {
            words: names.map(<[u8]>::to_vec).collect(),
            hashes: NumberMap::new(1 << 8),
            prefixes: [Tables::new([0; 32], [0; 32]); 3],
            starts: vec![0; 1 << 10],
        };
        if filter.words.iter().any(|word| word.is_empty() || !word.iter().all(|&c| is_class(c, class::ID))) {
            return None;
        }
        filter.words.push(INHERIT.to_vec());
        filter.hashes.set(sym::hash(INHERIT) as u64, 0);
        for word in &filter.words[..filter.words.len() - 1] {
            let hash = sym::hash(word) as u64;
            filter.hashes.set(hash, filter.hashes.get(hash).unwrap_or(0) + 1);
        }
        filter.words.sort_unstable();
        for i in 0..filter.words.len() {
            filter.add_prefix(i);
        }
        Some(filter)
    }

    /// Nobody asks for this word again. The search still stops at it.
    pub(crate) fn leave_out(&mut self, word: &[u8]) {
        let hash = sym::hash(word) as u64;
        self.hashes.set(hash, self.hashes.get(hash).unwrap() - 1);
    }

    fn add_prefix(&mut self, i: usize) {
        let class = 1 << (i * 8 / self.words.len());
        // `"a\bc"` is the name `abc`.
        for (k, tables) in self.prefixes.iter_mut().enumerate() {
            match self.words[i].get(k) {
                Some(&c) => add_byte(tables, class, c),
                None => (0..=255).for_each(|c| add_byte(tables, class, c)),
            }
            if k > 0 {
                add_byte(tables, class, b'\\');
            }
        }
        let first = self.words[i][0];
        match self.words[i].get(1) {
            Some(&second) => [second, b'\\'].into_iter().for_each(|c| self.add_start(first, c)),
            None => (0..=255).for_each(|c| self.add_start(first, c)),
        }
    }

    fn add_start(&mut self, first: u8, second: u8) {
        let start = first as usize | (second as usize) << 8;
        self.starts[start / 64] |= 1 << (start % 64);
    }

    /// If the answer is `false`, the parser of Nix makes none of the names from this text. `values` gives values that the text
    /// has, in their order. So a word in one of them needs no walk over the text before it.
    pub(crate) fn may_have_name<'c>(&self, text: &[u8], values: impl FnOnce() -> &'c [Late]) -> bool {
        const SHORT: usize = 1 << 15;
        let mut at = self.next_name(text, 0);
        if at < text.len() && text.len() > SHORT {
            let mut values = values();
            while at < text.len() {
                values = &values[values.partition_point(|value| value.end as usize <= at)..];
                match values.first() {
                    Some(value) if (value.start as usize) <= at => {
                        if self.makes_a_name(&text[value.start as usize..value.end as usize]) {
                            return true;
                        }
                        at = self.next_name(text, value.end as usize);
                    }
                    _ => break,
                }
            }
        }
        at < text.len() && self.makes_a_name(text)
    }

    /// A walk over all of the text.
    fn makes_a_name(&self, text: &[u8]) -> bool {
        let mut has_name = false;
        let is_clear = walk(text, |at| self.next_word(text, at), |name| has_name |= self.has(name));
        has_name || !is_clear
    }

    fn has(&self, word: &[u8]) -> bool {
        self.hashes.get(sym::hash(word) as u64).is_some_and(|count| count > 0)
    }

    /// The start of the first of the names from here on, or the end of the text.
    fn next_name(&self, text: &[u8], mut at: usize) -> usize {
        loop {
            at = self.next_word(text, at);
            let is_other = text[at..].starts_with(INHERIT) && !self.has(INHERIT) && {
                let end = Lexer::new(text, at).word_end(at);
                end - at == INHERIT.len() && !text[end..].starts_with(b"\\")
            };
            if !is_other {
                return at;
            }
            at += INHERIT.len();
        }
    }

    /// The start of the first word from here on, or the end of the text.
    #[inline(never)]
    fn next_word(&self, text: &[u8], mut at: usize) -> usize {
        while let Some(lanes) = text.get(at..).and_then(|rest| rest.first_chunk::<66>()) {
            let mut starts = three_in_a_row(lanes, &self.prefixes);
            while starts != 0 {
                let start = at + starts.trailing_zeros() as usize;
                starts &= starts - 1;
                if self.has_word(text, start) {
                    return start;
                }
            }
            at += 64;
        }
        (at..text.len()).find(|&at| self.has_word(text, at)).unwrap_or(text.len())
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
        let is_one = |word: &[u8]| self.hashes.get(sym::hash(word) as u64).is_some();
        is_one(word) || quote < word.len() && is_one(&word[..quote]) || is_part && self.has_start(word)
    }

    /// Whether one of the words starts with `start`.
    fn has_start(&self, start: &[u8]) -> bool {
        let next = self.words.partition_point(|word| &word[..] < start);
        self.words.get(next).is_some_and(|word| word.starts_with(start))
    }
}

const INHERIT: &[u8] = b"inherit";

/// `three_in_a_row` then finds the byte.
fn add_byte(tables: &mut Tables, class: u8, byte: u8) {
    for half in [0, 16] {
        tables.0[half + (byte & 15) as usize] |= class;
        tables.1[half + (byte >> 4) as usize] |= class;
    }
}

struct Walk<'t, F> {
    text: &'t [u8],
    find: F,
    /// The start of a wanted word. There is none between the last piece and this place.
    next: usize,
    /// The last byte of the code before this place, without space and comments.
    before: u8,
    /// Whether nothing but `(` is between this place and the `${` around it.
    is_alone: bool,
    depth: u32,
    /// The depth of the `inherit` whose names come now.
    inherit: Option<u32>,
    is_clear: bool,
}

impl<F: FnMut(usize) -> usize> Walk<'_, F> {
    #[inline(always)]
    fn is_wanted(&mut self, from: usize, to: usize) -> bool {
        if self.next < from {
            self.next = (self.find)(from);
        }
        self.next < to
    }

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
        if self.is_wanted(from, to) {
            self.words(from, to, see);
        }
        (self.before, self.is_alone) = (code[code.len() - 1], false);
    }

    #[inline(always)]
    fn words(&mut self, from: usize, to: usize, see: &mut impl FnMut(&[u8])) {
        // The end of the last word, path or URI.
        let mut done = from;
        for_each_word(self.text, from, to, |start, end| {
            if start < done {
                return;
            }
            let word = &self.text[start..end.unwrap_or(start + 1)];
            if end.is_none() || !is_letter(word[0]) || word == INHERIT {
                done = self.word(from, start, see);
            } else {
                see(word);
            }
        });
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
        if word == INHERIT {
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
        if !self.is_wanted(from, to) {
            return;
        }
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
    use crate::testing::{Random, vm};
    use crate::word::NULL;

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
            assert!(filter.may_have_name(text.as_bytes(), || &[]), "{text}");
        }
        for text in ["", "abcd", "xabc", "a b c", "ab\\ c", "\u{161}bc", "# abc", "\"abc\""] {
            assert!(!filter.may_have_name(text.as_bytes(), || &[]), "{text}");
        }
        assert!(Filter::new([&b"a.b"[..]].into_iter()).is_none());
        assert!(Filter::new([&b""[..]].into_iter()).is_none());
    }

    #[test]
    fn a_name_in_a_large_text() {
        // The parser leaves each of these values out. A word in one of them has no influence on the others.
        let (fill, pad) = (" ".repeat(1 << 15), " ".repeat(50));
        for (value, has_name) in [
            ("f \"abc\" x", false),
            ("# abc\n f x", false),
            ("{ a = \"b \\\" abc\"; }", false),
            ("f (x: abc)", true),
            ("{ a = \"b\"; \"abc\" = 1; }", true),
            ("{ inherit (x) \"b\" \"abc\"; }", true),
            ("{ ${''abc''} = 1; }", true),
        ] {
            for (first, last) in [(value, "1"), ("1", value), ("\"abc\"", value), (value, "\"abc\"")] {
                let text = format!("{{ x1 = [ {first}{pad}];{fill}x2 = ({last}{pad}); }}");
                let mut syms = Syms::new();
                let (_lock, mut vm) = vm();
                let file = vm.files.add_text(b"test", b"/", text.as_bytes());
                let given = [&b"f"[..], b"x", b"abc"].map(|name| (vm.syms.intern(name), NULL));
                vm.compile_file(file, &given).unwrap();
                let values = vm.code.left_out_of(file);
                let texts: Vec<&str> =
                    values.iter().map(|late| &text[late.start as usize..late.end as usize]).collect();
                assert_eq!(texts, [format!("[ {first}{pad}]"), format!("({last}{pad})")]);
                let made = exact::read(text.as_bytes(), Dialect::default(), &mut syms, &[]).made;
                assert_eq!(made.iter().any(|&name| syms.text(name) == b"abc"), has_name, "{text}");
                let filter = Filter::new([&b"abc"[..]].into_iter()).unwrap();
                assert_eq!(filter.may_have_name(text.as_bytes(), || values), has_name, "{first} {last}");
                assert_eq!(filter.may_have_name(text.as_bytes(), || &[]), has_name, "{first} {last}");
            }
        }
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
                    Filter::new([name].into_iter()).is_none_or(|filter| filter.may_have_name(text.as_bytes(), || &[]));
                assert!(may_have, "{} in {text:?}", name.escape_ascii());
                assert!(seen.iter().any(|seen| seen == name), "{} in {text:?}", name.escape_ascii());
            }
        }
        assert!(cfg!(miri) || fine > 10_000, "{fine}");
    }
}
