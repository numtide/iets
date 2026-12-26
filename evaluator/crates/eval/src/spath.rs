//! Store paths. The rules are in N/../libstore/store-dir-config.cc and path.cc.
//!
//! A path is its whole text, such as `/nix/store/HASH-NAME`. References are such texts, too, sorted and each one once.

use native::sha256::sha256;

use crate::error::Msg;
use crate::hash::{Algo, Digest, is_nix32, write_base16, write_nix32};
use crate::lanes_text::append;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NameError(pub Msg);

const MAX_NAME: usize = 211;
/// The digits before the name.
pub const HASH_DIGITS: usize = 32;
const HASH_BYTES: usize = 20;
/// Where Nix puts its store if nobody says something else.
const USUAL_DIR: &[u8] = b"/nix/store";

/// How the bytes of a store object become one hash. `ContentAddressMethod` in Nix.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Method {
    Flat,
    Nar,
    Text,
    Git,
}

impl Method {
    pub fn parse(name: &[u8]) -> Option<Method> {
        Some(match name {
            b"flat" => Method::Flat,
            b"nar" | b"recursive" => Method::Nar,
            b"text" => Method::Text,
            b"git" => Method::Git,
            _ => return None,
        })
    }

    /// What comes before the name of the hash algorithm.
    pub fn prefix(self) -> &'static str {
        match self {
            Method::Flat => "",
            Method::Nar => "r:",
            Method::Text => "text:",
            Method::Git => "git:",
        }
    }
}

/// `kind` is `output:out`, `source`, `text:…` or the like. The store is in the usual folder.
pub fn store_path(kind: &[u8], inner: &Digest, name: &[u8]) -> Result<Vec<u8>, NameError> {
    store_path_in(USUAL_DIR, kind, inner, name)
}

pub fn store_path_in(dir: &[u8], kind: &[u8], inner: &Digest, name: &[u8]) -> Result<Vec<u8>, NameError> {
    let mut seed = Vec::with_capacity(kind.len() + dir.len() + name.len() + 80);
    append(kind, &mut seed);
    seed.push(b':');
    append(inner.algo.name().as_bytes(), &mut seed);
    seed.push(b':');
    write_base16(inner.as_bytes(), &mut seed);
    for part in [dir, name] {
        seed.push(b':');
        append(part, &mut seed);
    }
    let mut path = Vec::with_capacity(dir.len() + name.len() + HASH_DIGITS + 2);
    append(dir, &mut path);
    path.push(b'/');
    write_nix32(&folded(&sha256(&seed)), &mut path);
    path.push(b'-');
    append(name, &mut path);
    match check_name(name) {
        Ok(()) => Ok(path),
        Err(NameError(why)) => Err(invalid_path(&path[dir.len() + 1..], &why)),
    }
}

fn invalid_path(base: &[u8], why: &Msg) -> NameError {
    NameError(Msg::new("path '").bytes(base).text("' is not a valid store path: ").plain(why.as_bytes()))
}

/// `compressHash` to the size for a store path.
pub fn folded(digest: &[u8; 32]) -> [u8; HASH_BYTES] {
    let mut short = [0; HASH_BYTES];
    for (i, byte) in digest.iter().enumerate() {
        short[i % HASH_BYTES] ^= byte;
    }
    short
}

/// The path of an object that is known by the hash of its content.
pub fn fixed_path(
    dir: &[u8],
    method: Method,
    digest: &Digest,
    name: &[u8],
    references: &[&[u8]],
) -> Result<Vec<u8>, NameError> {
    if method == Method::Text {
        return store_path_in(dir, &kind_with_references(b"text", references), digest, name);
    }
    if digest.algo == Algo::Sha256 && method == Method::Nar {
        return store_path_in(dir, &kind_with_references(b"source", references), digest, name);
    }
    if method == Method::Git && !matches!(digest.algo, Algo::Sha1 | Algo::Sha256) {
        let msg = Msg::new("Git file ingestion must use SHA-1 or SHA-256 hash, but instead using: ");
        return Err(NameError(msg.shown(digest.algo.name())));
    }
    if !references.is_empty() {
        return Err(NameError(Msg::new("fixed output derivation '").bytes(name).text(
            "' is not allowed to refer to other store paths.\nYou may need to use the 'unsafeDiscardReferences' derivation \
             attribute, see the manual for more details.",
        )));
    }
    let seed = format!("fixed:out:{}{}:{}:", method.prefix(), digest.algo.name(), digest.base16());
    store_path_in(dir, b"output:out", &Digest::of_sha256(sha256(seed.as_bytes())), name)
}

