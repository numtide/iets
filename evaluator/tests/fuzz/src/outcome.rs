//! Runs both evaluators, and compares what they say.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

/// What an evaluator said about a program.
#[derive(Clone, PartialEq, Debug)]
pub enum Outcome {
    Value(Vec<u8>),
    Error {
        class: String,
        message: Vec<u8>,
        report: Vec<u8>,
    },
    /// It used too much time or memory.
    Slow,
    Crash,
}

impl Outcome {
    pub fn has_answer(&self) -> bool {
        !matches!(self, Outcome::Slow | Outcome::Crash)
    }
}

#[derive(Clone, Debug)]
pub struct Answer {
    pub outcome: Outcome,
    /// The lines on standard error.
    pub lines: Vec<u8>,
}

/// How two answers are different. The first one is the worst.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Difference {
    Crash,
    Exit,
    Value,
    Class,
    Message,
    Lines,
    Place,
    /// Only whether the text of a list that contains itself starts with a copy of it. The README has the reason.
    Repeated,
    /// Our evaluator printed lines before it found an error that Nix finds in the parser. The README has the reason.
    LateCheck,
    /// One of them gave no answer.
    Unknown,
}

pub struct Programs {
    pub oracle: String,
    pub batch: String,
    /// `helpers` or `all`
    pub mode: String,
    pub group: usize,
    /// The folder for the files of this process.
    pub work: String,
}

const PATIENCE: Duration = Duration::from_secs(20);

impl Programs {
    pub fn answers(&self, programs: &[String]) -> (Vec<Answer>, Vec<Answer>) {
        let file = format!("{}/programs", self.work);
        let mut text = programs.join("\0").into_bytes();
        text.push(0);
        std::fs::write(&file, text).expect("a file");
        let group = self.group.to_string();
        std::thread::scope(|scope| {
            let theirs = scope.spawn(|| {
                let mut command = Command::new(&self.oracle);
                command.args([&file, &group, "5"]).env("GC_INITIAL_HEAP_SIZE", "1M");
                self.collect(command, "oracle", programs.len(), Duration::from_secs(60)).0
            });
            let own = self.own(&file, programs.len());
            (theirs.join().expect("the oracle"), own)
        })
    }

    /// Starts the evaluator again after each crash.
    fn own(&self, file: &str, count: usize) -> Vec<Answer> {
        let mut answers = Vec::new();
        while answers.len() < count {
            let mut command = Command::new(&self.batch);
            command.args([file, &self.group.to_string(), &answers.len().to_string(), &self.mode]);
            let (more, timed_out) = self.collect(command, "batch", count - answers.len(), PATIENCE);
            answers.extend(more);
            if answers.len() < count {
                let outcome = if timed_out { Outcome::Slow } else { Outcome::Crash };
                answers.push(Answer { outcome, lines: Vec::new() });
            }
        }
        answers
    }

    /// Also whether it ended the program because there was no answer for a long time.
    fn collect(&self, mut command: Command, name: &str, count: usize, patience: Duration) -> (Vec<Answer>, bool) {
        let lines_file = format!("{}/{name}.err", self.work);
        let lines = File::create(&lines_file).expect("a file");
        let mut child = command.stdout(Stdio::piped()).stderr(lines).spawn().expect("the evaluator");
        let mut out = BufReader::new(child.stdout.take().expect("a pipe"));
        let (sender, receiver) = channel();
        let reader = std::thread::spawn(move || {
            loop {
                let mut record = Vec::new();
                let read = out.read_until(0, &mut record);
                if read.is_err() || record.pop() != Some(0) || sender.send(record).is_err() {
                    return;
                }
            }
        });
        let mut outcomes = Vec::new();
        let mut timed_out = false;
        while outcomes.len() < count {
            match receiver.recv_timeout(patience) {
                Ok(record) => outcomes.push(read_record(&record)),
                Err(error) => {
                    timed_out = error == RecvTimeoutError::Timeout;
                    let _ = child.kill();
                    break;
                }
            }
        }
        child.wait().expect("the end of the evaluator");
        reader.join().expect("the reader");
        let lines = std::fs::read(&lines_file).expect("the lines");
        let mut lines = lines.split(|&c| c == 0).map(<[u8]>::to_vec);
        let answers = outcomes.into_iter().map(|outcome| Answer { outcome, lines: lines.next().unwrap_or_default() });
        (answers.collect(), timed_out)
    }
}

fn read_record(record: &[u8]) -> Outcome {
    let end = record.iter().position(|&c| c == b'\n').unwrap_or(record.len());
    let head = String::from_utf8_lossy(&record[..end]).into_owned();
    let rest = record.get(end + 1..).unwrap_or_default();
    let words: Vec<&str> = head.split(' ').collect();
    match words[..] {
        ["=", _] => Outcome::Value(rest.to_vec()),
        ["!", _, class, length] => {
            let (message, report) = rest.split_at(length.parse().expect("a length"));
            Outcome::Error {
                class: class.to_string(),
                message: without_colors(message),
                report: without_colors(report),
            }
        }
        ["?", _, "slow"] => Outcome::Slow,
        _ => Outcome::Crash,
    }
}

