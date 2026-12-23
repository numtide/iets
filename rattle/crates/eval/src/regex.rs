//! POSIX extended regular expressions.
//!
//! STAND-IN (team E): a matcher that goes back when a way does not match. It takes the first way that works, and not always
//! the longest one, and it can need very long for some expressions.

use std::collections::HashMap;
use std::rc::Rc;

use crate::word::Sym;

/// The fields of `Vm` for this module: each expression is compiled once.
#[derive(Default)]
pub struct Regexes {
    known: HashMap<Sym, Option<Rc<Regex>>>,
}

impl Regexes {
    /// `text` is the text of the symbol. `None` if it is not an expression.
    pub fn get(&mut self, symbol: Sym, text: &[u8]) -> Option<Rc<Regex>> {
        self.known.entry(symbol).or_insert_with(|| Regex::new(text).map(Rc::new)).clone()
    }
}

/// The bytes of a set.
type Bytes = Box<[bool; 256]>;

enum Node {
    Any,
    One(Bytes),
    Sequence(Vec<Node>),
    Choice(Vec<Node>),
    Repeat { node: Box<Node>, least: u32, most: u32 },
    Group { number: usize, node: Box<Node> },
    Start,
    End,
}

/// Start and end of the whole match and of each group.
pub type Groups = Vec<Option<(usize, usize)>>;

pub struct Regex {
    root: Node,
    groups: usize,
}

impl Regex {
    pub fn new(text: &[u8]) -> Option<Regex> {
        let mut parser = Parser { text, at: 0, groups: 0 };
        let root = parser.choice()?;
        (parser.at == text.len()).then_some(Regex { root, groups: parser.groups })
    }

    /// A match of the whole text.
    pub fn match_all(&self, text: &[u8]) -> Option<Groups> {
        let mut groups = vec![None; self.groups + 1];
        let found = self.root.matches(text, 0, &mut groups, &mut |at, _| at == text.len());
        groups[0] = Some((0, text.len()));
        found.then_some(groups)
    }

    /// The first match that starts at `from` or later.
    pub fn find(&self, text: &[u8], from: usize) -> Option<Groups> {
        for start in from..=text.len() {
            let mut groups = vec![None; self.groups + 1];
            let mut end = 0;
            let found = self.root.matches(text, start, &mut groups, &mut |at, _| {
                end = at;
                true
            });
            if found {
                groups[0] = Some((start, end));
                return Some(groups);
            }
        }
        None
    }
}

/// What must match after a node.
type Then<'a> = &'a mut dyn FnMut(usize, &mut Groups) -> bool;

impl Node {
    /// How many bytes one step takes, if it is one byte.
    fn accepts(&self, c: u8) -> Option<bool> {
        match self {
            Node::Any => Some(true),
            Node::One(bytes) => Some(bytes[c as usize]),
            _ => None,
        }
    }

    fn matches(&self, text: &[u8], at: usize, groups: &mut Groups, then: Then) -> bool {
        match self {
            Node::Any | Node::One(_) => {
                text.get(at).is_some_and(|&c| self.accepts(c) == Some(true)) && then(at + 1, groups)
            }
            Node::Start => at == 0 && then(at, groups),
            Node::End => at == text.len() && then(at, groups),
            Node::Sequence(nodes) => sequence(nodes, text, at, groups, then),
            Node::Choice(nodes) => nodes.iter().any(|node| node.matches(text, at, groups, then)),
            Node::Group { number, node } => {
                let old = groups[*number];
                let found = node.matches(text, at, groups, &mut |end, groups| {
                    let old = groups[*number].replace((at, end));
                    let found = then(end, groups);
                    if !found {
                        groups[*number] = old;
                    }
                    found
                });
                if !found {
                    groups[*number] = old;
                }
                found
            }
            Node::Repeat { node, least, most } if node.accepts(0).is_some() => {
                repeat_bytes(node, *least as usize, *most as usize, text, at, groups, then)
            }
            Node::Repeat { node, least, most } => repeat(node, *least, *most, text, at, groups, then),
        }
    }
}

