//! Escapes in the texts of derivations and of JSON.

use crate::lanes_text::{LANE, append, append_plain, escape};

/// What comes after the backslash in JSON.
const LETTERS: [u8; 256] = {
    let mut letters = WHITE_LETTERS;
    letters[8] = b'b';
    letters[12] = b'f';
    letters
};

/// The same in a derivation, where other control characters have no escape.
const WHITE_LETTERS: [u8; 256] = {
    let mut letters = [0; 256];
    letters[b'"' as usize] = b'"';
    letters[b'\\' as usize] = b'\\';
    letters[b'\n' as usize] = b'n';
    letters[b'\r' as usize] = b'r';
    letters[b'\t' as usize] = b't';
    letters
};

/// Escapes a text of a derivation from `start` to the end, where it is.
pub fn escape_from(text: &mut Vec<u8>, start: usize) {
    escape(text, start, &WHITE_LETTERS, false);
}

pub fn write_escaped(text: &[u8], out: &mut Vec<u8>) {
    let start = out.len();
    append(text, out);
    escape_from(out, start);
}

/// Adds a JSON string. True if all bytes are ASCII.
pub fn write_json_string(text: &[u8], out: &mut Vec<u8>) -> bool {
    if text.len() <= LANE
        && let Some(is_ascii) = append_plain(text, out)
    {
        return is_ascii;
    }
    out.push(b'"');
    let start = out.len();
    append(text, out);
    let is_ascii = escape(out, start, &LETTERS, true);
    out.push(b'"');
    is_ascii
}

pub fn write_integer(number: i64, out: &mut Vec<u8>) {
    let mut digits = [0; 20];
    let mut start = digits.len();
    let mut rest = number.unsigned_abs();
    loop {
        start -= 1;
        digits[start] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    if number < 0 {
        out.push(b'-');
    }
    out.extend_from_slice(&digits[start..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

    #[test]
    fn integers() {
        for number in [0, 7, -7, 10, 1234567890, i64::MAX, i64::MIN] {
            let mut out = Vec::new();
            write_integer(number, &mut out);
            assert_eq!(out, number.to_string().as_bytes());
        }
    }

    #[test]
    fn escapes_in_place() {
        for (text, expected) in [("", ""), ("abc", "abc"), ("a\"b\\\n", "a\\\"b\\\\\\n"), ("\r\t", "\\r\\t")] {
            let mut out = b"\"keep\"".to_vec();
            write_escaped(text.as_bytes(), &mut out);
            assert_eq!(out, ["\"keep\"", expected].concat().as_bytes());
        }
    }

    #[test]
    fn escapes_long_texts() {
        let mut random = Random::new(3);
        for length in 0..200 {
            let text: String =
                (0..length).map(|_| char::from(b"abcdefgh\"\\\n\r\t"[random.below(13) as usize])).collect();
            let mut out = b"keep".to_vec();
            write_escaped(text.as_bytes(), &mut out);
            let expected = text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
            assert_eq!(out, ["keep", &expected.replace('\r', "\\r").replace('\t', "\\t")].concat().as_bytes());
        }
    }

    #[test]
    fn each_byte_alone() {
        for c in 0..=255 {
            let is_white = matches!(c, b'\n' | b'\r' | b'\t');
            let places = |length: usize| [0, length / 2, length - 1].map(|place| (length, place));
            for (length, place) in [1, 2, 3, 7, 8, 12, 16, 17, 31, 32, 33, 45, 64, 65].into_iter().flat_map(places) {
                let mut text: Vec<u8> = (0..length).map(|i| b'A' + i as u8 % 26).collect();
                text[place] = c;
                let with = |escape: &[u8]| [&text[..place], escape, &text[place + 1..]].concat();
                let mut out = Vec::new();
                write_escaped(&text, &mut out);
                let has_escape = is_white || matches!(c, b'"' | b'\\');
                assert_eq!(out, if has_escape { with(&[b'\\', LETTERS[c as usize]]) } else { text.clone() });

                let mut out = Vec::new();
                assert_eq!(write_json_string(&text, &mut out), c < 128);
                assert_eq!(out, [b"\"", &with(&plain(c))[..], b"\""].concat());
            }
        }
    }

    fn plain(c: u8) -> Vec<u8> {
        match c {
            b'"' => b"\\\"".to_vec(),
            b'\\' => b"\\\\".to_vec(),
            b'\n' => b"\\n".to_vec(),
            b'\r' => b"\\r".to_vec(),
            b'\t' => b"\\t".to_vec(),
            8 => b"\\b".to_vec(),
            12 => b"\\f".to_vec(),
            0..b' ' => format!("\\u{c:04x}").into_bytes(),
            _ => vec![c],
        }
    }

    #[test]
    fn json_strings_with_escapes_at_each_place() {
        let mut random = Random::new(1);
        let letters = b"abcdefghijklmnop !#[]\x7f\"\\\n\x01\xc3";
        for _ in 0..5000 {
            let len = random.below(80);
            let rare = random.below(3) == 0;
            let end = if rare { letters.len() } else { 25 };
            let text: Vec<u8> = (0..len).map(|_| letters[random.below(end as u32) as usize]).collect();
            let mut out = Vec::new();
            assert_eq!(write_json_string(&text, &mut out), text.is_ascii());
            let inside: Vec<u8> = text.iter().flat_map(|&c| plain(c)).collect();
            assert_eq!(out, [b"\"", &inside[..], b"\""].concat());
        }
    }
}
