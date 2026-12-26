//! A tree as a list of operations.

use super::Error;
use super::parse::{Bytes, Count, Node, parse};

/// `to` is the number of an operation. All of them but `Jump` go on with the next operation.
#[derive(Clone, Copy)]
pub enum Op {
    Byte(u8),
    /// One byte of a set.
    One(u32),
    Any,
    Start,
    End,
    /// Writes the position to a register: the start or the end of a group.
    Save(u32),
    Jump(u32),
    /// Try the next operation, and then `to`.
    Choice(u32),
    /// Try the next operation. Try `to` only if that led to no match.
    Optional(u32),
    /// Try `to`. Try the next operation only if that led to no match.
    Loop(u32),
    /// Jumps if the repeated part that follows was entered two times at this position. The register counts that.
    Limit {
        register: u32,
        to: u32,
    },
    /// As many bytes of a set as possible. Take fewer of them only if that led to no match.
    Run(u32),
    Match,
}

/// A set that is repeated.
pub struct Run {
    pub bytes: Bytes,
    pub least: usize,
    /// What can follow it.
    pub next: First,
}

/// How a match can start.
pub struct First {
    pub bytes: Box<Bytes>,
    pub can_be_empty: bool,
}

impl First {
    fn new() -> First {
        First { bytes: Box::new([false; 256]), can_be_empty: false }
    }
}

pub struct Program {
    pub ops: Vec<Op>,
    pub sets: Vec<Bytes>,
    pub runs: Vec<Run>,
    pub groups: usize,
    /// The registers after those of the groups are for `Limit`.
    pub registers: usize,
    pub first: First,
    /// A match can only be at the start of the text.
    pub only_at_start: bool,
}

pub fn compile(text: &[u8]) -> Result<Program, Error> {
    let (root, groups) = parse(text)?;
    let groups = groups as usize;
    let mut program = Program {
        ops: Vec::new(),
        sets: Vec::new(),
        runs: Vec::new(),
        groups,
        registers: 2 * groups,
        first: First::new(),
        only_at_start: false,
    };
    program.add(&root);
    program.ops.push(Op::Match);
    program.first = program.first(0, true);
    let elsewhere = program.first(0, false);
    program.only_at_start = !elsewhere.can_be_empty && !elsewhere.bytes.contains(&true);
    // The last one first: a walk ends at a run whose `next` is known.
    let mut seen = vec![usize::MAX; program.ops.len()];
    for i in (0..program.ops.len()).rev() {
        if let Op::Run(run) = program.ops[i] {
            program.runs[run as usize].next = program.first_after(i + 1, true, &mut seen, i);
        }
    }
    Ok(program)
}

/// What a set would be if the node were one. A text of Nix has no NUL.
fn as_set(node: &Node) -> Option<Bytes> {
    let mut bytes = [false; 256];
    match node {
        Node::Byte(c) => bytes[*c as usize] = true,
        Node::Any => bytes[1..].fill(true),
        Node::One(set) => bytes = **set,
        _ => return None,
    }
    Some(bytes)
}

/// Only a part that can be empty needs a limit. Any other part leaves its position before it is entered again.
fn can_be_empty(node: &Node) -> bool {
    match node {
        Node::Byte(_) | Node::Any | Node::One(_) => false,
        Node::Start | Node::End => true,
        Node::Group(_, inner) => can_be_empty(inner),
        Node::Sequence(nodes) => nodes.iter().all(can_be_empty),
        Node::Choice(ways) => ways.iter().any(can_be_empty),
        Node::Repeat(_, Count::Any | Count::Optional | Count::AtLeast(0) | Count::Between(0, _)) => true,
        Node::Repeat(inner, _) => can_be_empty(inner),
    }
}

impl Program {
    fn here(&self) -> u32 {
        self.ops.len() as u32
    }

    /// Adds an operation that gets its target later.
    fn jump(&mut self, op: fn(u32) -> Op) -> usize {
        self.ops.push(op(0));
        self.ops.len() - 1
    }

    /// Lets the operation go to the next one that is added.
    fn land(&mut self, at: usize) {
        let here = self.here();
        match &mut self.ops[at] {
            Op::Jump(to) | Op::Choice(to) | Op::Optional(to) | Op::Limit { to, .. } => *to = here,
            _ => unreachable!("an operation without a target"),
        }
    }

