//! The text of an expression as a tree. It accepts and rejects what `std::regex` with `extended` does.

use std::ffi::c_char;

use super::Error;

pub type Bytes = [bool; 256];
type Parsed<T> = Result<T, Error>;

pub enum Node {
    Byte(u8),
    Any,
    One(Box<Bytes>),
    Start,
    End,
    Group(u32, Box<Node>),
    Sequence(Vec<Node>),
    Choice(Vec<Node>),
    Repeat(Box<Node>, Count),
}

#[derive(Clone, Copy)]
pub enum Count {
    Any,
    OneOrMore,
    Optional,
    AtLeast(u32),
    Between(u32, u32),
}

/// libstdc++ has at most 100,000 states in one expression. Its own first and last states count, too.
const MOST_STATES: u64 = 99_995;

/// The names of the characters 0 to 127 in `[.name.]`. A letter names itself.
const NAMES: &str = "NUL SOH STX ETX EOT ENQ ACK alert backspace tab newline vertical-tab form-feed \
    carriage-return SO SI DLE DC1 DC2 DC3 DC4 NAK SYN ETB CAN EM SUB ESC IS4 IS3 IS2 IS1 \
    space exclamation-mark quotation-mark number-sign dollar-sign percent-sign ampersand \
    apostrophe left-parenthesis right-parenthesis asterisk plus-sign comma hyphen period \
    slash zero one two three four five six seven eight nine colon semicolon less-than-sign \
    equals-sign greater-than-sign question-mark commercial-at A B C D E F G H I J K L M N \
    O P Q R S T U V W X Y Z left-square-bracket backslash right-square-bracket circumflex \
    underscore grave-accent a b c d e f g h i j k l m n o p q r s t u v w x y z \
    left-curly-bracket vertical-line right-curly-bracket tilde DEL";

/// The tree and the number of groups.
pub fn parse(text: &[u8]) -> Parsed<(Node, u32)> {
    let mut parser = Parser { text, at: 0, groups: 0, depth: 0, states: 0 };
    let root = parser.choice()?;
    if parser.at < text.len() { Err(Error::Invalid) } else { Ok((root, parser.groups)) }
}

