//! Version numbers and derivation names, as in N/../libstore/names.cc.

/// The parts between dots and dashes. A part has only digits, or no digits.
pub fn components(version: &[u8]) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut at = 0;
    while at < version.len() {
        if matches!(version[at], b'.' | b'-') {
            at += 1;
            continue;
        }
        let is_digit = version[at].is_ascii_digit();
        let is_same = |&c: &u8| !matches!(c, b'.' | b'-') && c.is_ascii_digit() == is_digit;
        let len = version[at..].iter().position(|c| !is_same(c)).unwrap_or(version.len() - at);
        parts.push(&version[at..at + len]);
        at += len;
    }
    parts
}

/// A number that fits in the `int` of C.
fn number(part: &[u8]) -> Option<i32> {
    std::str::from_utf8(part).ok()?.parse().ok()
}

fn is_less(a: &[u8], b: &[u8]) -> bool {
    match (number(a), number(b)) {
        (Some(a), Some(b)) => a < b,
        (_, Some(_)) if a.is_empty() => true,
        _ if a == b"pre" && b != b"pre" => true,
        _ if b == b"pre" => false,
        (_, Some(_)) => true,
        (Some(_), _) => false,
        _ => a < b,
    }
}

/// -1, 0 or 1.
pub fn compare(a: &[u8], b: &[u8]) -> i64 {
    let (a, b) = (components(a), components(b));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or_default(), b.get(i).copied().unwrap_or_default());
        if is_less(x, y) {
            return -1;
        }
        if is_less(y, x) {
            return 1;
        }
    }
    0
}

/// The name and the version. The version starts after the first dash that no letter follows.
pub fn split_name(text: &[u8]) -> (&[u8], &[u8]) {
    let dash = text.windows(2).position(|pair| pair[0] == b'-' && !pair[1].is_ascii_alphabetic());
    match dash {
        Some(dash) => (&text[..dash], &text[dash + 1..]),
        None => (text, b""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_of_versions() {
        for (a, b, expected) in [
            ("1.0", "2.3", -1),
            ("2.1", "2.3", -1),
            ("2.3", "2.3", 0),
            ("2.5", "2.3", 1),
            ("2.3.1", "2.3", 1),
            ("2.3.1", "2.3a", 1),
            ("2.3pre1", "2.3", -1),
            ("2.3pre3", "2.3pre12", -1),
            ("2.3a", "2.3c", -1),
            ("2.3pre1", "2.3c", -1),
            ("", "a", -1),
        ] {
            assert_eq!(compare(a.as_bytes(), b.as_bytes()), expected, "{a} {b}");
            assert_eq!(compare(b.as_bytes(), a.as_bytes()), -expected, "{b} {a}");
        }
    }

    #[test]
    fn names() {
        assert_eq!(split_name(b"apache-httpd-2.0.48"), (&b"apache-httpd"[..], &b"2.0.48"[..]));
        assert_eq!(split_name(b"a-b-"), (&b"a-b-"[..], &b""[..]));
        assert_eq!(components(b"1.2pre-3"), [&b"1"[..], b"2", b"pre", b"3"]);
    }
}
