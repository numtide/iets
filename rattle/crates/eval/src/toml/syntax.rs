//! The grammar of toml11 4.4.0 for TOML 1.0.0, in its order: the first alternative that matches is the one that counts.
//! The names of the parts are the text of its messages.

use self::Scan::*;

pub enum Scan {
    Byte(u8),
    OneOf(&'static str),
    Range(u8, u8),
    /// One of the bytes with `true`. It has no name, so it must be in `Named`.
    Class(&'static [bool; 256]),
    /// One or more of these bytes. It has no name, too.
    Word(&'static [bool; 256]),
    /// Any number of these bytes and of the part, for long texts.
    Mixed(&'static [bool; 256], &'static Scan),
    Text(&'static str),
    NotAscii,
    All(&'static [Scan]),
    Either(&'static [Scan]),
    Times(usize, &'static Scan),
    AtLeast(usize, &'static Scan),
    Maybe(&'static Scan),
    Named(&'static str, &'static Scan),
}

const fn class(ranges: &[(u8, u8)]) -> [bool; 256] {
    let mut class = [false; 256];
    let mut i = 0;
    while i < ranges.len() {
        let mut c = ranges[i].0 as usize;
        while c <= ranges[i].1 as usize {
            class[c] = true;
            c += 1;
        }
        i += 1;
    }
    class
}

static BASIC_BYTES: [bool; 256] = class(&[(b'\t', b'\t'), (b' ', b'!'), (b'#', b'['), (b']', b'~')]);
static LITERAL_BYTES: [bool; 256] = class(&[(b'\t', b'\t'), (b' ', b'&'), (b'(', b'~')]);
static COMMENT_BYTES: [bool; 256] = class(&[(b'\t', b'\t'), (b' ', b'~')]);
static KEY_BYTES: [bool; 256] = class(&[(b'a', b'z'), (b'A', b'Z'), (b'0', b'9'), (b'-', b'-'), (b'_', b'_')]);
static HEX_BYTES: [bool; 256] = class(&[(b'a', b'f'), (b'A', b'F'), (b'0', b'9')]);
static DIGIT_BYTES: [bool; 256] = class(&[(b'0', b'9')]);

const DIGIT: Scan = Named("digit [0-9]", &Class(&DIGIT_BYTES));
const HEX_DIGIT: Scan = Named("hex [0-9a-fA-F]", &Class(&HEX_BYTES));
const SIGN: Scan = Maybe(&OneOf("+-"));

pub const SPACE: Scan = AtLeast(0, &OneOf(" \t"));
pub const NEWLINE: Scan = Either(&[Byte(b'\n'), Text("\r\n")]);
pub const EMPTY_LINE: Scan = All(&[SPACE, NEWLINE]);
pub const COMMENT: Scan = All(&[Byte(b'#'), Mixed(&COMMENT_BYTES, &NotAscii)]);
pub const COMMENT_LINE: Scan = All(&[COMMENT, NEWLINE]);

pub const BOOLEAN: Scan = Either(&[Text("true"), Text("false")]);

pub const DECIMAL: Scan =
    All(&[SIGN, Either(&[All(&[Range(b'1', b'9'), AtLeast(1, &Either(&[DIGIT, All(&[Byte(b'_'), DIGIT])]))]), DIGIT])]);
const HEX_DIGITS: Scan = AtLeast(0, &Either(&[HEX_DIGIT, All(&[Byte(b'_'), HEX_DIGIT])]));
pub const HEX: Scan = All(&[Text("0x"), HEX_DIGIT, HEX_DIGITS]);
const OCTAL_DIGIT: Scan = Range(b'0', b'7');
const OCTAL_DIGITS: Scan = AtLeast(0, &Either(&[OCTAL_DIGIT, All(&[Byte(b'_'), OCTAL_DIGIT])]));
pub const OCTAL: Scan = All(&[Text("0o"), OCTAL_DIGIT, OCTAL_DIGITS]);
const BINARY_DIGIT: Scan = OneOf("01");
const BINARY_DIGITS: Scan = AtLeast(0, &Either(&[BINARY_DIGIT, All(&[Byte(b'_'), BINARY_DIGIT])]));
pub const BINARY: Scan = All(&[Text("0b"), BINARY_DIGIT, BINARY_DIGITS]);
pub const INTEGER: Scan = Either(&[HEX, OCTAL, BINARY, DECIMAL]);

const DIGITS: Scan = All(&[DIGIT, AtLeast(0, &Either(&[DIGIT, All(&[Byte(b'_'), DIGIT])]))]);
const FRACTION: Scan = All(&[Byte(b'.'), DIGITS]);
const EXPONENT: Scan = All(&[OneOf("eE"), SIGN, DIGITS]);
pub const FLOAT: Scan = Either(&[
    All(&[DECIMAL, Either(&[EXPONENT, All(&[FRACTION, Maybe(&EXPONENT)])])]),
    All(&[SIGN, Either(&[Text("inf"), Text("nan")])]),
]);

const TWO_DIGITS: Scan = Times(2, &DIGIT);
pub const DATE: Scan = All(&[Times(4, &DIGIT), Byte(b'-'), TWO_DIGITS, Byte(b'-'), TWO_DIGITS]);
pub const TIME: Scan =
    All(&[TWO_DIGITS, Byte(b':'), TWO_DIGITS, Byte(b':'), TWO_DIGITS, Maybe(&All(&[Byte(b'.'), AtLeast(1, &DIGIT)]))]);
pub const OFFSET: Scan = Either(&[OneOf("zZ"), All(&[OneOf("+-"), TWO_DIGITS, Byte(b':'), TWO_DIGITS])]);
pub const TIME_START: Scan = OneOf("Tt ");
pub const DATE_TIME: Scan = All(&[DATE, TIME_START, TIME]);
pub const DATE_TIME_OFFSET: Scan = All(&[DATE_TIME, OFFSET]);

const ESCAPE: Scan = All(&[
    Byte(b'\\'),
    Either(&[OneOf("\"\\bfnrt"), All(&[Byte(b'u'), Times(4, &HEX_DIGIT)]), All(&[Byte(b'U'), Times(8, &HEX_DIGIT)])]),
]);
pub const BASIC_STRING: Scan = All(&[Byte(b'"'), Mixed(&BASIC_BYTES, &Either(&[NotAscii, ESCAPE])), Byte(b'"')]);
pub const ESCAPED_NEWLINE: Scan = All(&[Byte(b'\\'), SPACE, NEWLINE, AtLeast(0, &Either(&[OneOf(" \t"), NEWLINE]))]);
const BASIC_LINE_PARTS: Scan = Either(&[NotAscii, ESCAPE, NEWLINE, ESCAPED_NEWLINE]);
const BASIC_LINES: Scan = Mixed(&BASIC_BYTES, &BASIC_LINE_PARTS);
const BASIC_LINE_PART: Scan = Either(&[Class(&BASIC_BYTES), BASIC_LINE_PARTS]);
const BASIC_QUOTES: Scan = Either(&[Text("\"\""), Byte(b'"')]);
pub const LONG_BASIC_STRING: Scan = All(&[
    Text("\"\"\""),
    Maybe(&NEWLINE),
    BASIC_LINES,
    AtLeast(0, &All(&[BASIC_QUOTES, BASIC_LINE_PART, BASIC_LINES])),
    Text("\"\"\""),
    Maybe(&BASIC_QUOTES),
]);

pub const LITERAL_STRING: Scan = All(&[Byte(b'\''), Mixed(&LITERAL_BYTES, &NotAscii), Byte(b'\'')]);
const LITERAL_LINE_PARTS: Scan = Either(&[NotAscii, NEWLINE]);
const LITERAL_LINES: Scan = Mixed(&LITERAL_BYTES, &LITERAL_LINE_PARTS);
const LITERAL_LINE_PART: Scan = Either(&[Class(&LITERAL_BYTES), LITERAL_LINE_PARTS]);
const LITERAL_QUOTES: Scan = Either(&[Text("''"), Byte(b'\'')]);
pub const LONG_LITERAL_STRING: Scan = All(&[
    Text("'''"),
    Maybe(&NEWLINE),
    LITERAL_LINES,
    AtLeast(0, &All(&[LITERAL_QUOTES, LITERAL_LINE_PART, LITERAL_LINES])),
    Text("'''"),
    Maybe(&LITERAL_QUOTES),
]);

pub const BARE_KEY: Scan = Named("alpha [a-zA-Z], digit [0-9], -, or _", &Word(&KEY_BYTES));
const SIMPLE_KEY: Scan = Either(&[BARE_KEY, BASIC_STRING, LITERAL_STRING]);
pub const DOT: Scan = All(&[SPACE, Byte(b'.'), SPACE]);
const KEY: Scan =
    Named("basic key([a-zA-Z0-9_-]) or quoted key(\" or ')", &All(&[SIMPLE_KEY, AtLeast(0, &All(&[DOT, SIMPLE_KEY]))]));
pub const EQUALS: Scan = All(&[SPACE, Byte(b'='), SPACE]);
pub const TABLE: Scan = All(&[Byte(b'['), SPACE, KEY, SPACE, Byte(b']')]);
pub const TABLE_START: Scan = All(&[SPACE, Byte(b'[')]);
pub const TABLE_ITEM: Scan = All(&[Text("[["), SPACE, KEY, SPACE, Text("]]")]);

impl Scan {
    /// Moves `at` behind the match. Without a match, `at` stays.
    pub fn scan(&self, text: &[u8], at: &mut usize) -> bool {
        let start = *at;
        let is_match = match self {
            Byte(c) => skip_byte(text, at, |b| b == *c),
            OneOf(set) => skip_byte(text, at, |b| set.as_bytes().contains(&b)),
            Range(from, to) => skip_byte(text, at, |b| (*from..=*to).contains(&b)),
            Class(class) => skip_byte(text, at, |b| class[b as usize]),
            Word(class) => {
                *at += count_bytes(&text[start..], class);
                *at > start
            }
            Mixed(class, part) => loop {
                *at += count_bytes(&text[*at..], class);
                if !part.scan(text, at) {
                    return true;
                }
            },
            Text(word) => {
                let is_match = text[start..].starts_with(word.as_bytes());
                *at += if is_match { word.len() } else { 0 };
                is_match
            }
            NotAscii => {
                let len = character_len(&text[start..]);
                *at += len;
                len > 0
            }
            All(parts) => parts.iter().all(|part| part.scan(text, at)),
            Either(parts) => parts.iter().any(|part| part.scan(text, at)),
            Times(count, part) => (0..*count).all(|_| part.scan(text, at)),
            AtLeast(count, part) => {
                let is_match = (0..*count).all(|_| part.scan(text, at));
                while is_match && *at < text.len() && part.scan(text, at) {}
                is_match
            }
            Maybe(part) => {
                part.scan(text, at);
                true
            }
            Named(_, part) => part.scan(text, at),
        };
        if !is_match {
            *at = start;
        }
        is_match
    }

    /// What the text should have where it stops to match. Moves `at` to that place. Only for a scan that fails.
    pub fn expected(&self, text: &[u8], at: &mut usize) -> String {
        match self {
            Byte(c) => byte_name(*c),
            OneOf(set) => alternatives(set.bytes().map(byte_name).collect()),
            Range(from, to) => format!("from `{}` to `{}`", byte_name(*from), byte_name(*to)),
            Text(word) => word.to_string(),
            NotAscii => "non-ascii utf-8 bytes".to_string(),
            All(parts) => {
                let wrong = parts.iter().find(|part| !part.scan(text, at));
                wrong.map_or(String::new(), |part| part.expected(text, at))
            }
            Either(parts) => alternatives(parts.iter().map(|part| part.expected(text, at)).collect()),
            Times(count, part) | AtLeast(count, part) => {
                let is_wrong = (0..*count).any(|_| !part.scan(text, at));
                if is_wrong { part.expected(text, at) } else { String::new() }
            }
            Class(_) | Word(_) | Mixed(..) | Maybe(_) => String::new(),
            Named(name, _) => name.to_string(),
        }
    }
}

fn count_bytes(text: &[u8], class: &[bool; 256]) -> usize {
    text.iter().position(|&c| !class[c as usize]).unwrap_or(text.len())
}

fn skip_byte(text: &[u8], at: &mut usize, is_match: impl Fn(u8) -> bool) -> bool {
    let is_match = text.get(*at).is_some_and(|&c| is_match(c));
    *at += is_match as usize;
    is_match
}

/// The length of the UTF-8 character at the start, or 0 if it is ASCII or wrong.
fn character_len(text: &[u8]) -> usize {
    let (len, second) = match text.first() {
        Some(0xC2..=0xDF) => (2, 0x80..=0xBF),
        Some(0xE0) => (3, 0xA0..=0xBF),
        Some(0xED) => (3, 0x80..=0x9F),
        Some(0xE1..=0xEF) => (3, 0x80..=0xBF),
        Some(0xF0) => (4, 0x90..=0xBF),
        Some(0xF1..=0xF3) => (4, 0x80..=0xBF),
        Some(0xF4) => (4, 0x80..=0x8F),
        _ => return 0,
    };
    let is_right = text.len() >= len && second.contains(&text[1]) && text[2..len].iter().all(|c| c & 0xC0 == 0x80);
    if is_right { len } else { 0 }
}

fn alternatives(mut names: Vec<String>) -> String {
    let last = names.pop().unwrap_or_default();
    match names.len() {
        0 => last,
        1 => format!("{} or {last}", names[0]),
        _ => format!("{}, or {last}", names.join(", ")),
    }
}

pub fn byte_name(c: u8) -> String {
    let name = match c {
        0x21..=0x7E => return (c as char).to_string(),
        0 => "(NUL)",
        b' ' => "(SPACE)",
        b'\n' => "(LINE FEED)",
        b'\r' => "(CARRIAGE RETURN)",
        b'\t' => "(TAB)",
        0x0B => "(VERTICAL TAB)",
        0x0C => "(FORM FEED)",
        0x1B => "(ESCAPE)",
        _ => "",
    };
    format!("0x{c:02x}{name}")
}
