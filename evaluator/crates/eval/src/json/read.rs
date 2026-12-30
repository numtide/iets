//! `builtins.fromJSON`. The checks, their order and the messages are those of nlohmann/json 3.12.0, which Nix uses.

use crate::ahead::Pace;
use crate::error::{Class, Failed, Msg};
use crate::vm::Vm;
use crate::word::*;

#[derive(Clone, Copy, PartialEq)]
enum Token {
    BeginArray,
    EndArray,
    BeginObject,
    EndObject,
    Colon,
    Comma,
    Constant(Word),
    /// Its bytes are in `Reader::string`.
    Text,
    Int(i64),
    /// Too large for an integer of Nix.
    Large(u64),
    Float(f64),
    End,
    /// The reason is in `Reader::problem`.
    Bad,
}

impl Token {
    fn name(self) -> &'static str {
        match self {
            Token::BeginArray => "'['",
            Token::EndArray => "']'",
            Token::BeginObject => "'{'",
            Token::EndObject => "'}'",
            Token::Colon => "':'",
            Token::Comma => "','",
            Token::Constant(TRUE) => "true literal",
            Token::Constant(FALSE) => "false literal",
            Token::Constant(_) => "null literal",
            Token::Text => "string literal",
            Token::Int(_) | Token::Large(_) | Token::Float(_) => "number literal",
            Token::End => "end of input",
            Token::Bad => "<parse error>",
        }
    }
}

const VALUE: &str = "'[', '{', or a literal";

const CONTROL_NAMES: [&str; 32] = [
    "NUL", "SOH", "STX", "ETX", "EOT", "ENQ", "ACK", "BEL", "BS", "HT", "LF", "VT", "FF", "CR", "SO", "SI", "DLE",
    "DC1", "DC2", "DC3", "DC4", "NAK", "SYN", "ETB", "CAN", "EM", "SUB", "ESC", "FS", "GS", "RS", "US",
];

