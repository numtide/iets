//! Store paths.

use crate::hash::Digest;
use crate::sym;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NameError(pub String);

/// The digits of the base-32 numbers of Nix.
pub const DIGITS: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
const MAX_NAME: usize = 211;

/// `kind` is `output:out`, `source`, `text:…` or the like.
///
/// STAND-IN (team F): the digits are not the real ones.
pub fn store_path(_kind: &[u8], inner: &Digest, name: &[u8]) -> Result<Vec<u8>, NameError> {
    check_name(name)?;
    Ok(stand_in(name, inner.as_bytes()))
}

/// The rules for the name of a store path, `checkName` in N/../libstore/path.cc.
pub fn check_name(name: &[u8]) -> Result<(), NameError> {
    let shown = String::from_utf8_lossy(name);
    if name.is_empty() {
        return Err(NameError("name must not be empty".to_string()));
    }
    if name.len() > MAX_NAME {
        return Err(NameError(format!("name '{shown}' must be no longer than {MAX_NAME} characters")));
    }
    if name[0] == b'.' {
        let dashed = |dots: usize| name.len() == dots || name.get(dots) == Some(&b'-');
        if dashed(1) || name.get(1) == Some(&b'.') && dashed(2) {
            return Err(NameError(format!("name '{shown}' is not valid")));
        }
    }
    let is_valid = |c: u8| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c);
    match name.iter().find(|&&c| !is_valid(c)) {
        Some(&c) => Err(NameError(format!("name '{shown}' contains illegal character '{}'", c as char))),
        None => Ok(()),
    }
}

/// A path that depends on `seed` only.
pub(crate) fn stand_in(name: &[u8], seed: &[u8]) -> Vec<u8> {
    let mut path = b"/nix/store/".to_vec();
    let mut state = sym::hash(seed) as u64 ^ (seed.len() as u64) << 32;
    for i in 0..32 {
        state = state.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (state >> 31) ^ i;
        path.push(DIGITS[(state >> 40) as usize & 31]);
    }
    path.push(b'-');
    path.extend_from_slice(name);
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for name in ["a", "hello-2.12.3", ".x", "..a", "a+b?=_"] {
            assert_eq!(check_name(name.as_bytes()), Ok(()), "{name}");
        }
        for name in ["", ".", "..", ".-a", "..-a", "a/b", "a b"] {
            assert!(check_name(name.as_bytes()).is_err(), "{name}");
        }
        assert!(check_name(&[b'a'; 212]).is_err());
    }
}
