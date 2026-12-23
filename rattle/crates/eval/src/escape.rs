//! Escapes in the texts of derivations and of JSON.

use crate::lanes::{append, escape};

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
    out.push(b'"');
    let start = out.len();
    append(text, out);
    let is_ascii = escape(out, start, &LETTERS, true);
    out.push(b'"');
    is_ascii
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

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
            for place in [0, 5, 31, 32, 40] {
                let mut text = vec![b'a'; 45];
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