struct Reader<'t> {
    text: &'t [u8],
    /// The number of bytes that are read. The end counts as one more.
    at: usize,
    /// Where the last string or number starts. A message shows the text from there on.
    start: usize,
    /// The last string, or an empty one if it has no escape and is a part of the text.
    unescaped: Vec<u8>,
    has_escape: bool,
    problem: String,
    /// Whether all numbers and strings must be possible in Nix.
    is_for_nix: bool,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn get(&mut self) -> Option<u8> {
        let c = self.peek();
        self.at += 1;
        c
    }

    fn bad(&mut self, problem: impl Into<String>) -> Token {
        self.problem = problem.into();
        Token::Bad
    }

    fn token(&mut self) -> Token {
        if self.at == 0 && self.peek() == Some(0xEF) {
            self.at += 1;
            if !(self.get() == Some(0xBB) && self.get() == Some(0xBF)) {
                return self.bad("invalid BOM; must be 0xEF 0xBB 0xBF if given");
            }
        }
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.at += 1;
        }
        match self.get() {
            Some(b'[') => Token::BeginArray,
            Some(b']') => Token::EndArray,
            Some(b'{') => Token::BeginObject,
            Some(b'}') => Token::EndObject,
            Some(b':') => Token::Colon,
            Some(b',') => Token::Comma,
            Some(b't') => self.constant(b"rue", TRUE),
            Some(b'f') => self.constant(b"alse", FALSE),
            Some(b'n') => self.constant(b"ull", NULL),
            Some(b'"') => self.scan_string(),
            Some(first @ (b'-' | b'0'..=b'9')) => self.number(first),
            None | Some(0) => Token::End,
            _ => self.bad("invalid literal"),
        }
    }

    fn constant(&mut self, rest: &[u8], value: Word) -> Token {
        if rest.iter().all(|&c| self.get() == Some(c)) { Token::Constant(value) } else { self.bad("invalid literal") }
    }

    fn skip_digits(&mut self) {
        while let Some(b'0'..=b'9') = self.peek() {
            self.at += 1;
        }
    }

    fn get_digit(&mut self) -> bool {
        self.get().is_some_and(|c| c.is_ascii_digit())
    }

    fn number(&mut self, first: u8) -> Token {
        self.start = self.at - 1;
        if first == b'-' && !self.get_digit() {
            return self.bad("invalid number; expected digit after '-'");
        }
        if self.text[self.at - 1] != b'0' {
            self.skip_digits();
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.at += 1;
            if !self.get_digit() {
                return self.bad("invalid number; expected digit after '.'");
            }
            self.skip_digits();
        }
        if let Some(b'e' | b'E') = self.peek() {
            is_float = true;
            self.at += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.at += 1;
                if !self.get_digit() {
                    return self.bad("invalid number; expected digit after exponent sign");
                }
            } else if !self.get_digit() {
                return self.bad("invalid number; expected '+', '-', or digit after exponent");
            }
            self.skip_digits();
        }
        let text = std::str::from_utf8(&self.text[self.start..self.at]).expect("ASCII");
        if !is_float {
            if let Ok(i) = text.parse() {
                return Token::Int(i);
            }
            if let Ok(i) = text.parse() {
                return Token::Large(i);
            }
        }
        Token::Float(text.parse().expect("a number"))
    }

    /// The first quote is read.
    fn scan_string(&mut self) -> Token {
        self.start = self.at - 1;
        self.has_escape = false;
        self.unescaped.clear();
        let mut copied = self.at;
        loop {
            match self.get() {
                Some(b'"') => {
                    if self.has_escape {
                        self.unescaped.extend_from_slice(&self.text[copied..self.at - 1]);
                    }
                    return Token::Text;
                }
                Some(b'\\') => {
                    self.has_escape = true;
                    self.unescaped.extend_from_slice(&self.text[copied..self.at - 1]);
                    if let Err(problem) = self.escape() {
                        return self.bad(problem);
                    }
                    copied = self.at;
                }
                Some(b' '..=0x7F) => {}
                Some(c @ 0..=0x1F) => return self.bad(control_problem(c)),
                Some(first) => {
                    if !self.rest_of_character(first) {
                        return self.bad("invalid string: ill-formed UTF-8 byte");
                    }
                }
                None => return self.bad("invalid string: missing closing quote"),
            }
        }
    }

    /// `first` is not ASCII. It reads up to the first byte that is wrong.
    fn rest_of_character(&mut self, first: u8) -> bool {
        let (second, more) = match first {
            0xC2..=0xDF => (0x80..=0xBF, 0),
            0xE0 => (0xA0..=0xBF, 1),
            0xED => (0x80..=0x9F, 1),
            0xE1..=0xEF => (0x80..=0xBF, 1),
            0xF0 => (0x90..=0xBF, 2),
            0xF1..=0xF3 => (0x80..=0xBF, 2),
            0xF4 => (0x80..=0x8F, 2),
            _ => return false,
        };
        self.get().is_some_and(|c| second.contains(&c))
            && (0..more).all(|_| self.get().is_some_and(|c| (0x80..=0xBF).contains(&c)))
    }

    fn escape(&mut self) -> Result<(), &'static str> {
        let c = match self.get() {
            Some(c @ (b'"' | b'\\' | b'/')) => c,
            Some(b'b') => 8,
            Some(b'f') => 12,
            Some(b'n') => b'\n',
            Some(b'r') => b'\r',
            Some(b't') => b'\t',
            Some(b'u') => {
                let c = self.escaped_character()?;
                self.unescaped.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                return Ok(());
            }
            _ => return Err("invalid string: forbidden character after backslash"),
        };
        self.unescaped.push(c);
        Ok(())
    }

    fn escaped_character(&mut self) -> Result<char, &'static str> {
        const NO_LOW_SURROGATE: &str = "invalid string: surrogate U+D800..U+DBFF must be followed by U+DC00..U+DFFF";
        let mut code = self.four_digits()?;
        if (0xDC00..0xE000).contains(&code) {
            return Err("invalid string: surrogate U+DC00..U+DFFF must follow U+D800..U+DBFF");
        }
        if (0xD800..0xDC00).contains(&code) {
            if !(self.get() == Some(b'\\') && self.get() == Some(b'u')) {
                return Err(NO_LOW_SURROGATE);
            }
            let low = self.four_digits()?;
            if !(0xDC00..0xE000).contains(&low) {
                return Err(NO_LOW_SURROGATE);
            }
            code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
        }
        Ok(char::from_u32(code).expect("no surrogate"))
    }

    fn four_digits(&mut self) -> Result<u32, &'static str> {
        let mut code = 0;
        for _ in 0..4 {
            let digit = self.get().and_then(|c| (c as char).to_digit(16));
            code = code << 4 | digit.ok_or("invalid string: '\\u' must be followed by 4 hex digits")?;
        }
        Ok(code)
    }

    /// The last string.
    fn string(&self) -> &[u8] {
        if self.has_escape { &self.unescaped } else { &self.text[self.start + 1..self.at - 1] }
    }

    /// What was read since the last string or number started.
    fn last_read(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for &c in &self.text[self.start..self.at.min(self.text.len())] {
            if c < b' ' { out.extend_from_slice(format!("<U+{c:04X}>").as_bytes()) } else { out.push(c) }
        }
        out
    }

    /// `expected` is empty if any value would do and `token` is bad.
    fn message(&self, token: Token, context: &str, expected: &str) -> Msg {
        let read = &self.text[..self.at.min(self.text.len())];
        let line = read.iter().filter(|&&c| c == b'\n').count() + 1;
        let is_number = matches!(token, Token::Int(_) | Token::Large(_) | Token::Float(_));
        // The original reads the byte after a number and puts it back, which does not bring back the column.
        let column = match self.peek() {
            Some(b'\n') if is_number => 0,
            _ => self.at - read.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1),
        };
        let start = format!("[json.exception.parse_error.101] parse error at line {line}, column {column}: ");
        if token == Token::End && self.at == 1 && context == "value" && expected == VALUE {
            return Msg::from(start).text(
                "attempting to parse an empty input; check that your input string or stream contains the expected JSON",
            );
        }
        let msg = Msg::from(start).text("syntax error while parsing ").text(context).text(" - ");
        let msg = match token {
            Token::Bad => msg.text(&self.problem).text("; last read: '").plain(&self.last_read()).text("'"),
            _ => msg.text("unexpected ").text(token.name()),
        };
        if expected.is_empty() { msg } else { msg.text("; expected ").text(expected) }
    }
}