fn kind_with_references(kind: &[u8], references: &[&[u8]]) -> Vec<u8> {
    let mut text = Vec::with_capacity(kind.len() + references.iter().map(|path| path.len() + 1).sum::<usize>());
    append(kind, &mut text);
    for path in references {
        text.push(b':');
        append(path, &mut text);
    }
    text
}

/// The name of the store path for an output.
pub fn output_name(name: &[u8], output: &[u8]) -> Vec<u8> {
    if output == b"out" { name.to_vec() } else { [name, b"-", output].concat() }
}

/// What `builtins.placeholder` gives: it stands for the path of an output while nobody knows it.
pub fn placeholder(output: &[u8]) -> Vec<u8> {
    placeholder_of(&sha256(&[b"nix-output:", output].concat()))
}

pub fn placeholder_of(digest: &[u8; 32]) -> Vec<u8> {
    let mut text = vec![b'/'];
    write_nix32(digest, &mut text);
    text
}

fn name_problem(name: &[u8], why: &str) -> Msg {
    Msg::new("name '").bytes(name).text("' ").text(why)
}
/// Whether a byte may be in the name of a store path.
static NAME_BYTES: [bool; 256] = {
    let mut are_valid = [false; 256];
    let mut c = 0;
    while c < 128 {
        are_valid[c] = (c as u8).is_ascii_alphanumeric() || matches!(c as u8, b'+' | b'-' | b'.' | b'_' | b'?' | b'=');
        c += 1;
    }
    are_valid
};

/// The rules for the name of a store path, `checkName` in path.cc.
pub fn check_name(name: &[u8]) -> Result<(), NameError> {
    let error = |why: &str| Err(NameError(name_problem(name, why)));
    if name.is_empty() {
        return Err(NameError("name must not be empty".into()));
    }
    if name.len() > MAX_NAME {
        return Err(NameError(name_problem(name, "must be no longer than ").shown(MAX_NAME).text(" characters")));
    }
    if name[0] == b'.' {
        let dots = if name.get(1) == Some(&b'.') { 2 } else { 1 };
        if name.len() == dots {
            return error("is not valid");
        }
        if name[dots] == b'-' {
            return error(if dots == 1 {
                "is not valid: first dash-separated component must not be '.'"
            } else {
                "is not valid: first dash-separated component must not be '..'"
            });
        }
    }
    match name.iter().find(|&&c| !NAME_BYTES[c as usize]) {
        Some(&c) => {
            let msg = Msg::new("name '").bytes(name).text("' contains illegal character '").bytes(&[c]).text("'");
            Err(NameError(msg))
        }
        None => Ok(()),
    }
}

/// Splits a path below the store into the path of its object and what comes after that: nothing, or a slash and more.
/// It is `None` if the path is not in the store, or if its first part cannot be a store path.
pub fn split<'p>(dir: &[u8], path: &'p [u8]) -> Option<(&'p [u8], &'p [u8])> {
    let base = path.strip_prefix(dir)?.strip_prefix(b"/")?;
    let end = base.iter().position(|&c| c == b'/').unwrap_or(base.len());
    let (hash, name) = base[..end].split_at_checked(HASH_DIGITS)?;
    let is_valid = hash.iter().all(|&c| is_nix32(c)) && check_name(name.strip_prefix(b"-")?).is_ok();
    is_valid.then(|| path.split_at(path.len() - base.len() + end))
}