    fn add(&mut self, node: &Node) {
        match node {
            Node::Byte(c) => self.ops.push(Op::Byte(*c)),
            Node::Any => self.ops.push(Op::Any),
            Node::One(bytes) => {
                self.ops.push(Op::One(self.sets.len() as u32));
                self.sets.push(**bytes);
            }
            Node::Start => self.ops.push(Op::Start),
            Node::End => self.ops.push(Op::End),
            Node::Group(number, inner) => {
                self.ops.push(Op::Save(2 * number));
                self.add(inner);
                self.ops.push(Op::Save(2 * number + 1));
            }
            Node::Sequence(nodes) => nodes.iter().for_each(|node| self.add(node)),
            Node::Choice(ways) => self.add_choice(ways),
            Node::Repeat(inner, count) => self.add_repeat(inner, *count),
        }
    }

    fn add_choice(&mut self, ways: &[Node]) {
        let (last, others) = ways.split_last().expect("a way");
        let mut ends = Vec::new();
        for way in others {
            let choice = self.jump(Op::Choice);
            self.add(way);
            ends.push(self.jump(Op::Jump));
            self.land(choice);
        }
        self.add(last);
        ends.into_iter().for_each(|end| self.land(end));
    }

    fn add_repeat(&mut self, inner: &Node, count: Count) {
        match count {
            Count::Any => self.add_loop(inner, 0),
            Count::OneOrMore => self.add_loop(inner, 1),
            Count::Optional => self.add_optional(inner, 1),
            Count::AtLeast(least) => {
                (0..least).for_each(|_| self.add(inner));
                self.add_loop(inner, 0);
            }
            Count::Between(least, most) => {
                (0..least).for_each(|_| self.add(inner));
                self.add_optional(inner, most - least);
            }
        }
    }

    fn add_limit(&mut self, inner: &Node) -> Option<usize> {
        can_be_empty(inner).then(|| {
            self.registers += 1;
            self.ops.push(Op::Limit { register: self.registers as u32 - 1, to: 0 });
            self.ops.len() - 1
        })
    }

    /// `(x(x)?)?` and so on, `times` times. Each of them goes to the same end.
    fn add_optional(&mut self, inner: &Node, times: u32) {
        let mut starts = Vec::new();
        for _ in 0..times {
            starts.push(self.jump(Op::Optional));
            starts.extend(self.add_limit(inner));
            self.add(inner);
        }
        starts.into_iter().for_each(|start| self.land(start));
    }

    fn add_loop(&mut self, inner: &Node, least: usize) {
        if let Some(bytes) = as_set(inner) {
            self.ops.push(Op::Run(self.runs.len() as u32));
            self.runs.push(Run { bytes, least, next: First::new() });
            return;
        }
        let skip = (least == 0).then(|| self.jump(Op::Jump));
        let body = self.here();
        self.add(inner);
        if let Some(skip) = skip {
            self.land(skip);
        }
        let limit = self.add_limit(inner);
        self.ops.push(Op::Loop(body));
        if let Some(limit) = limit {
            self.land(limit);
        }
    }

    /// How a match of the operations from `at` on can start. `at_start`: also at the start of the text.
    fn first(&self, at: usize, at_start: bool) -> First {
        self.first_after(at, at_start, &mut vec![usize::MAX; self.ops.len()], self.ops.len())
    }

    /// The runs after `known` have their `next`, for `at_start`. An entry of `seen` with this number is not new.
    fn first_after(&self, at: usize, at_start: bool, seen: &mut [usize], known: usize) -> First {
        let First { mut bytes, mut can_be_empty } = First::new();
        let mut waiting = vec![at];
        while let Some(at) = waiting.pop() {
            if std::mem::replace(&mut seen[at], known) == known {
                continue;
            }
            match self.ops[at] {
                Op::Byte(c) => bytes[c as usize] = true,
                Op::One(set) => add_bytes(&mut bytes, &self.sets[set as usize]),
                Op::Any => bytes[1..].fill(true),
                Op::Run(run) => {
                    let run = &self.runs[run as usize];
                    add_bytes(&mut bytes, &run.bytes);
                    if run.least == 0 && at > known {
                        add_bytes(&mut bytes, &run.next.bytes);
                        can_be_empty |= run.next.can_be_empty;
                    } else if run.least == 0 {
                        waiting.push(at + 1);
                    }
                }
                Op::Start if !at_start => {}
                Op::Start | Op::Save(_) => waiting.push(at + 1),
                Op::End | Op::Match => can_be_empty = true,
                Op::Choice(to) | Op::Optional(to) | Op::Loop(to) | Op::Limit { to, .. } => {
                    waiting.extend([at + 1, to as usize]);
                }
                Op::Jump(to) => waiting.push(to as usize),
            }
        }
        First { bytes, can_be_empty }
    }
}

fn add_bytes(bytes: &mut Bytes, more: &Bytes) {
    bytes.iter_mut().zip(more).for_each(|(is_in, &more)| *is_in |= more);
}
