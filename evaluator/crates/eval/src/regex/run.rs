//! Runs a program on a text.
//!
//! The order in which Nix tries the ways decides the result, because it differs from the longest match of POSIX:
//! - `find` goes on after a match, and keeps the longest one. Of two with the same length, the first one counts.
//! - A repeated part with fewer rounds is tried only if more rounds led to no match at all, not even to a shorter one.
//! - `match_all` takes the first way that reaches the end of the text.
//! - A repeated part starts at most two times at the same position. The groups of an earlier round stay.

use std::collections::HashMap;

use super::Regex;
use super::program::{First, Op, Program};
use crate::ahead::{self, Pace};

const UNSET: usize = usize::MAX;

/// After this many steps, the matcher remembers which states it has finished, so that no expression needs very long.
const STEPS_WITHOUT_MEMORY: u32 = 1 << 18;
const STEPS_WITHOUT_QUESTION: u32 = 1 << 12;

/// The way that is tried when the current one ends.
enum Way {
    /// Go on at `op`.
    Other { op: u32, at: usize },
    /// The same, if there was no match since.
    Fewer { op: u32, at: usize, matches: u32 },
    /// The same, for each position from `low` to `high`.
    ShorterRun { run: u32, op: u32, low: usize, high: usize, matches: u32 },
    /// Give a register its old value.
    Restore { register: u32, old: usize },
    /// All ways from this state are done.
    Finished { state: State, matches: u32 },
}

/// The operation, the position, and two bits for each `Limit`: how often its part started here.
type State = (u32, usize, u128);

/// The memory for a match. It is used again for the next one.
#[derive(Default)]
pub struct Matcher {
    registers: Vec<usize>,
    ways: Vec<Way>,
    /// Matches so far.
    matches: u32,
    /// Of each finished state: whether it led to a match.
    finished: HashMap<State, bool>,
    /// The end of the best match and its registers.
    end: usize,
    best: Vec<usize>,
    pub start: usize,
    /// The steps of the last `run`.
    steps: u32,
    pace: Pace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    All,
    Longest { not_empty: bool },
}

impl Matcher {
    pub fn end(&self) -> usize {
        self.end
    }

    /// The start and the end of a group in the last match.
    pub fn group(&self, number: usize) -> Option<(usize, usize)> {
        let (start, end) = (self.best[2 * number], self.best[2 * number + 1]);
        (end != UNSET).then_some((start, end))
    }

    pub fn match_all(&mut self, regex: &Regex, text: &[u8]) -> bool {
        self.run(&regex.program, text, 0, Mode::All)
    }

    /// The first match from `from` on. After an empty match, Nix looks for a longer one at the same place, so `from` is its
    /// end and `was_empty` is true.
    pub fn find(&mut self, regex: &Regex, text: &[u8], from: usize, was_empty: bool) -> bool {
        let program = &regex.program;
        if was_empty && self.run(program, text, from, Mode::Longest { not_empty: true }) {
            return true;
        }
        let from = from + was_empty as usize;
        let last = if program.only_at_start { 0 } else { text.len() };
        for start in from..=last {
            if self.run(program, text, start, Mode::Longest { not_empty: false }) {
                return true;
            }
            if !self.pace.goes_on(4 * (1 + self.steps as usize)) {
                return false;
            }
        }
        false
    }

    /// Whether something that starts like `first` can be at a position.
    fn is_possible(first: &First, text: &[u8], at: usize, mode: Mode) -> bool {
        match text.get(at) {
            Some(&c) => first.bytes[c as usize] || first.can_be_empty && mode != Mode::All,
            None => first.can_be_empty,
        }
    }

    fn run(&mut self, program: &Program, text: &[u8], start: usize, mode: Mode) -> bool {
        self.steps = 0;
        if !Matcher::is_possible(&program.first, text, start, mode) {
            return false;
        }
        self.registers.clear();
        self.registers.resize(program.registers, UNSET);
        self.ways.clear();
        self.finished.clear();
        self.matches = 0;
        self.start = start;
        self.steps = self.follow(program, text, mode);
        self.matches > 0
    }