/// The store object of a path in the store, or why there is none. `toStorePath` in Nix.
pub fn object_of<'p>(dir: &[u8], path: &'p [u8]) -> Result<&'p [u8], NameError> {
    let error = |before: &str, shown: &[u8], after: &str| Err(NameError(Msg::new(before).bytes(shown).text(after)));
    let base = path.strip_prefix(dir).and_then(|rest| rest.strip_prefix(b"/"));
    let Some(base) = base.filter(|base| !base.is_empty()) else {
        return error("path '", path, "' is not in the Nix store");
    };
    let base = base.split(|&c| c == b'/').next().unwrap_or_default();
    if base.is_empty() {
        return error("path \"", dir, "\" is not in the Nix store");
    }
    let Some((hash, name)) = base.split_at_checked(HASH_DIGITS).filter(|(_, name)| !name.is_empty()) else {
        return error("'", base, "' is too short to be a valid store path basename");
    };
    if let Some(&c) = hash.iter().find(|&&c| !is_nix32(c)) {
        let msg = Msg::new("store path basename '").bytes(base).text("' contains illegal base-32 character '");
        return Err(NameError(msg.bytes(&[c]).text("'")));
    }
    let Some(name) = name.strip_prefix(b"-") else {
        return error("'", base, "' can't name a store path because the hash part is not followed by a '-'");
    };
    match check_name(name) {
        Ok(()) => Ok(&path[..dir.len() + 1 + base.len()]),
        Err(NameError(why)) => Err(invalid_path(base, &why)),
    }
}

/// Whether a path is that of a store object, and not one below it.
pub fn is_store_path(dir: &[u8], path: &[u8]) -> bool {
    split(dir, path).is_some_and(|(_, rest)| rest.is_empty())
}

/// The digits of a store path.
pub fn hash_part<'p>(dir: &[u8], path: &'p [u8]) -> &'p [u8] {
    &path[dir.len() + 1..][..HASH_DIGITS]
}

/// The name of a store path.
pub fn name_part<'p>(dir: &[u8], path: &'p [u8]) -> &'p [u8] {
    &path[dir.len() + HASH_DIGITS + 2..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash;

    const DIR: &[u8] = b"/nix/store";

    #[test]
    fn names() {
        for name in ["a", "hello-2.12.3", ".x", "..a", "a+b?=_", "..."] {
            assert_eq!(check_name(name.as_bytes()), Ok(()), "{name}");
        }
        for name in ["", ".", "..", ".-a", "..-a", "a/b", "a b"] {
            assert!(check_name(name.as_bytes()).is_err(), "{name}");
        }
        assert!(check_name(&[b'a'; 212]).is_err());
    }

    /// `builtins.toFile`, `builtins.path` of a file, and `placeholder` of Nix 2.36.0.
    #[test]
    fn paths_of_nix() {
        let text = |path: Result<Vec<u8>, NameError>| String::from_utf8(path.unwrap()).unwrap();
        let hello = hash(Algo::Sha256, b"hello");
        assert_eq!(
            text(fixed_path(DIR, Method::Text, &hello, b"t", &[])),
            "/nix/store/vqpn17r03lqabwk0wksgpbgy620zwfd4-t"
        );
        let referring =
            fixed_path(DIR, Method::Text, &hello, b"t", &[b"/nix/store/00000000000000000000000000000000-a"]);
        assert_eq!(text(referring), "/nix/store/jj8cr6fj5hl1bysigmllvsn44lxkcqi2-t");
        assert_eq!(
            text(fixed_path(DIR, Method::Flat, &hello, b"t", &[])),
            "/nix/store/wqvj4d4j05sccqmj253vhca384czn7bk-t"
        );
        assert_eq!(text(Ok(placeholder(b"out"))), "/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9");
    }

    #[test]
    fn parts() {
        let path = b"/nix/store/00000000000000000000000000000000-a.b/c/d";
        let (object, rest) = split(DIR, path).unwrap();
        assert_eq!((rest, name_part(DIR, object)), (&b"/c/d"[..], &b"a.b"[..]));
        assert_eq!(hash_part(DIR, object), [b'0'; 32]);
        assert!(is_store_path(DIR, object) && !is_store_path(DIR, path));
        for path in ["/nix/store", "/nix/store/x", "/nix/storex/00000000000000000000000000000000-a", "/etc"] {
            assert_eq!(split(DIR, path.as_bytes()), None, "{path}");
        }
    }
}
