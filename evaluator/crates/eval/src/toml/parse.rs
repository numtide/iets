//! The parser of toml11 4.4.0: its checks and its way to go on after an error, because a message has all errors.
//!
//! Adapted from its `parser.hpp` and `skip.hpp`. Copyright (c) 2017-now Toru Niina. The license is MIT: see LICENSE.MIT.

use super::problem::{Problem, Source};
use super::syntax::{self, Scan};
use super::table::{Addition, Content, Item, Parsed, Region, Table, TableKind, insert, table_of};
use crate::ahead::Pace;
use crate::run::MAX_NATIVE_DEPTH;
use crate::vm::Vm;
use crate::word::*;

pub struct Parser<'v, 't> {
    vm: &'v mut Vm,
    source: Source<'t>,
    at: usize,
    problems: Vec<Problem>,
    /// The number of open arrays and inline tables.
    depth: u32,
    pace: Pace,
    /// The place of the last `ask`.
    asked: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Bool,
    Int,
    Float,
    Text,
    DateTimeOffset,
    DateTime,
    Date,
    Time,
    Array,
    Table,
}

const DIGIT_HINT: &str = "Hint: valid  : -42, 1_000, 1_2_3_4_5, 0xC0FFEE, 0b0010, 0o755
Hint: invalid: _42, 1__000, 0123
";
const FLOAT_HINT: &str = "Hint: valid  : +1.0, -2e-2, 3.141_592_653_589, inf, nan
Hint: invalid: .0, 1., _1.0, 1.0_, 1_.0, 1.0__0
";
const TIME_HINT: &str = "Hint: valid  : 1979-05-27T07:32:00, 1979-05-27 07:32:00.999999
Hint: invalid: 1979-05-27T7:32:00, 1979-05-27 17:32
";
const DATE_TIME_HINT: &str = "Hint: valid  : 1979-05-27T07:32:00-07:00, 1979-05-27 07:32:00.999999Z
Hint: invalid: 1979-05-27T7:32:00-7:00, 1979-05-27 7:32-00:30";
const OFFSET_HINT: &str = "Hint: valid  : +09:00, -05:30
Hint: invalid: +9:00,  -5:30
";
const KEY_HINT: &str = "Hint: non-ASCII scripts are allowed in toml v1.1.0, but not in v1.0.0.
";
const COMMENT_HINT: &str = "Hint: most of the control characters are not allowed in comments";

impl<'v, 't> Parser<'v, 't> {
    /// `text` ends with a newline or a carriage return.
    pub fn new(vm: &'v mut Vm, text: &'t [u8]) -> Parser<'v, 't> {
        let at = if text.starts_with(b"\xEF\xBB\xBF") { 3 } else { 0 };
        Parser {
            vm,
            source: Source { name: "fromTOML", text },
            at,
            problems: Vec::new(),
            depth: 0,
            pace: Pace::default(),
            asked: 0,
        }
    }

    /// In a loop. If this helper has to end, the rest of the text is no longer there. See `ahead.rs`.
    fn ask(&mut self) {
        // An error can go back.
        if !self.pace.goes_on(200 + 20 * self.at.abs_diff(self.asked)) {
            self.at = self.source.text.len();
        }
        self.asked = self.at;
    }

    fn current(&self) -> u8 {
        self.source.text.get(self.at).copied().unwrap_or(0)
    }

    fn is_end(&self) -> bool {
        self.at >= self.source.text.len()
    }

    fn advance(&mut self) {
        self.at += !self.is_end() as usize;
    }

    fn scan(&mut self, part: &Scan) -> bool {
        part.scan(self.source.text, &mut self.at)
    }

