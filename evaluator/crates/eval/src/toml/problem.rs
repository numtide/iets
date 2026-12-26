//! The error texts of toml11, with the lines of the source.

use super::syntax::byte_name;

const LF: u8 = b'\n';

/// A text and its name in the messages. An escape sequence is a text of its own for toml11.
#[derive(Clone, Copy)]
pub struct Source<'t> {
    pub name: &'static str,
    pub text: &'t [u8],
}

#[derive(Clone)]
struct Line {
    text: Vec<u8>,
    /// Where the place starts in the text.
    offset: usize,
}

/// A part of the source that a message shows.
#[derive(Clone)]
pub struct Place {
    file: &'static str,
    lines: Vec<Line>,
    first_line: usize,
    last_line: usize,
    length: usize,
}

#[derive(Clone)]
pub struct Problem {
    title: String,
    places: Vec<(Place, String)>,
    hint: &'static str,
}

fn find(text: &[u8], from: usize, to: usize) -> usize {
    text[from..to].iter().position(|&c| c == LF).map_or(to, |i| from + i)
}

impl Source<'_> {
    fn line_number(&self, at: usize) -> usize {
        1 + self.text[..at].iter().filter(|&&c| c == LF).count()
    }

    /// The byte at `at`. At the end it is the last byte.
    pub fn place_at(&self, at: usize) -> Place {
        let line = self.line_number(at);
        if at < self.text.len() {
            self.place_with_lines(at, at + 1, line, line)
        } else {
            self.place_with_lines(at - 1, at, self.line_number(at - 1), line)
        }
    }

    pub fn place(&self, first: usize, end: usize) -> Place {
        self.place_with_lines(first, end, self.line_number(first), self.line_number(end))
    }

    fn place_with_lines(&self, first: usize, end: usize, first_line: usize, last_line: usize) -> Place {
        let last = end - 1;
        let lines = if first_line == last_line {
            vec![self.line(first, last)]
        } else {
            let size = self.text.len();
            let search_end = if size - first > 60 { first + 50 } else { size };
            let search_start = if last > 60 { last - 50 } else { 0 };
            let line = self.line(first, find(self.text, first, search_end));
            let mut lines = vec![line];
            if first_line + 1 < last_line {
                lines.push(Line { text: b"...".to_vec(), offset: 0 });
            }
            lines.push(self.line(find(self.text, search_start.min(last), last), last));
            lines
        };
        Place { file: self.name, lines, first_line, last_line, length: end - first }
    }

    /// The line around a part, but not more than 30 bytes on each side.
    fn line(&self, first: usize, end: usize) -> Line {
        let text = self.text;
        let search_start = first.saturating_sub(30);
        let start =
            text[search_start..first].iter().rposition(|&c| c == LF).map_or(search_start, |i| search_start + i + 1);
        let stop = find(text, end, (end + 30).min(text.len()));
        let mut line = Line { text: Vec::new(), offset: first - start };
        if start > 0 && text[start - 1] != LF {
            line.text.extend_from_slice(b"... ");
            line.offset += 4;
        }
        line.text.extend_from_slice(&text[start..stop]);
        if stop < text.len() && text[stop] != LF {
            line.text.extend_from_slice(b" ...");
        }
        line
    }
}

impl Problem {
    pub fn new(title: impl Into<String>, place: Place, text: impl Into<String>) -> Problem {
        Problem { title: title.into(), places: vec![(place, text.into())], hint: "" }
    }

    pub fn and(mut self, place: Place, text: &str) -> Problem {
        self.places.push((place, text.to_string()));
        self
    }

    pub fn hint(mut self, hint: &'static str) -> Problem {
        self.hint = hint;
        self
    }

    pub fn write(&self, out: &mut String) {
        out.push_str("[error] ");
        out.push_str(&self.title);
        out.push('\n');
        let width = self.places.iter().map(|(place, _)| place.last_line.to_string().len()).max().unwrap_or(0);
        let mut page = Page { out, width };
        let mut file = "";
        for (i, (place, text)) in self.places.iter().enumerate() {
            if i > 0 {
                page.gutter(" | ...\n");
                page.gutter(" |\n");
            }
            if place.file != file {
                page.out.push_str(&format!(" --> {}\n", place.file));
                page.gutter(" |\n");
            }
            page.place(place, text);
            file = place.file;
        }
        out.push_str(self.hint);
    }
}

struct Page<'o> {
    out: &'o mut String,
    width: usize,
}

impl Page<'_> {
    fn gutter(&mut self, text: &str) {
        self.out.push_str(&" ".repeat(self.width + 1));
        self.out.push_str(text);
    }

    fn place(&mut self, place: &Place, text: &str) {
        let first = &place.lines[0];
        let rest = first.text.len() - first.offset.min(first.text.len());
        if place.lines.len() == 1 {
            let length = if first.offset < first.text.len() { place.length.min(rest) } else { 1.min(place.length) };
            return self.line(place.first_line, first, first.offset, length, text);
        }
        let last = &place.lines[place.lines.len() - 1];
        let is_short = place.lines.len() == 2;
        self.line(place.first_line, first, first.offset, rest, if is_short { "" } else { "and" });
        if !is_short {
            let middle = &place.lines[1];
            self.line(place.first_line + 1, middle, 0, middle.text.len(), "and");
        }
        self.line(place.last_line, last, 0, last.offset + 1, text);
    }

    fn line(&mut self, number: usize, line: &Line, offset: usize, length: usize, text: &str) {
        self.out.push_str(&format!(" {number:>width$} | ", width = self.width));
        for &c in &line.text {
            if c == b' ' { self.out.push(' ') } else { self.out.push_str(&byte_name(c)) }
        }
        self.out.push('\n');
        self.gutter(" | ");
        self.out.push_str(&format!("{}{}-- {text}\n", " ".repeat(offset), "^".repeat(length)));
    }
}