    /// Returns the number of steps.
    fn follow(&mut self, program: &Program, text: &[u8], mode: Mode) -> u32 {
        let (mut op, mut at) = (0, self.start);
        let mut steps = 0;
        let mut next_question = STEPS_WITHOUT_MEMORY / 4;
        loop {
            steps += 1;
            if steps > next_question {
                next_question = steps + STEPS_WITHOUT_QUESTION;
                if self.has_to_end() {
                    self.matches = 0;
                    return steps;
                }
            }
            if steps > STEPS_WITHOUT_MEMORY && is_fork(program.ops[op as usize]) && self.is_finished(program, op, at) {
                match self.next_way(program, text, mode) {
                    Some(next) => (op, at) = next,
                    None => return steps,
                }
                continue;
            }
            let goes_on = match program.ops[op as usize] {
                Op::Byte(c) => take(text.get(at) == Some(&c), &mut at),
                Op::One(set) => take(text.get(at).is_some_and(|&c| program.sets[set as usize][c as usize]), &mut at),
                Op::Any => take(at < text.len(), &mut at),
                Op::Start => at == 0,
                Op::End => at == text.len(),
                Op::Save(register) => self.save(register, at),
                Op::Limit { register, to } => {
                    let known = self.registers[register as usize];
                    if known == at << 1 | 1 {
                        op = to;
                        continue;
                    }
                    self.save(register, at << 1 | (known == at << 1) as usize)
                }
                Op::Jump(to) => {
                    op = to;
                    continue;
                }
                Op::Choice(to) => {
                    self.ways.push(Way::Other { op: to, at });
                    true
                }
                Op::Optional(to) => {
                    self.ways.push(Way::Fewer { op: to, at, matches: self.matches });
                    true
                }
                Op::Loop(body) => {
                    self.ways.push(Way::Fewer { op: op + 1, at, matches: self.matches });
                    op = body;
                    continue;
                }
                Op::Run(run) => {
                    let part = &program.runs[run as usize];
                    let len = text[at..].iter().take_while(|&&c| part.bytes[c as usize]).count();
                    steps += (len / 32) as u32;
                    let low = at + part.least;
                    if at + len < low {
                        false
                    } else {
                        self.ways.push(Way::ShorterRun { run, op: op + 1, low, high: at + len, matches: self.matches });
                        // The way on top starts with the longest run.
                        false
                    }
                }
                Op::Match if self.accept(text, at, mode) => return steps,
                Op::Match => false,
            };
            if goes_on {
                op += 1;
                continue;
            }
            match self.next_way(program, text, mode) {
                Some(next) => (op, at) = next,
                None => return steps,
            }
        }
    }

    /// See `ahead.rs`.
    #[cold]
    fn has_to_end(&self) -> bool {
        let bytes = self.ways.len() * size_of::<Way>() + self.finished.len() * size_of::<(State, bool)>();
        !ahead::may_make(bytes) || ahead::must_end()
    }

    fn save(&mut self, register: u32, value: usize) -> bool {
        let old = std::mem::replace(&mut self.registers[register as usize], value);
        self.ways.push(Way::Restore { register, old });
        true
    }

    /// A way has reached the end of the program. True if no other way can be better.
    fn accept(&mut self, text: &[u8], at: usize, mode: Mode) -> bool {
        let is_match = match mode {
            Mode::All => at == text.len(),
            Mode::Longest { not_empty } => !(not_empty && at == self.start),
        };
        if !is_match {
            return false;
        }
        if self.matches == 0 || at > self.end {
            self.end = at;
            self.best.clone_from(&self.registers);
        }
        self.matches += 1;
        at == text.len()
    }

    /// Where the next way starts.
    fn next_way(&mut self, program: &Program, text: &[u8], mode: Mode) -> Option<(u32, usize)> {
        loop {
            match self.ways.pop()? {
                Way::Restore { register, old } => self.registers[register as usize] = old,
                Way::Other { op, at } => return Some((op, at)),
                Way::Fewer { op, at, matches } if matches == self.matches => return Some((op, at)),
                Way::ShorterRun { run, op, low, high, matches } if matches == self.matches => {
                    let next = &program.runs[run as usize].next;
                    let is_possible = |&at: &usize| Matcher::is_possible(next, text, at, mode);
                    let Some(at) = (low..=high).rev().find(is_possible) else { continue };
                    if at > low {
                        self.ways.push(Way::ShorterRun { run, op, low, high: at - 1, matches });
                    }
                    return Some((op, at));
                }
                Way::Fewer { .. } | Way::ShorterRun { .. } => {}
                Way::Finished { state, matches } => {
                    self.finished.insert(state, matches != self.matches);
                }
            }
        }
    }

    /// Whether all ways from this state are known. Another match would not be longer than the one from the first time.
    #[cold]
    fn is_finished(&mut self, program: &Program, op: u32, at: usize) -> bool {
        let limits = &self.registers[2 * program.groups..];
        if limits.len() > 64 {
            return false;
        }
        let started = |&known: &usize| if known >> 1 == at { 1 + (known & 1) as u128 } else { 0 };
        let state = (op, at, limits.iter().fold(0, |all, known| all << 2 | started(known)));
        if let Some(&led_to_match) = self.finished.get(&state) {
            self.matches += led_to_match as u32;
            return true;
        }
        self.ways.push(Way::Finished { state, matches: self.matches });
        false
    }
}

fn is_fork(op: Op) -> bool {
    matches!(op, Op::Choice(_) | Op::Optional(_) | Op::Loop(_) | Op::Run(_))
}

fn take(found: bool, at: &mut usize) -> bool {
    *at += found as usize;
    found
}