    /// The text that matches.
    fn take(&mut self, part: &Scan) -> Option<&'t [u8]> {
        let start = self.at;
        self.scan(part).then(|| &self.source.text[start..self.at])
    }

    fn is_next(&mut self, part: &Scan) -> bool {
        let start = self.at;
        let is_next = self.scan(part);
        self.at = start;
        is_next
    }

    fn skip_space(&mut self) {
        self.scan(&syntax::SPACE);
    }

    fn region_from(&self, start: usize) -> Region {
        (start as u32, self.at as u32)
    }

    fn problem_at(&self, at: usize, title: &str, text: &str) -> Box<Problem> {
        Box::new(Problem::new(title, self.source.place_at(at), text))
    }

    fn problem(&self, title: &str, text: &str) -> Box<Problem> {
        self.problem_at(self.at, title, text)
    }

    /// A problem at the byte that does not match.
    fn mismatch(&self, title: &str, part: &Scan) -> Box<Problem> {
        let mut at = self.at;
        let expected = part.expected(self.source.text, &mut at);
        self.problem_at(at, title, &format!("expected {expected}"))
    }

    /// If there are new problems, takes the last one.
    fn last_since(&mut self, count: usize) -> Parsed<()> {
        if self.problems.len() > count { Err(Box::new(self.problems.pop().expect("a problem"))) } else { Ok(()) }
    }

    /// `parse_file`
    pub fn document(mut self) -> Result<Table, Vec<Problem>> {
        let mut root = Table::new();
        self.first_comments();
        if let Err(problem) = self.table_body(&mut root) {
            self.problems.push(*problem);
            self.skip_to_table();
        }
        while !self.is_end() {
            self.ask();
            self.skip_lines();
            if let Some((keys, region)) = self.table_name(Addition::TableItem) {
                self.table(&mut root, Addition::TableItem, &keys, region);
            } else if let Some((keys, region)) = self.table_name(Addition::Table) {
                self.table(&mut root, Addition::Table, &keys, region);
            } else {
                let problem = if self.is_next(&Scan::Text("[[")) {
                    self.mismatch("toml::parse_file: invalid array-table key", &syntax::TABLE_ITEM)
                } else {
                    self.mismatch("toml::parse_file: invalid table key", &syntax::TABLE)
                };
                self.problems.push(*problem);
                self.skip_to_table();
            }
        }
        if self.problems.is_empty() { Ok(root) } else { Err(self.problems) }
    }

    /// Only for their errors: the comments are read again with the first table.
    fn first_comments(&mut self) {
        let start = self.at;
        while !self.is_end() {
            match self.comment() {
                Ok(true) => {}
                Ok(false) => {
                    if !self.scan(&syntax::EMPTY_LINE) {
                        self.at = start;
                    }
                    return;
                }
                Err(problem) => {
                    self.problems.push(*problem);
                    self.skip_comments();
                }
            }
        }
    }

    /// `parse_comment_line`: true for a comment, and then the end of the line is read.
    fn comment(&mut self) -> Parsed<bool> {
        let start = self.at;
        self.skip_space();
        if !self.scan(&syntax::COMMENT) {
            self.at = start;
            return Ok(false);
        }
        if self.is_end() || self.scan(&syntax::NEWLINE) {
            return Ok(true);
        }
        while !self.is_end() {
            self.advance();
            if self.current() == b'\n' {
                self.advance();
                break;
            }
        }
        let title = "toml::parse_comment_line: newline (LF / CRLF) or EOF is expected";
        Err(Box::new(self.problem(title, "but got this").hint(COMMENT_HINT)))
    }

    /// `skip_multiline_spacer`: true if there was a newline.
    fn skip_lines(&mut self) -> bool {
        let mut has_newline = false;
        loop {
            if self.scan(&syntax::COMMENT_LINE) || self.scan(&syntax::NEWLINE) {
                has_newline = true;
            } else if let b' ' | b'\t' = self.current() {
                self.at += 1;
            } else {
                return has_newline;
            }
        }
    }

    /// The keys between the brackets, and the region of all of it. If a key is wrong, it stays behind that key.
    fn table_name(&mut self, what: Addition) -> Option<(Vec<Sym>, Region)> {
        let start = self.at;
        let (part, brackets) = if what == Addition::Table { (&syntax::TABLE, 1) } else { (&syntax::TABLE_ITEM, 2) };
        if !self.scan(part) {
            return None;
        }
        let region = self.region_from(start);
        self.at = start + brackets;
        self.skip_space();
        let (keys, _) = self.key().ok()?;
        self.at = region.1 as usize;
        Some((keys, region))
    }

    /// The rest of a table after its name.
    fn table(&mut self, root: &mut Table, what: Addition, keys: &[Sym], region: Region) {
        if let Err(problem) = self.end_of_name() {
            self.problems.push(*problem);
            return self.skip_to_table();
        }
        let item = Item { content: Content::Table(TableKind::Explicit, Table::new()), region };
        let mut unused = Table::new();
        let table = match insert(self.source, what, root, keys, region, item) {
            Ok(item) => table_of(item),
            Err(problem) => {
                self.problems.push(*problem);
                &mut unused
            }
        };
        if let Err(problem) = self.table_body(table) {
            self.problems.push(*problem);
            self.skip_to_table();
        }
    }

    fn end_of_name(&mut self) -> Parsed<()> {
        if self.comment()? {
            return Ok(());
        }
        self.skip_space();
        if self.is_end() || self.scan(&syntax::NEWLINE) {
            return Ok(());
        }
        Err(self.mismatch("toml::parse_file: newline (or EOF) expected", &syntax::NEWLINE))
    }

    /// `parse_table`: the lines `key = value`.
    fn table_body(&mut self, table: &mut Table) -> Parsed<()> {
        let count = self.problems.len();
        let mut has_newline = true;
        while !self.is_end() {
            self.ask();
            let start = self.at;
            has_newline |= self.skip_lines();
            if self.is_end() {
                break;
            }
            if self.is_next(&syntax::TABLE_START) {
                self.at = start;
                break;
            }
            if !has_newline {
                return Err(self.problem("toml::parse_table: newline (LF / CRLF) or EOF is expected", "here"));
            }
            has_newline = false;
            match self.key_and_value() {
                Ok((keys, region, item)) => {
                    match self.comment() {
                        Ok(is_comment) => has_newline = is_comment,
                        Err(problem) => self.problems.push(*problem),
                    }
                    if let Err(problem) = insert(self.source, Addition::Key, table, &keys, region, item) {
                        self.problems.push(*problem);
                    }
                }
                Err(problem) => {
                    self.problems.push(*problem);
                    self.skip_key_and_value();
                }
            }
        }
        self.last_since(count)
    }

    fn key_and_value(&mut self) -> Parsed<(Vec<Sym>, Region, Item)> {
        let start = self.at;
        let (keys, region) = self.key().inspect_err(|_| self.at = start)?;
        if !self.scan(&syntax::EQUALS) {
            let title = "toml::parse_key_value_pair: invalid key value separator `=`";
            let problem = self.mismatch(title, &syntax::EQUALS);
            self.at = start;
            return Err(problem);
        }
        Ok((keys, region, self.value()?))
    }

    fn key(&mut self) -> Parsed<(Vec<Sym>, Region)> {
        let start = self.at;
        let mut keys = Vec::new();
        while !self.is_end() {
            keys.push(self.simple_key()?);
            if !self.scan(&syntax::DOT) {
                break;
            }
        }
        if keys.is_empty() {
            let title = "toml::parse_key: expected a new key, but got nothing";
            return Err(self.problem_at(start, title, "reached EOF"));
        }
        Ok((keys, self.region_from(start)))
    }

    fn simple_key(&mut self) -> Parsed<Sym> {
        let text = match self.current() {
            b'"' => self.basic_string()?,
            b'\'' => self.literal_string()?.into(),
            _ => self.bare_key()?.into(),
        };
        Ok(self.vm.syms.intern(&text))
    }

    fn bare_key(&mut self) -> Parsed<&'t [u8]> {
        self.take(&syntax::BARE_KEY).ok_or_else(|| {
            let title = "toml::parse_simple_key: invalid key: key must be \"quoted\", 'quoted-literal', or bare key.";
            Box::new(self.mismatch(title, &syntax::BARE_KEY).hint(KEY_HINT))
        })
    }

    fn value(&mut self) -> Parsed<Item> {
        let start = self.at;
        let content = match self.kind()? {
            Kind::Bool => self.boolean()?,
            Kind::Int => self.integer()?,
            Kind::Float => self.float()?,
            Kind::Text => self.string()?,
            Kind::DateTimeOffset => {
                Content::Time(format!("{}T{}{}", self.date()?, self.time_after_date()?, self.offset(start)?))
            }
            Kind::DateTime => Content::Time(format!("{}T{}", self.date()?, self.time_after_date()?)),
            Kind::Date => Content::Time(self.date()?),
            Kind::Time => Content::Time(self.time()?),
            Kind::Array => self.nested(Self::array)?,
            Kind::Table => self.nested(Self::inline_table)?,
        };
        Ok(Item { content, region: self.region_from(start) })
    }

    fn nested(&mut self, read: fn(&mut Self) -> Parsed<Content>) -> Parsed<Content> {
        if self.depth >= MAX_NATIVE_DEPTH {
            self.at = self.source.text.len();
            return Err(self.problem("too many levels of arrays and inline tables", "here"));
        }
        self.depth += 1;
        let content = read(self);
        self.depth -= 1;
        content
    }

    /// `guess_value_type`
    fn kind(&mut self) -> Parsed<Kind> {
        let name = match self.current() {
            b'"' | b'\'' => return Ok(Kind::Text),
            b'[' => return Ok(Kind::Array),
            b'{' => return Ok(Kind::Table),
            b't' | b'f' => return Ok(Kind::Bool),
            b'i' if self.is_next(&Scan::Text("inf")) => return Ok(Kind::Float),
            b'n' if self.is_next(&Scan::Text("nan")) => return Ok(Kind::Float),
            b'T' => "true",
            b'F' => "false",
            b'i' | b'I' => "inf",
            b'n' | b'N' => "nan",
            _ => return self.kind_of_number(),
        };
        let part = if name.len() == 3 { &syntax::FLOAT } else { &syntax::BOOLEAN };
        let title = format!("toml::parse_value: `{name}` must be in lowercase. A string must be surrounded by quotes.");
        Err(self.mismatch(&title, part))
    }

    /// `guess_number_type`. It does not move.
    fn kind_of_number(&mut self) -> Parsed<Kind> {
        let start = self.at;
        let kind = self.scan_number();
        self.at = start;
        kind
    }

    fn scan_number(&mut self) -> Parsed<Kind> {
        if self.scan(&syntax::DATE_TIME_OFFSET) {
            return Ok(Kind::DateTimeOffset);
        }
        if self.scan(&syntax::DATE_TIME) {
            return if let b'+' | b'-' = self.current() {
                let problem = self.mismatch("bad offset: must be [+-]HH:MM or Z", &syntax::OFFSET);
                Err(Box::new(problem.hint(OFFSET_HINT)))
            } else {
                Ok(Kind::DateTime)
            };
        }
        if self.scan(&syntax::DATE) {
            return self.check_after_date();
        }
        if self.scan(&syntax::TIME) {
            return Ok(Kind::Time);
        }
        if self.scan(&syntax::FLOAT) {
            return if self.current() == b'_' {
                let title = "bad float: `_` must be surrounded by digits";
                Err(Box::new(self.problem(title, "invalid underscore").hint(FLOAT_HINT)))
            } else {
                Ok(Kind::Float)
            };
        }
        let start = self.at;
        if self.scan(&syntax::INTEGER) {
            return self.check_after_integer(start);
        }
        Err(Box::new(match self.current() {
            b'.' => self
                .problem("bad float: integer part is required before decimal point", "missing integer part")
                .hint(FLOAT_HINT),
            b'_' => self
                .problem("bad number: `_` must be surrounded by digits", "digits required before `_`")
                .hint(DIGIT_HINT),
            _ => *self.problem("bad format: unknown value appeared", "here"),
        }))
    }

    fn check_after_date(&mut self) -> Parsed<Kind> {
        let c = self.current();
        if let b'T' | b't' | b' ' = c {
            self.advance();
            if c != b' ' || self.current().is_ascii_digit() {
                let problem = self.mismatch("bad time: must be HH:MM:SS.subsec", &syntax::TIME);
                return Err(Box::new(problem.hint(TIME_HINT)));
            }
        }
        if c.is_ascii_digit() {
            let problem = self.mismatch("bad datetime: missing T or space", &syntax::TIME_START);
            return Err(Box::new(problem.hint(TIME_HINT)));
        }
        Ok(Kind::Date)
    }

    fn check_after_integer(&mut self, start: usize) -> Parsed<Kind> {
        let text = &self.source.text[start..self.at];
        let problem = match self.current() {
            b'_' if matches!(text, b"0" | b"-0" | b"+0") => {
                self.problem("bad integer: leading zero is not allowed in decimal int", "leading zero").hint(DIGIT_HINT)
            }
            b'_' => {
                self.problem("bad integer: `_` must be surrounded by digits", "invalid underscore").hint(DIGIT_HINT)
            }
            b'0' => {
                let problem = self.problem_at(self.at - 1, "bad integer: leading zero", "leading zero is not allowed");
                problem.hint(DIGIT_HINT)
            }
            b'1'..=b'9' => self
                .problem("bad integer: invalid digit after an integer", "this digit is not allowed")
                .hint(DIGIT_HINT),
            b':' | b'-' => self.problem("bad datetime: invalid format", "here").hint(DATE_TIME_HINT),
            b'.' | b'e' | b'E' => self.problem("bad float: invalid format", "here").hint(FLOAT_HINT),
            _ => return Ok(Kind::Int),
        };
        Err(Box::new(problem))
    }

    fn boolean(&mut self) -> Parsed<Content> {
        match self.take(&syntax::BOOLEAN) {
            Some(text) => Ok(Content::Value(if text == b"true" { TRUE } else { FALSE })),
            None => Err(self.mismatch(
                "toml::parse_boolean: invalid boolean: boolean must be `true` or `false`, in lowercase. \
                 string must be surrounded by `\"`",
                &syntax::BOOLEAN,
            )),
        }
    }

    fn integer(&mut self) -> Parsed<Content> {
        let start = self.at;
        let rest = &self.source.text[start..];
        let unsigned = if let [b'+' | b'-', rest @ ..] = rest { rest } else { rest };
        let (name, base, part) = match unsigned {
            [b'0', b'x', ..] => ("hex", 16, &syntax::HEX),
            [b'0', b'o', ..] => ("oct", 8, &syntax::OCTAL),
            [b'0', b'b', ..] => ("bin", 2, &syntax::BINARY),
            _ => ("dec", 10, &syntax::DECIMAL),
        };
        let Some(text) = self.take(part) else {
            let example = match base {
                16 => "0xC0FFEE, 0xdead_beef",
                8 => "0o775, 0o04_44",
                _ => "0b0101, 0b1111_0000",
            };
            let title = format!("toml::parse_{name}_integer: invalid integer: {name}_int must be like: {example}");
            return Err(self.mismatch(&title, part));
        };
        let digits = without_underscores(if base == 10 { text } else { &text[2..] });
        i64::from_str_radix(&digits, base).map(|i| Content::Value(self.vm.heap.int(i))).map_err(|_| {
            let limit = if base == 10 { "digits" } else { "value" };
            let title = format!("toml::parse_{name}_integer: too large integer: current max {limit} = 2^63");
            let problem = self.problem(&title, "must be < 2^63");
            self.at = start;
            problem
        })
    }

    fn float(&mut self) -> Parsed<Content> {
        let text = without_underscores(self.take(&syntax::FLOAT).expect("a float"));
        let value = match text.trim_start_matches(['+', '-']) {
            "inf" => f64::INFINITY,
            "nan" => f64::NAN,
            digits => digits.parse().expect("a float"),
        };
        // The C library of macOS also gives an error for a number that is too small.
        let is_zero =
            || text.split(['e', 'E']).next().is_some_and(|digits| !digits.contains(|c| ('1'..='9').contains(&c)));
        let is_too_small = cfg!(target_os = "macos") && (value.is_subnormal() || value == 0.0 && !is_zero());
        if is_too_small || value.is_infinite() && !text.ends_with("inf") {
            return Err(self.problem("toml::parse_floating: failed to read floating point value from stream", "here"));
        }
        Ok(Content::Value(self.vm.heap.float(if text.starts_with('-') { -value } else { value })))
    }

    fn date(&mut self) -> Parsed<String> {
        let start = self.at;
        let text = self.take(&syntax::DATE).expect("a date");
        let number = |from: usize, to: usize| number_of(&text[from..to]);
        let (year, month, day) = (number(0, 4), number(5, 7), number(8, 10));
        let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            2 => 28 + is_leap as u32,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        if !(1..=12).contains(&month) || !(1..=days).contains(&day) {
            let text = "month must be 01-12, day must be any of 01-28,29,30,31 depending on the month/year.";
            return Err(self.problem_at(start, "toml::parse_local_date: invalid date.", text));
        }
        Ok(String::from_utf8_lossy(text).into_owned())
    }

    fn time_after_date(&mut self) -> Parsed<String> {
        self.advance();
        self.time()
    }

    /// With as many groups of three digits after the point as Nix writes.
    fn time(&mut self) -> Parsed<String> {
        let start = self.at;
        let text = self.take(&syntax::TIME).expect("a time");
        let problem = if number_of(&text[..2]) >= 24 || number_of(&text[3..5]) >= 60 {
            "hour must be 00-23, minute must be 00-59."
        } else if number_of(&text[6..8]) > 60 {
            "second must be 00-60."
        } else {
            let mut digits = text.get(9..).unwrap_or_default().to_vec();
            digits.resize(9, b'0');
            while digits.ends_with(b"000") {
                digits.truncate(digits.len() - 3);
            }
            let point = if digits.is_empty() { "" } else { "." };
            return Ok(format!("{}{point}{}", String::from_utf8_lossy(&text[..8]), String::from_utf8_lossy(&digits)));
        };
        Err(self.problem_at(start, "toml::parse_local_time: invalid time.", problem))
    }

    /// The date starts at `start`.
    fn offset(&mut self, start: usize) -> Parsed<String> {
        let text = self.take(&syntax::OFFSET).expect("an offset");
        if let b'z' | b'Z' = text[0] {
            return Ok("Z".to_string());
        }
        let (hours, minutes) = (number_of(&text[1..3]), number_of(&text[4..6]));
        if hours > 24 || minutes > 60 {
            let title = "toml::parse_offset_datetime: too large offset: |hour| <= 24, |minute| <= 60";
            return Err(Box::new(Problem::new(title, self.source.place(start, self.at), "here")));
        }
        let all = hours * 60 + minutes;
        if all == 0 {
            return Ok("Z".to_string());
        }
        Ok(format!("{}{:02}:{:02}", text[0] as char, all / 60, all % 60))
    }

    fn string(&mut self) -> Parsed<Content> {
        let text = if self.is_next(&Scan::Text("\"\"\"")) {
            self.long_string("basic", &syntax::LONG_BASIC_STRING)?
        } else if self.is_next(&Scan::Text("'''")) {
            let text = self.long_string("literal", &syntax::LONG_LITERAL_STRING)?;
            return Ok(Content::Value(self.vm.heap.string(text, 0)));
        } else if self.current() == b'"' {
            let text = self.basic_string()?;
            return Ok(self.text(&text));
        } else {
            let text = self.literal_string()?;
            return Ok(Content::Value(self.vm.heap.string(text, 0)));
        };
        let text = unescape(text)?;
        Ok(self.text(&text))
    }

    fn text(&mut self, text: &[u8]) -> Content {
        if text.contains(&0) { Content::WithNul(text.to_vec()) } else { Content::Value(self.vm.heap.string(text, 0)) }
    }

    /// The part between the quotes, without the first newline.
    fn long_string(&mut self, name: &str, part: &Scan) -> Parsed<&'t [u8]> {
        let Some(text) = self.take(part) else {
            return Err(self.mismatch(&format!("toml::parse_ml_{name}_string: invalid string format"), part));
        };
        let text = &text[3..text.len() - 3];
        Ok(text.strip_prefix(b"\n").or(text.strip_prefix(b"\r\n")).unwrap_or(text))
    }

    fn basic_string(&mut self) -> Parsed<std::borrow::Cow<'t, [u8]>> {
        let part = &syntax::BASIC_STRING;
        let Some(text) = self.take(part) else {
            return Err(self.mismatch("toml::parse_basic_string: invalid string format", part));
        };
        unescape(&text[1..text.len() - 1])
    }

    fn literal_string(&mut self) -> Parsed<&'t [u8]> {
        let part = &syntax::LITERAL_STRING;
        match self.take(part) {
            Some(text) => Ok(&text[1..text.len() - 1]),
            None => Err(self.mismatch("toml::parse_literal_string: invalid string format", part)),
        }
    }

    fn array(&mut self) -> Parsed<Content> {
        let count = self.problems.len();
        let mut items = Vec::new();
        self.advance();
        self.skip_lines();
        let mut has_comma = true;
        let mut failed = Vec::new();
        while !self.is_end() && self.current() != b']' {
            self.ask();
            if !has_comma {
                let title = "toml::parse_array: expected value-separator `,` or closing `]`";
                return Err(self.problem(title, "here"));
            }
            let value = self.at;
            match self.value() {
                Ok(item) => {
                    items.push(item);
                    self.skip_lines();
                    has_comma = self.scan(&Scan::Byte(b','));
                    if let Err(problem) = self.comment() {
                        self.problems.push(*problem);
                    }
                    if has_comma {
                        self.skip_lines();
                    }
                }
                Err(problem) => {
                    self.problems.push(*problem);
                    let start = self.at;
                    self.skip_value();
                    // It can go back. The original has an endless loop then, if it comes to the same value again.
                    if self.at == start || failed.contains(&value) {
                        break;
                    }
                    failed.push(value);
                }
            }
        }
        if self.current() != b']' {
            let title = "toml::parse_array: missing closing bracket `]`";
            return Err(self.problem(title, "expected `]`, reached EOF"));
        }
        self.advance();
        // The original gives the last problem again and also keeps it.
        match self.problems.get(count..).and_then(<[Problem]>::last) {
            Some(problem) => Err(Box::new(problem.clone())),
            None => Ok(Content::Array(items)),
        }
    }

    fn inline_table(&mut self) -> Parsed<Content> {
        let count = self.problems.len();
        let mut table = Table::new();
        self.advance();
        self.skip_space();
        let (mut is_first, mut has_comma) = (true, false);
        while !self.is_end() {
            self.ask();
            if self.current() == b'}' {
                if has_comma {
                    let title = "toml::parse_inline_table: trailing comma is not allowed in TOML-v1.0.0)";
                    return Err(self.problem(title, "here"));
                }
                break;
            }
            if !has_comma && !is_first {
                let title = "toml::parse_inline_table: expected value-separator `,` or closing `}`";
                return Err(self.problem(title, "here"));
            }
            is_first = false;
            let (keys, region, item) = match self.key_and_value() {
                Ok(entry) => entry,
                Err(problem) => {
                    self.problems.push(*problem);
                    self.skip_until(b"}\n");
                    break;
                }
            };
            if let Err(problem) = insert(self.source, Addition::Key, &mut table, &keys, region, item) {
                self.problems.push(*problem);
                self.skip_until(b",\n}");
                has_comma = self.current() == b',';
                continue;
            }
            self.skip_space();
            has_comma = self.scan(&Scan::Byte(b','));
            self.skip_space();
        }
        if self.current() != b'}' {
            let title = "toml::parse_inline_table: missing closing bracket `}`";
            return Err(self.problem(title, "expected `}`, reached line end"));
        }
        self.advance();
        self.last_since(count)?;
        Ok(Content::Table(TableKind::Inline, table))
    }

    fn skip_until(&mut self, ends: &[u8]) {
        while !self.is_end() && !ends.contains(&self.current()) {
            self.at += 1;
        }
    }

    /// The original has an endless loop for a line with a comment here.
    fn skip_comments(&mut self) {
        while !self.is_end() {
            self.skip_space();
            if self.current() == b'#' {
                self.skip_until(b"\n");
                self.advance();
            } else if !self.scan(&syntax::NEWLINE) {
                return;
            }
        }
    }

    fn skip_string(&mut self) {
        for quotes in ["\"\"\"", "'''"] {
            if self.scan(&Scan::Text(quotes)) {
                while !self.is_end() && !self.scan(&Scan::Text(quotes)) {
                    self.at += 1;
                }
                return;
            }
        }
        let quote = self.current();
        self.advance();
        self.skip_until(&[quote, b'\n']);
        self.advance();
    }

    fn skip_array(&mut self) {
        self.advance();
        let mut returned = Vec::new();
        while !self.is_end() {
            match self.current() {
                b'"' | b'\'' => self.skip_string(),
                b'#' => self.skip_comments(),
                b'{' => self.skip_inner(Self::skip_inline_table, &mut returned),
                b'[' if self.is_table_name() => return,
                b'[' => self.skip_inner(Self::skip_array, &mut returned),
                b'=' => {
                    let line = self.source.text[..self.at].iter().rposition(|&c| c == b'\n');
                    self.at = line.map_or(0, |i| i + 1);
                    return;
                }
                b']' => return,
                _ => self.at += 1,
            }
        }
    }

    fn skip_inline_table(&mut self) {
        self.advance();
        let mut returned = Vec::new();
        while !self.is_end() {
            match self.current() {
                b'"' | b'\'' => self.skip_string(),
                b'#' => return self.skip_comments(),
                b'[' if self.is_table_name() => return,
                b'[' => self.skip_inner(Self::skip_array, &mut returned),
                b'{' => self.skip_inner(Self::skip_inline_table, &mut returned),
                b'}' | b'\n' => return,
                _ => self.at += 1,
            }
        }
    }

    /// The inner part can go back to the start of the line. The original has no end if the outer part, which `returned` belongs to,
    /// then comes to the same inner part again.
    fn skip_inner(&mut self, skip: fn(&mut Self), returned: &mut Vec<usize>) {
        let start = self.at;
        if self.depth >= MAX_NATIVE_DEPTH || returned.contains(&start) {
            self.at = self.source.text.len();
            return;
        }
        self.depth += 1;
        skip(self);
        self.depth -= 1;
        if self.at <= start {
            returned.push(start);
        }
    }

    fn is_table_name(&mut self) -> bool {
        self.is_next(&syntax::TABLE) || self.is_next(&syntax::TABLE_ITEM)
    }

    fn skip_value(&mut self) {
        match self.kind() {
            Ok(Kind::Text) => self.skip_string(),
            Ok(Kind::Array) => self.skip_array(),
            Ok(Kind::Table) => self.skip_inline_table(),
            _ => self.skip_until(b"\n,]}"),
        }
    }

    fn skip_key_and_value(&mut self) {
        self.skip_until(b"=\n");
        if self.current() == b'=' {
            self.skip_value();
        }
    }

    fn skip_to_table(&mut self) {
        while !self.is_end() {
            if self.current() == b'\n' {
                self.at += 1;
                let line = self.at;
                self.skip_space();
                if self.is_table_name() {
                    self.at = line;
                    return;
                }
            }
            self.advance();
        }
    }
}