struct Parser<'t> {
    text: &'t [u8],
    at: usize,
    groups: u32,
    /// How many groups are open.
    depth: u32,
    /// The states that libstdc++ has made so far.
    states: u64,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn next(&mut self) -> Parsed<u8> {
        let c = self.peek().ok_or(Error::Invalid)?;
        self.at += 1;
        Ok(c)
    }

    /// Takes `c` if it is next.
    fn take(&mut self, c: u8) -> bool {
        let found = self.peek() == Some(c);
        self.at += found as usize;
        found
    }

    fn choice(&mut self) -> Parsed<Node> {
        let mut ways = vec![self.sequence()?];
        while self.take(b'|') {
            self.states += 3;
            self.check_size(MOST_STATES + 1)?;
            ways.push(self.sequence()?);
        }
        Ok(if ways.len() == 1 { ways.remove(0) } else { Node::Choice(ways) })
    }

    fn sequence(&mut self) -> Parsed<Node> {
        let mut nodes = Vec::new();
        while !matches!(self.peek(), None | Some(b'|')) && !(self.peek() == Some(b')') && self.depth > 0) {
            nodes.push(self.repeated()?);
        }
        Ok(if nodes.len() == 1 { nodes.remove(0) } else { Node::Sequence(nodes) })
    }

    /// An atom and its counts.
    fn repeated(&mut self) -> Parsed<Node> {
        let before = self.states;
        let mut node = self.atom()?;
        while let Some(count) = self.count()? {
            if matches!(node, Node::Start | Node::End) {
                return Err(Error::Invalid);
            }
            self.add_states(count, self.states - before);
            if self.states > MOST_STATES {
                // The scanner is one token ahead, and it finds its error first.
                return Err(if self.peek() == Some(b'\\') && self.escaped().is_err() {
                    Error::Invalid
                } else {
                    Error::TooLarge
                });
            }
            node = Node::Repeat(Box::new(node), count);
        }
        // Without a count, one state is still not there.
        self.check_size(MOST_STATES + 1)?;
        Ok(node)
    }

    /// The states for a count of a part that has `size` states.
    fn add_states(&mut self, count: Count, size: u64) {
        let more = match count {
            Count::Any | Count::OneOrMore => 1,
            Count::Optional => 2,
            Count::AtLeast(least) => size.saturating_mul(least as u64 + 1).saturating_add(1),
            Count::Between(least, most) => size.saturating_mul(most as u64).saturating_add((most - least) as u64 + 1),
        };
        self.states = self.states.saturating_add(more);
    }

    fn check_size(&self, most: u64) -> Parsed<()> {
        if self.states > most { Err(Error::TooLarge) } else { Ok(()) }
    }

    fn atom(&mut self) -> Parsed<Node> {
        let c = self.next()?;
        self.states += 1;
        Ok(match c {
            b'(' => self.group()?,
            b')' | b'*' | b'+' | b'?' | b'{' => return Err(Error::Invalid),
            b'^' => Node::Start,
            b'$' => Node::End,
            b'.' => Node::Any,
            b'[' => Node::One(self.bracket()?),
            b'\\' => {
                self.at -= 1;
                Node::Byte(self.escaped()?)
            }
            c => Node::Byte(c),
        })
    }

    /// The first parenthesis is read.
    fn group(&mut self) -> Parsed<Node> {
        let number = self.groups;
        self.groups += 1;
        self.states += 2;
        self.depth += 1;
        let inner = self.choice()?;
        if !self.take(b')') {
            return Err(Error::Invalid);
        }
        self.depth -= 1;
        Ok(Node::Group(number, Box::new(inner)))
    }

    /// A backslash and a special character.
    fn escaped(&mut self) -> Parsed<u8> {
        self.at += 1;
        let c = self.next()?;
        if b"$()*+.?[\\^{|".contains(&c) { Ok(c) } else { Err(Error::Invalid) }
    }

    fn count(&mut self) -> Parsed<Option<Count>> {
        let count = match self.peek() {
            Some(b'*') => Count::Any,
            Some(b'+') => Count::OneOrMore,
            Some(b'?') => Count::Optional,
            Some(b'{') => {
                self.at += 1;
                self.bounds()?
            }
            _ => return Ok(None),
        };
        self.at += 1;
        Ok(Some(count))
    }

    /// `n`, `n,` or `n,m`. It stops at the last brace.
    fn bounds(&mut self) -> Parsed<Count> {
        let least = self.number()?.ok_or(Error::Invalid)?;
        let most = if self.take(b',') { self.number()? } else { Some(least) };
        if self.peek() != Some(b'}') || most.is_some_and(|most| most < least) {
            return Err(Error::Invalid);
        }
        Ok(most.map_or(Count::AtLeast(least), |most| Count::Between(least, most)))
    }

    fn number(&mut self) -> Parsed<Option<u32>> {
        let start = self.at;
        let mut number = 0;
        while let Some(digit @ b'0'..=b'9') = self.peek() {
            number = number * 10 + (digit - b'0') as u64;
            if number > i32::MAX as u64 {
                return Err(Error::Invalid);
            }
            self.at += 1;
        }
        Ok((self.at > start).then_some(number as u32))
    }

    /// The bytes of `[…]`. The first bracket is read.
    fn bracket(&mut self) -> Parsed<Box<Bytes>> {
        let mut bytes = Box::new([false; 256]);
        let negated = self.take(b'^');
        let start = self.at;
        // The character that can start a range.
        let mut last = None;
        loop {
            let c = self.next()?;
            let is_first = self.at - 1 == start;
            match c {
                b']' if !is_first => break,
                b'[' if matches!(self.peek(), Some(b':' | b'=' | b'.')) => last = self.named(&mut bytes)?,
                b'-' if !is_first && self.peek() != Some(b']') => {
                    self.range(last.take().ok_or(Error::Invalid)?, &mut bytes)?;
                }
                _ => {
                    bytes[c as usize] = true;
                    last = Some(c);
                }
            }
        }
        if negated {
            bytes.iter_mut().for_each(|is_in| *is_in = !*is_in);
        }
        Ok(bytes)
    }

    /// The rest of `low-high`. The order is that of `char`, which has a sign on x86-64 and macOS, and no sign on Linux for ARM.
    fn range(&mut self, low: u8, bytes: &mut Bytes) -> Parsed<()> {
        let high = self.next()?;
        if high == b'[' && matches!(self.peek(), Some(b':' | b'=' | b'.')) || low as c_char > high as c_char {
            return Err(Error::Invalid);
        }
        for c in low as c_char..=high as c_char {
            bytes[c as u8 as usize] = true;
        }
        Ok(())
    }

    /// `[:class:]`, `[=letter=]` or `[.name.]`. The first bracket is read. Only the last one can start a range.
    fn named(&mut self, bytes: &mut Bytes) -> Parsed<Option<u8>> {
        let kind = self.next()?;
        let rest = &self.text[self.at..];
        let len = rest.windows(2).position(|pair| pair == [kind, b']']).ok_or(Error::Invalid)?;
        let name = &rest[..len];
        self.at += len + 2;
        if kind == b':' {
            add_class(name, bytes)?;
            return Ok(None);
        }
        let c = NAMES.split(' ').position(|known| known.as_bytes() == name).ok_or(Error::Invalid)? as u8;
        if kind == b'.' {
            bytes[c as usize] = true;
            return Ok(Some(c));
        }
        bytes[c.to_ascii_lowercase() as usize] = true;
        bytes[c.to_ascii_uppercase() as usize] = true;
        Ok(None)
    }
}

fn add_class(name: &[u8], bytes: &mut Bytes) -> Parsed<()> {
    let is_in: fn(&u8) -> bool = match &name.to_ascii_lowercase()[..] {
        b"alnum" => u8::is_ascii_alphanumeric,
        b"alpha" => u8::is_ascii_alphabetic,
        b"blank" => |c| matches!(c, b' ' | b'\t'),
        b"cntrl" => u8::is_ascii_control,
        b"digit" | b"d" => u8::is_ascii_digit,
        b"graph" => u8::is_ascii_graphic,
        b"lower" => u8::is_ascii_lowercase,
        b"print" => |c| c.is_ascii_graphic() || *c == b' ',
        b"punct" => u8::is_ascii_punctuation,
        b"space" | b"s" => |c| matches!(c, b' ' | b'\t'..=b'\r'),
        b"upper" => u8::is_ascii_uppercase,
        b"xdigit" => u8::is_ascii_hexdigit,
        b"w" => |c| c.is_ascii_alphanumeric() || *c == b'_',
        _ => return Err(Error::Invalid),
    };
    for c in 0..=255 {
        bytes[c as usize] |= is_in(&c);
    }
    Ok(())
}
