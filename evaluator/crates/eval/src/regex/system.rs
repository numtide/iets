//! For macOS: the regular expressions of its C++ library, as Nix has them there.

pub use native::cxx::Error;
use native::cxx::Expression;

/// With repetitions, the library can need a long time for a text with more bytes, and it cannot stop.
const SHORT: usize = 1000;
/// The time of one step in ns, about.
const STEP: usize = 50;

pub struct Regex {
    expression: Expression,
    steps: usize,
    has_ways: bool,
}

impl Regex {
    pub fn new(text: &[u8]) -> Result<Regex, Error> {
        let has_ways = text.iter().any(|byte| b"*+?{|".contains(byte));
        Ok(Regex { expression: Expression::new(text)?, steps: text.len(), has_ways })
    }

    pub fn groups(&self) -> usize {
        self.expression.groups
    }

    /// The most time in ns that a run can need, for `ask_time`.
    pub fn time_for(&self, size: usize) -> usize {
        match (self.has_ways, size) {
            (false, _) => STEP * (self.steps + 1).saturating_mul(size),
            (true, ..=SHORT) => 0,
            (true, _) => usize::MAX,
        }
    }
}

/// All matches of the last text.
#[derive(Default)]
pub struct Matcher {
    places: Vec<isize>,
    /// Where the current match starts in `places`.
    at: usize,
    failure: Option<Error>,
    pub start: usize,
}

impl Matcher {
    /// The library can give up in the middle of a match.
    pub fn failure(&self) -> Option<Error> {
        self.failure
    }

    pub fn end(&self) -> usize {
        self.places[self.at + 1] as usize
    }

    pub fn group(&self, number: usize) -> Option<(usize, usize)> {
        let place = self.at + 2 + 2 * number;
        let (start, end) = (self.places[place], self.places[place + 1]);
        (start >= 0).then_some((start as usize, end as usize))
    }

    pub fn match_all(&mut self, regex: &Regex, text: &[u8]) -> bool {
        self.run(regex, text, true)
    }

    /// See `Matcher::find` in `run.rs`. A run finds all matches, so only the first call for a text looks at it.
    pub fn find(&mut self, regex: &Regex, text: &[u8], from: usize, was_empty: bool) -> bool {
        if from == 0 && !was_empty {
            return self.run(regex, text, false);
        }
        self.go_to(self.at + 2 * (1 + regex.groups()))
    }

    fn run(&mut self, regex: &Regex, text: &[u8], is_whole: bool) -> bool {
        self.failure = regex.expression.run(text, is_whole, &mut self.places).err();
        self.go_to(0)
    }

    fn go_to(&mut self, at: usize) -> bool {
        self.at = at;
        let start = self.places.get(at);
        self.start = start.map_or(0, |&start| start as usize);
        start.is_some()
    }
}