fn number_of(digits: &[u8]) -> u32 {
    digits.iter().fold(0, |number, c| number * 10 + (c - b'0') as u32)
}

fn without_underscores(text: &[u8]) -> String {
    text.iter().filter(|&&c| c != b'_').map(|&c| c as char).collect()
}

/// Replaces the escapes in a text that has the right syntax.
fn unescape(text: &[u8]) -> Parsed<std::borrow::Cow<'_, [u8]>> {
    if !text.contains(&b'\\') {
        return Ok(text.into());
    }
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        if text[at] != b'\\' {
            out.push(text[at]);
            at += 1;
        } else if !syntax::ESCAPED_NEWLINE.scan(text, &mut at) {
            at += escape(&text[at..], &mut out)?;
        }
    }
    Ok(out.into())
}

/// Adds the character of the escape at the start of `text`, and gives the length of the escape.
fn escape(text: &[u8], out: &mut Vec<u8>) -> Parsed<usize> {
    let c = match text[1] {
        b'b' => 8,
        b'f' => 12,
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        b'u' => return code_point(text, 6, out),
        b'U' => return code_point(text, 10, out),
        c => c,
    };
    out.push(c);
    Ok(2)
}

fn code_point(text: &[u8], len: usize, out: &mut Vec<u8>) -> Parsed<usize> {
    let digits = std::str::from_utf8(&text[2..len]).expect("digits");
    let code = u32::from_str_radix(digits, 16).expect("digits");
    let Some(c) = char::from_u32(code) else {
        let (title, note) = if code < 0x110000 {
            ("toml::parse_utf8_codepoint: [0xD800, 0xDFFF] is not a valid UTF-8", "here")
        } else {
            ("toml::parse_utf8_codepoint: input codepoint is too large.", "must be in range [0x00, 0x10FFFF]")
        };
        let source = Source { name: "internal temporary", text };
        return Err(Box::new(Problem::new(title, source.place(1, len), note)));
    };
    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    Ok(len)
}
