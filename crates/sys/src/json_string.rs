//! JSON Unicode escapes shared by fromJSON and the derivation reader.

use crate::bytescan::Escapes;

fn hex4(input: &[u8], cursor: &mut usize) -> Result<u32, &'static str> {
    let mut value = 0;
    for _ in 0..4 {
        let digit = input
            .get(*cursor)
            .and_then(|&c| char::from(c).to_digit(16))
            .ok_or("'\\u' must be followed by 4 hex digits")?;
        value = 16 * value + digit;
        *cursor += 1;
    }
    Ok(value)
}

/// Nix counts the byte that triggers the Unicode error, including a read past EOF.
pub fn escape_error(input: &[u8], at: usize, reason: &str) -> String {
    let before = &input[..(at + 1).min(input.len())];
    let line = 1 + before.iter().filter(|&&b| b == b'\n').count();
    let col =
        usize::from(at == input.len()) + before.iter().rev().take_while(|&&b| b != b'\n').count();
    format!(
        "[json.exception.parse_error.101] parse error at line {line}, column {col}: syntax error while parsing value - invalid string: {reason}"
    )
}

/// Read four hex digits and a surrogate partner, if needed. On error, leave
/// the cursor on the offending byte (or at input.len() for EOF).
#[inline(always)]
pub fn unicode_escape(
    input: &[u8],
    cursor: &mut usize,
    missing_low: &'static str,
    unpaired_low: &'static str,
) -> Result<char, &'static str> {
    let mut cp = hex4(input, cursor)?;
    if (0xd800..0xdc00).contains(&cp) {
        if input.get(*cursor) != Some(&b'\\') {
            return Err(missing_low);
        }
        *cursor += 1;
        if input.get(*cursor) != Some(&b'u') {
            return Err(missing_low);
        }
        *cursor += 1;
        let partner = hex4(input, cursor)?;
        if !(0xdc00..0xe000).contains(&partner) {
            *cursor -= 1;
            return Err(missing_low);
        }
        cp = 0x10000 + ((cp - 0xd800) << 10) + partner - 0xdc00;
    } else if (0xdc00..0xe000).contains(&cp) {
        *cursor -= 1;
        return Err(unpaired_low);
    }
    Ok(char::from_u32(cp).expect("valid scalar"))
}

/// Write `s` as a JSON string, escaped the way nlohmann::json writes it.
pub fn json_escape_str(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    // Every byte that needs escaping is ASCII, so copy runs between them.
    let s = s.as_bytes();
    let mut done = 0;
    Escapes::Json.for_each(s, |i| {
        out.extend_from_slice(&s[done..i]);
        match s[i] {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            c => out.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
        }
        done = i + 1;
    });
    out.extend_from_slice(&s[done..]);
    out.push(b'"');
}