fn sequence(nodes: &[Node], text: &[u8], at: usize, groups: &mut Groups, then: Then) -> bool {
    match nodes {
        [] => then(at, groups),
        [node] => node.matches(text, at, groups, then),
        [node, rest @ ..] => node.matches(text, at, groups, &mut |at, groups| sequence(rest, text, at, groups, then)),
    }
}

/// A repeated node of one byte needs no recursion.
fn repeat_bytes(
    node: &Node,
    least: usize,
    most: usize,
    text: &[u8],
    at: usize,
    groups: &mut Groups,
    then: Then,
) -> bool {
    let run = text[at..].iter().take(most).take_while(|&&c| node.accepts(c) == Some(true)).count();
    (least..=run).rev().any(|count| then(at + count, groups))
}

fn repeat(node: &Node, least: u32, most: u32, text: &[u8], at: usize, groups: &mut Groups, then: Then) -> bool {
    let rest = if most == u32::MAX { most } else { most.saturating_sub(1) };
    let again = most > 0
        && node.matches(text, at, groups, &mut |end, groups| {
            end != at && repeat(node, least.saturating_sub(1), rest, text, end, groups, then)
        });
    again || least == 0 && then(at, groups)
}

struct Parser<'t> {
    text: &'t [u8],
    at: usize,
    groups: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.at += 1;
        Some(c)
    }

    fn choice(&mut self) -> Option<Node> {
        let mut ways = vec![self.sequence()?];
        while self.peek() == Some(b'|') {
            self.at += 1;
            ways.push(self.sequence()?);
        }
        Some(if ways.len() == 1 { ways.remove(0) } else { Node::Choice(ways) })
    }

    fn sequence(&mut self) -> Option<Node> {
        let mut nodes = Vec::new();
        while self.peek().is_some_and(|c| c != b'|' && c != b')') {
            let mut node = self.atom()?;
            while let Some((least, most)) = self.count()? {
                node = Node::Repeat { node: Box::new(node), least, most };
            }
            nodes.push(node);
        }
        Some(if nodes.len() == 1 { nodes.remove(0) } else { Node::Sequence(nodes) })
    }

    /// `*`, `+`, `?` or `{…}`. The outer `None` is an error.
    fn count(&mut self) -> Option<Option<(u32, u32)>> {
        let count = match self.peek() {
            Some(b'*') => (0, u32::MAX),
            Some(b'+') => (1, u32::MAX),
            Some(b'?') => (0, 1),
            Some(b'{') => return self.bounds().map(Some),
            _ => return Some(None),
        };
        self.at += 1;
        Some(Some(count))
    }

    fn bounds(&mut self) -> Option<(u32, u32)> {
        let rest = &self.text[self.at + 1..];
        let len = rest.iter().position(|&c| c == b'}')?;
        let bounds = std::str::from_utf8(&rest[..len]).ok()?;
        self.at += len + 2;
        match bounds.split_once(',') {
            None => bounds.parse().ok().map(|count| (count, count)),
            Some((least, "")) => Some((least.parse().ok()?, u32::MAX)),
            Some((least, most)) => Some((least.parse().ok()?, most.parse().ok()?)),
        }
    }

    fn atom(&mut self) -> Option<Node> {
        Some(match self.next()? {
            b'(' => {
                self.groups += 1;
                let number = self.groups;
                let node = Box::new(self.choice()?);
                if self.next()? != b')' {
                    return None;
                }
                Node::Group { number, node }
            }
            b'.' => Node::Any,
            b'^' => Node::Start,
            b'$' => Node::End,
            b'[' => Node::One(self.bracket()?),
            b'\\' => one(self.next()?),
            c => one(c),
        })
    }

    /// The bytes of `[…]`. The first bracket is read.
    fn bracket(&mut self) -> Option<Bytes> {
        let mut bytes = Box::new([false; 256]);
        let negated = self.peek() == Some(b'^');
        self.at += negated as usize;
        let first = self.at;
        loop {
            let c = self.next()?;
            if c == b']' && self.at - 1 > first {
                break;
            }
            if c == b'[' && self.peek() == Some(b':') {
                self.named_class(&mut bytes)?;
                continue;
            }
            let is_range = self.peek() == Some(b'-') && self.text.get(self.at + 1).is_some_and(|&end| end != b']');
            let end = if is_range { self.text[self.at + 1] } else { c };
            self.at += if is_range { 2 } else { 0 };
            for byte in c..=end {
                bytes[byte as usize] = true;
            }
        }
        if negated {
            bytes.iter_mut().for_each(|is_in| *is_in = !*is_in);
        }
        Some(bytes)
    }

    /// `[:name:]` in a bracket. The bracket of it is read.
    fn named_class(&mut self, bytes: &mut Bytes) -> Option<()> {
        let rest = &self.text[self.at + 1..];
        let len = rest.windows(2).position(|pair| pair == b":]")?;
        let is_in: fn(u8) -> bool = match &rest[..len] {
            b"alnum" => |c| c.is_ascii_alphanumeric(),
            b"alpha" => |c| c.is_ascii_alphabetic(),
            b"blank" => |c| c == b' ' || c == b'\t',
            b"cntrl" => |c| c.is_ascii_control(),
            b"digit" => |c| c.is_ascii_digit(),
            b"graph" => |c| c.is_ascii_graphic(),
            b"lower" => |c| c.is_ascii_lowercase(),
            b"print" => |c| c.is_ascii_graphic() || c == b' ',
            b"punct" => |c| c.is_ascii_punctuation(),
            b"space" => |c| c == b' ' || (9..14).contains(&c),
            b"upper" => |c| c.is_ascii_uppercase(),
            b"xdigit" => |c| c.is_ascii_hexdigit(),
            _ => return None,
        };
        self.at += len + 3;
        for c in 0..=255 {
            bytes[c as usize] |= is_in(c);
        }
        Some(())
    }
}