pub fn compare(theirs: &Answer, own: &Answer) -> Option<Difference> {
    let found = match (&theirs.outcome, &own.outcome) {
        // Nix ends by a signal if it has too little memory.
        (Outcome::Slow | Outcome::Crash, _) => return Some(Difference::Unknown),
        (_, Outcome::Crash | Outcome::Slow) => Difference::Crash,
        (Outcome::Value(a), Outcome::Value(b)) if a == b => Difference::Lines,
        (Outcome::Value(_), Outcome::Value(_)) => Difference::Value,
        (Outcome::Error { class: a, message: x, report: u }, Outcome::Error { class: b, message: y, report: v }) => {
            match (a == b, words(x) == words(y), words(u) == words(v)) {
                (true, true, true) => Difference::Lines,
                (true, true, false) if theirs.lines != own.lines => Difference::Lines,
                (true, true, false) => return Some(Difference::Place),
                (_, false, _) => Difference::Message,
                (false, true, _) => Difference::Class,
            }
        }
        _ => Difference::Exit,
    };
    if found == Difference::Lines && words(&theirs.lines) == words(&own.lines) {
        return None;
    }
    if found == Difference::Lines && is_from_parser(theirs) {
        return Some(Difference::LateCheck);
    }
    let is_text = matches!(found, Difference::Lines | Difference::Message);
    Some(if is_text && plain(theirs) == plain(own) { Difference::Repeated } else { found })
}

/// Whether Nix found the error before it evaluated anything. With names from a `with`, this is a guess.
fn is_from_parser(theirs: &Answer) -> bool {
    matches!(&theirs.outcome, Outcome::Error { class, .. } if class == "Syntax" || class == "Undefined")
        && theirs.lines.is_empty()
}

/// The texts of an answer, with one level less for each list that contains itself.
fn plain(answer: &Answer) -> (String, String) {
    let message = match &answer.outcome {
        Outcome::Error { message, .. } => message,
        _ => &Vec::new(),
    };
    (without_copies(message), without_copies(&answer.lines))
}

/// `[ [ «repeated» 1 ] 1 ]` becomes `[ «repeated» 1 ]`.
fn without_copies(text: &[u8]) -> String {
    const REPEATED: &str = "«repeated»";
    let mut text = words(text).iter().map(|word| String::from_utf8_lossy(word)).collect::<Vec<_>>().join(" ");
    let mut from = 0;
    while let Some(at) = text[from..].find(REPEATED).map(|at| from + at) {
        if let Some(list) = list_around(&text, at) {
            let list = text[list].to_string();
            text = text.replace(&list.replace(REPEATED, &list), &list);
        }
        from = at + REPEATED.len();
        from = (from..=text.len()).find(|&at| text.is_char_boundary(at)).unwrap_or(text.len());
    }
    text
}

/// The innermost list that has the byte `at`.
fn list_around(text: &str, at: usize) -> Option<std::ops::Range<usize>> {
    let mut open = Vec::new();
    for (i, c) in text.bytes().enumerate() {
        match c {
            b'[' => open.push(i),
            b']' => {
                let start = open.pop()?;
                if start < at && at < i {
                    return Some(start..i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Only the program turns tabs into spaces, and the space at the end of a line is not the same.
pub fn words(text: &[u8]) -> Vec<&[u8]> {
    text.split(|c| b" \t\r\n".contains(c)).filter(|word| !word.is_empty()).collect()
}

impl Outcome {
    pub fn show(&self) -> String {
        match self {
            Outcome::Value(text) => format!("= {}", String::from_utf8_lossy(text)),
            Outcome::Error { class, message, .. } => {
                format!("! {class}: {}", String::from_utf8_lossy(message))
            }
            Outcome::Slow => "slow".to_string(),
            Outcome::Crash => "crash".to_string(),
        }
    }
}

pub fn append(path: &str, text: &str) {
    let mut file = OpenOptions::new().create(true).append(true).open(path).expect("a file");
    file.write_all(text.as_bytes()).expect("a write");
}

/// Without the colors that a library of Nix puts into its texts.
fn without_colors(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        if text[at..].starts_with(b"\x1b[") {
            at += text[at..].iter().position(|&c| c == b'm').map_or(text.len(), |end| end + 1);
        } else {
            out.push(text[at]);
            at += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_of_a_list() {
        for (text, expected) in [
            ("a [ [ «repeated» 1 ] 1 ] b", "a [ «repeated» 1 ] b"),
            ("[ 2 [ 2 «repeated» ] ] [ 1 ]", "[ 2 «repeated» ] [ 1 ]"),
            ("{ a = [ [ «repeated» ] ]; b = «repeated»; }", "{ a = [ «repeated» ]; b = «repeated»; }"),
            ("[ [ «repeated» 1 ] 2 ]", "[ [ «repeated» 1 ] 2 ]"),
        ] {
            assert_eq!(without_copies(text.as_bytes()), expected);
        }
    }
}
