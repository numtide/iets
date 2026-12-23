//! Lines on stderr, as the logger of Nix writes them.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

const ESCAPE: u8 = 0x1b;

static IS_MUTED: AtomicBool = AtomicBool::new(false);

/// Drops the lines of `run`. This is for something that Nix does not evaluate at this time.
pub(crate) fn quietly<T>(run: impl FnOnce() -> T) -> T {
    let was_muted = IS_MUTED.swap(true, Relaxed);
    let result = run();
    IS_MUTED.store(was_muted, Relaxed);
    result
}

/// Writes `text` and the end of the line. Nobody can use an error of this write.
pub fn log(text: &[u8]) {
    if IS_MUTED.load(Relaxed) {
        return;
    }
    let mut line = filtered(text);
    line.push(b'\n');
    let _ = std::io::stderr().write_all(&line);
}

/// A warning with the text of an expression. The lines after the first one start below its text.
pub fn warn(text: &[u8]) {
    let prefix = b"evaluation warning: ";
    let shown = without_space_at_end(text);
    if text.starts_with(b"\n") {
        return log(&[&prefix[..prefix.len() - 1], shown].concat());
    }
    let mut out = Vec::new();
    for (i, line) in shown.split(|&c| c == b'\n').enumerate().filter(|_| !shown.is_empty()) {
        let start = if i == 0 { &prefix[..] } else { &[b' '; 20] };
        out.extend_from_slice(if i == 0 { b"" } else { b"\n" });
        out.extend_from_slice(without_space_at_end(&[start, line].concat()));
    }
    log(&out);
}

fn without_space_at_end(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|c| !b" \t\n\r".contains(c)).map_or(0, |last| last + 1);
    &text[..end]
}

/// Without escape sequences, and with spaces for tabs. The columns count from the start of the text, not of the line, and a wide
/// character counts as one column, which is not so for Nix.
fn filtered(text: &[u8]) -> Vec<u8> {
    let (mut out, mut column, mut at) = (Vec::with_capacity(text.len() + 1), 0, 0);
    while let Some(&c) = text.get(at) {
        match c {
            ESCAPE => {
                at += escape_len(&text[at..]);
                continue;
            }
            b'\t' => {
                let spaces = 8 - column % 8;
                out.resize(out.len() + spaces, b' ');
                column += spaces;
            }
            b'\r' | 7 => {}
            _ => {
                out.push(c);
                let is_inside = c & 0xc0 == 0x80;
                column += !(c.is_ascii_control() || is_inside) as usize;
            }
        }
        at += 1;
    }
    out
}

/// `text` starts with an escape character.
fn escape_len(text: &[u8]) -> usize {
    let count = |from: usize, is_part: fn(&u8) -> bool| text[from..].iter().take_while(|c| is_part(c)).count();
    let one = |at: usize, is_part: fn(&u8) -> bool| text.get(at).is_some_and(is_part) as usize;
    match text.get(1) {
        Some(b'[') => {
            let mut end = 2 + count(2, |c| (0x30..=0x3f).contains(c));
            end += count(end, |c| (0x20..=0x2f).contains(c));
            end + one(end, |c| (0x40..=0x7e).contains(c))
        }
        Some(b']') => {
            let end = 2 + count(2, |&c| c != ESCAPE && c != 7);
            match text.get(end) {
                None => end,
                Some(&ESCAPE) => end + 1 + one(end + 1, |&c| c == b'\\'),
                Some(_) => end + 1,
            }
        }
        _ => 1 + one(1, |c| (0x40..=0x5f).contains(c)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter() {
        for (text, expected) in [
            ("a\tb\n\tc", "a       b\n       c"),
            ("\t\t", "                "),
            ("é\tb", "é       b"),
            ("a\x1b[1;2mb\x1b[0", "ab"),
            ("a\x1b]8;;x\x1b\\b\x1b]8;;\x07c", "abc"),
            ("a\x1bMb\x1b", "ab"),
            ("a\r\n\x07", "a\n"),
        ] {
            assert_eq!(String::from_utf8_lossy(&filtered(text.as_bytes())), expected, "{text:?}");
        }
    }
}