fn control_problem(c: u8) -> String {
    let short = match c {
        8 => " or \\b",
        9 => " or \\t",
        10 => " or \\n",
        12 => " or \\f",
        13 => " or \\r",
        _ => "",
    };
    let name = CONTROL_NAMES[c as usize];
    format!("invalid string: control character U+{c:04X} ({name}) must be escaped to \\u{c:04X}{short}")
}

/// An open array or object, and where its items start in `Values`.
#[derive(Clone, Copy)]
enum Open {
    Array(usize),
    Object(usize),
}

/// The values of all arrays and objects that are open. There is no recursion, so the depth has no limit.
#[derive(Default)]
struct Values {
    open: Vec<Open>,
    items: Vec<Word>,
    /// The last one gets its value later.
    entries: Vec<(Sym, Word)>,
}

impl Values {
    fn close_array(&mut self, vm: &mut Vm, start: usize) -> Word {
        let list = vm.heap.list(&self.items[start..]);
        self.items.truncate(start);
        self.open.pop();
        list
    }

    /// The last one of a name counts.
    fn close_object(&mut self, vm: &mut Vm, start: usize) -> Word {
        let entries = &mut self.entries[start..];
        entries.reverse();
        entries.sort_by_key(|entry| entry.0);
        let mut count = 0;
        for i in 0..entries.len() {
            if i == 0 || entries[i].0 != entries[count - 1].0 {
                entries[count] = entries[i];
                count += 1;
            }
        }
        let set = vm.set_from(&entries[..count], 0);
        self.entries.truncate(start);
        self.open.pop();
        set
    }
}

impl Vm {
    /// `builtins.fromJSON`
    pub fn from_json(&mut self, text: &[u8]) -> Word {
        self.json_value(text, true)
    }

    /// The value of any JSON text. Numbers and strings that Nix cannot have are wrong in it.
    pub(crate) fn from_any_json(&mut self, text: &[u8]) -> Word {
        self.json_value(text, false)
    }

    fn json_value(&mut self, text: &[u8], is_for_nix: bool) -> Word {
        let (unescaped, problem) = (Vec::new(), String::new());
        let mut reader = Reader { text, at: 0, start: 0, unescaped, has_escape: false, problem, is_for_nix };
        self.read_json(&mut reader).unwrap_or(ERR)
    }

    fn read_json(&mut self, reader: &mut Reader) -> Result<Word, Failed> {
        let mut values = Values::default();
        let mut token = reader.token();
        let (mut pace, mut start) = (Pace::default(), 0);
        loop {
            let open = values.items.len() + 2 * values.entries.len();
            self.go_at(&mut pace, 20 + 2 * (reader.at - start), open * size_of::<Word>())?;
            start = reader.at;
            let Some(value) = self.start_value(reader, &mut values, &mut token)? else { continue };
            if self.finish_value(reader, &mut values, value, &mut token)? {
                return Ok(values.items[0]);
            }
        }
    }