fn one(c: u8) -> Node {
    let mut bytes = Box::new([false; 256]);
    bytes[c as usize] = true;
    Node::One(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(expression: &str, text: &str) -> Option<Vec<Option<String>>> {
        let found = Regex::new(expression.as_bytes()).unwrap().match_all(text.as_bytes())?;
        Some(found[1..].iter().map(|group| group.map(|(start, end)| text[start..end].to_string())).collect())
    }

    #[test]
    fn matches_a_whole_text() {
        let some = |text: &str| Some(text.to_string());
        assert_eq!(groups("ab", "abc"), None);
        assert_eq!(groups("a(b)(c)?", "ab"), Some(vec![some("b"), None]));
        assert_eq!(groups("[[:space:]]*([^ ]+) *", "  x-1 "), Some(vec![some("x-1")]));
        assert_eq!(groups("(a|ab)(c|bcd)(d*)", "abcd"), Some(vec![some("a"), some("bcd"), some("")]));
        assert_eq!(groups("(x{2,3})+", "xxxxx"), Some(vec![some("xx")]));
        assert_eq!(groups("[]a]+", "]a"), Some(vec![]));
    }

    #[test]
    fn rejects_other_texts() {
        for expression in ["(", "a)", "[a", "a{x}", "[[:no:]]"] {
            assert!(Regex::new(expression.as_bytes()).is_none(), "{expression}");
        }
    }

    #[test]
    fn finds_a_part() {
        let regex = Regex::new(b"b+").unwrap();
        assert_eq!(regex.find(b"abbab", 0).unwrap()[0], Some((1, 3)));
        assert_eq!(regex.find(b"abbab", 3).unwrap()[0], Some((4, 5)));
        assert!(regex.find(b"aaa", 0).is_none());
    }
}