    /// The value that starts with `token`, or `None` for an array or object that is not empty. Then `token` is the start of
    /// its first value.
    fn start_value(
        &mut self,
        reader: &mut Reader,
        values: &mut Values,
        token: &mut Token,
    ) -> Result<Option<Word>, Failed> {
        Ok(Some(match *token {
            Token::BeginArray => {
                *token = reader.token();
                if *token != Token::EndArray {
                    values.open.push(Open::Array(values.items.len()));
                    return Ok(None);
                }
                EMPTY_LIST
            }
            Token::BeginObject => {
                *token = reader.token();
                if *token != Token::EndObject {
                    values.open.push(Open::Object(values.entries.len()));
                    self.read_key(reader, values, *token)?;
                    *token = reader.token();
                    return Ok(None);
                }
                EMPTY_SET
            }
            Token::Constant(value) => value,
            Token::Text => {
                self.check_json_text(reader)?;
                self.heap.string(reader.string(), 0)
            }
            Token::Int(i) => self.heap.int(i),
            Token::Large(_) if !reader.is_for_nix => self.heap.int(0),
            Token::Large(i) => {
                let msg = Msg::new("unsigned json number ").shown(i).text(" outside of Nix integer range");
                return Err(self.failed(Class::Other, msg));
            }
            Token::Float(f) if !f.is_finite() => {
                let msg = Msg::new("[json.exception.out_of_range.406] number overflow parsing '");
                return Err(self.fail_json(msg.plain(&reader.last_read()).text("'")));
            }
            Token::Float(f) => self.heap.float(f),
            Token::Bad => return Err(self.fail_json(reader.message(*token, "value", ""))),
            _ => return Err(self.fail_json(reader.message(*token, "value", VALUE))),
        }))
    }

    /// Gives a value to the array or object that it is in, and closes those that end here. True at the end of the text: then
    /// the value is the only item. Else `token` is the start of the next value.
    fn finish_value(
        &mut self,
        reader: &mut Reader,
        values: &mut Values,
        mut value: Word,
        token: &mut Token,
    ) -> Result<bool, Failed> {
        loop {
            *token = reader.token();
            match (values.open.last().copied(), *token) {
                (None, Token::End) => {
                    values.items.push(value);
                    return Ok(true);
                }
                (None, _) => return Err(self.fail_json(reader.message(*token, "value", Token::End.name()))),
                (Some(Open::Array(start)), _) => {
                    values.items.push(value);
                    match token {
                        Token::Comma => break,
                        Token::EndArray => value = values.close_array(self, start),
                        _ => return Err(self.fail_json(reader.message(*token, "array", Token::EndArray.name()))),
                    }
                }
                (Some(Open::Object(start)), _) => {
                    values.entries.last_mut().expect("a key").1 = value;
                    match token {
                        Token::Comma => {
                            let key = reader.token();
                            self.read_key(reader, values, key)?;
                            break;
                        }
                        Token::EndObject => {
                            self.ask_names((values.entries.len() - start) as u32)?;
                            value = values.close_object(self, start)
                        }
                        _ => return Err(self.fail_json(reader.message(*token, "object", Token::EndObject.name()))),
                    }
                }
            }
        }
        *token = reader.token();
        Ok(false)
    }

    /// A key and the colon after it.
    fn read_key(&mut self, reader: &mut Reader, values: &mut Values, token: Token) -> Result<(), Failed> {
        if token != Token::Text {
            return Err(self.fail_json(reader.message(token, "object key", Token::Text.name())));
        }
        self.check_json_text(reader)?;
        values.entries.push((self.name_of(reader.string()), NULL));
        match reader.token() {
            Token::Colon => Ok(()),
            token => Err(self.fail_json(reader.message(token, "object separator", Token::Colon.name()))),
        }
    }

    #[cold]
    fn fail_json(&mut self, msg: Msg) -> Failed {
        self.fail(Class::Other, Msg::default().bytes(msg.as_bytes()));
        self.trace("while decoding a JSON string", None);
        Failed
    }

    fn check_json_text(&mut self, reader: &Reader) -> Result<(), Failed> {
        if reader.is_for_nix { self.check_no_nul(reader.string()) } else { Ok(()) }
    }

    /// A string of Nix has no NUL.
    pub(crate) fn check_no_nul(&mut self, text: &[u8]) -> Result<(), Failed> {
        if text.contains(&0) { Err(self.failed(Class::Other, nul_message(text))) } else { Ok(()) }
    }
}

pub(crate) fn nul_message(text: &[u8]) -> Msg {
    let shown = text.split(|&c| c == 0).collect::<Vec<_>>().join("␀".as_bytes());
    Msg::new("input string '")
        .bytes(&shown)
        .text("' cannot be represented as Nix string because it contains null bytes")
}
