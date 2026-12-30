//! Hash functions, and the texts of their digests. `Hash` in N/../libutil/hash.cc is the source of the rules and messages.

mod blake3;
mod blocks;
mod md5;
mod sha1;
mod sha512;

use blocks::Blocks;
use native::sha256::Sha256;

use crate::ahead::must_end;
use crate::error::{Class, Failed, Msg};
use crate::lanes::digits16;
use crate::lanes_text::append;
use crate::vm::Vm;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Algo {
    Md5,
    Sha1,
    Sha256,
    Sha512,
    Blake3,
}

impl Algo {
    pub fn parse(name: &[u8]) -> Option<Algo> {
        Some(match name {
            b"md5" => Algo::Md5,
            b"sha1" => Algo::Sha1,
            b"sha256" => Algo::Sha256,
            b"sha512" => Algo::Sha512,
            b"blake3" => Algo::Blake3,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Algo::Md5 => "md5",
            Algo::Sha1 => "sha1",
            Algo::Sha256 => "sha256",
            Algo::Sha512 => "sha512",
            Algo::Blake3 => "blake3",
        }
    }

    /// Bytes of a digest.
    pub fn size(self) -> usize {
        match self {
            Algo::Md5 => 16,
            Algo::Sha1 => 20,
            Algo::Sha256 | Algo::Blake3 => 32,
            Algo::Sha512 => 64,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Base16,
    Nix32,
    Base64,
    /// `ALGORITHM-BASE64`
    Sri,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Digest {
    pub algo: Algo,
    /// The first `algo.size()` bytes. The others are 0.
    pub bytes: [u8; 64],
}

impl Digest {
    pub fn zero(algo: Algo) -> Digest {
        Digest { algo, bytes: [0; 64] }
    }

    pub fn of_sha256(sum: native::sha256::Digest) -> Digest {
        let mut digest = Digest::zero(Algo::Sha256);
        digest.bytes[..32].copy_from_slice(&sum);
        digest
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.algo.size()]
    }

    /// Adds the digest, without the algorithm if the format is not `Sri`.
    pub fn write(&self, format: Format, out: &mut Vec<u8>) {
        match format {
            Format::Base16 => write_base16(self.as_bytes(), out),
            Format::Nix32 => write_nix32(self.as_bytes(), out),
            Format::Base64 => write_base64(self.as_bytes(), out),
            Format::Sri => {
                out.extend_from_slice(self.algo.name().as_bytes());
                out.push(b'-');
                write_base64(self.as_bytes(), out);
            }
        }
    }

    pub fn text(&self, format: Format) -> String {
        let mut out = Vec::new();
        self.write(format, &mut out);
        String::from_utf8(out).expect("digits")
    }

    pub fn base16(&self) -> String {
        self.text(Format::Base16)
    }
}

pub fn write_base16(bytes: &[u8], out: &mut Vec<u8>) {
    let (groups, rest) = bytes.as_chunks::<16>();
    for group in groups {
        append(&digits16(group), out);
    }
    if !rest.is_empty() {
        let mut group = [0; 16];
        group[..rest.len()].copy_from_slice(rest);
        append(&digits16(&group)[..2 * rest.len()], out);
    }
}

/// The digits of the base-32 numbers of Nix.
pub const NIX32: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

pub fn is_nix32(c: u8) -> bool {
    matches!(c, b'0'..=b'9' | b'a'..=b'z') && !matches!(c, b'e' | b'o' | b't' | b'u')
}

const fn nix32_size(bytes: usize) -> usize {
    (bytes * 8).div_ceil(5)
}

const fn base64_size(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

/// The bytes are one number, the last byte first.
pub fn write_nix32(bytes: &[u8], out: &mut Vec<u8>) {
    let digit = |bits: u64, at: usize| NIX32[(bits >> (5 * at)) as usize & 31];
    let (groups, rest) = bytes.as_chunks::<5>();
    if !rest.is_empty() {
        let bits = rest.iter().rev().fold(0, |bits, &byte| bits << 8 | byte as u64);
        out.extend((0..nix32_size(rest.len())).rev().map(|at| digit(bits, at)));
    }
    for &[a, b, c, d, e] in groups.iter().rev() {
        let bits = u64::from_le_bytes([a, b, c, d, e, 0, 0, 0]);
        out.extend_from_slice(&[7, 6, 5, 4, 3, 2, 1, 0].map(|at| digit(bits, at)));
    }
}

pub fn write_base64(bytes: &[u8], out: &mut Vec<u8>) {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for group in bytes.chunks(3) {
        let byte = |i: usize| *group.get(i).unwrap_or(&0) as usize;
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            out.push(if i <= group.len() { DIGITS[bits >> (18 - 6 * i) & 63] } else { b'=' });
        }
    }
}

fn read_base16(text: &[u8]) -> Option<Vec<u8>> {
    let digit = |c: u8| (c as char).to_digit(16).map(|digit| digit as u8);
    text.chunks(2).map(|pair| Some(digit(pair[0])? << 4 | digit(*pair.get(1)?)?)).collect()
}

fn read_nix32(text: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() * 5 / 8);
    let (mut bits, mut have) = (0u32, 0);
    for &c in text.iter().rev() {
        bits |= (NIX32.iter().position(|&digit| digit == c)? as u32) << have;
        have += 5;
        if have >= 8 {
            bytes.push(bits as u8);
            (bits, have) = (bits >> 8, have - 8);
        }
    }
    // Nix keeps the bits that are too many as one more byte, and then the length is wrong.
    if bits != 0 {
        bytes.push(bits as u8);
    }
    Some(bytes)
}

fn read_base64(text: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut have) = (0u32, 0);
    for &c in text.iter().take_while(|&&c| c != b'=').filter(|&&c| c != b'\n') {
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6 | digit as u32) & 0xFFFF;
        have += 6;
        if have >= 8 {
            have -= 8;
            bytes.push((bits >> have) as u8);
        }
    }
    Some(bytes)
}

enum State {
    Md5(Blocks<md5::Md5, 64>),
    Sha1(Blocks<sha1::Sha1, 64>),
    Sha256(Sha256),
    Sha512(Blocks<sha512::Sha512, 128>),
    Blake3(blake3::Blake3),
}

/// Hashes a message that comes in pieces.
pub struct Hasher {
    algo: Algo,
    state: State,
}

impl Hasher {
    pub fn new(algo: Algo) -> Hasher {
        let state = match algo {
            Algo::Md5 => State::Md5(Blocks::new(md5::Md5::new())),
            Algo::Sha1 => State::Sha1(Blocks::new(sha1::Sha1::new())),
            Algo::Sha256 => State::Sha256(Sha256::new()),
            Algo::Sha512 => State::Sha512(Blocks::new(sha512::Sha512::new())),
            Algo::Blake3 => State::Blake3(blake3::Blake3::new()),
        };
        Hasher { algo, state }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        match &mut self.state {
            State::Md5(state) => state.update(bytes),
            State::Sha1(state) => state.update(bytes),
            State::Sha256(state) => state.update(bytes),
            State::Sha512(state) => state.update(bytes),
            State::Blake3(state) => state.update(bytes),
        }
    }

    pub fn finish(self) -> Digest {
        let mut digest = Digest::zero(self.algo);
        let out = &mut digest.bytes[..self.algo.size()];
        match self.state {
            State::Md5(state) => state.finish(out),
            State::Sha1(state) => state.finish(out),
            State::Sha256(state) => out.copy_from_slice(&state.finish()),
            State::Sha512(state) => state.finish(out),
            State::Blake3(state) => state.finish(out),
        }
        digest
    }
}

/// If a helper has to end, the digest is wrong: see `ahead.rs`.
pub fn hash(algo: Algo, bytes: &[u8]) -> Digest {
    const PART: usize = 256 << 10;
    let mut hasher = Hasher::new(algo);
    for (i, part) in bytes.chunks(PART).enumerate() {
        if i > 0 && must_end() {
            break;
        }
        hasher.update(part);
    }
    hasher.finish()
}

/// Splits `PREFIX:REST`, or else `PREFIX-REST`. The flag tells that it is the second form.
fn split_prefix(text: &[u8]) -> Option<(&[u8], &[u8], bool)> {
    let find = |separator| text.iter().position(|&c| c == separator);
    let (at, is_sri) = match find(b':') {
        Some(at) => (at, false),
        None => (find(b'-')?, true),
    };
    Some((&text[..at], &text[at + 1..], is_sri))
}

/// The digest of a text without a prefix.
fn read_digest(text: &[u8], algo: Algo, is_sri: bool) -> Result<Digest, Msg> {
    let size = algo.size();
    let (read, name): (fn(&[u8]) -> Option<Vec<u8>>, _) = match text.len() {
        _ if is_sri => (read_base64, "SRI"),
        n if n == size * 2 => (read_base16, "base16"),
        n if n == nix32_size(size) => (read_nix32, "nix32"),
        n if n == base64_size(size) => (read_base64, "Base64"),
        _ => {
            let msg = Msg::new("hash '").bytes(text).text("' has wrong length for hash algorithm '");
            return Err(msg.shown(algo.name()).text("'"));
        }
    };
    // Nix loses the error for a wrong digit, and then complains about the length of nothing.
    let bytes = read(text).unwrap_or_default();
    if bytes.len() != size {
        let msg = Msg::new("invalid ").shown(name).text(" hash '").bytes(text).text("', length ").shown(bytes.len());
        return Err(msg.text(" != expected length ").shown(size));
    }
    let mut digest = Digest::zero(algo);
    digest.bytes[..size].copy_from_slice(&bytes);
    Ok(digest)
}

/// The digest of a revision of a repository. It is a SHA-1 if it does not say what it is.
pub(crate) fn revision_digest(text: &[u8]) -> Option<Digest> {
    let (algo, digits, is_sri) = match split_prefix(text) {
        Some((name, digits, is_sri)) => (Algo::parse(name)?, digits, is_sri),
        None => (Algo::Sha1, text, false),
    };
    read_digest(digits, algo, is_sri).ok()
}

impl Vm {
    /// An algorithm by its name. BLAKE3 needs an experimental feature.
    pub fn find_algo(&mut self, name: &[u8]) -> Result<Option<Algo>, Failed> {
        let algo = Algo::parse(name);
        if algo == Some(Algo::Blake3) {
            self.need_feature("blake3-hashes", "")?;
        }
        Ok(algo)
    }

    /// As `find_algo`, but the algorithm must exist.
    pub fn need_algo(&mut self, name: &[u8]) -> Result<Algo, Failed> {
        self.find_algo(name)?.ok_or_else(|| {
            let msg = Msg::new("unknown hash algorithm '").bytes(name);
            self.failed(Class::Usage, msg.text("', expect 'blake3', 'md5', 'sha1', 'sha256', or 'sha512'"))
        })
    }

    /// Reads a digest in any form. `algo` is what the surroundings say.
    pub fn parse_hash(&mut self, text: &[u8], algo: Option<Algo>) -> Result<Digest, Failed> {
        let (prefix, rest, is_sri) = match split_prefix(text) {
            Some((prefix, rest, is_sri)) => (Some(self.need_algo(prefix)?), rest, is_sri),
            None => (None, text, false),
        };
        let quoted = || Msg::new("hash '").bytes(text);
        let algo = match (prefix, algo) {
            (None, None) => {
                Err(quoted().text("' does not include a type, nor is the type otherwise known from context"))
            }
            (Some(said), Some(known)) if said != known => {
                Err(quoted().text("' should have type '").shown(known.name()).text("'"))
            }
            (said, known) => Ok(said.or(known).expect("one of them")),
        };
        algo.and_then(|algo| read_digest(rest, algo, is_sri)).map_err(|msg| self.failed(Class::Other, msg))
    }

    /// The digest of a revision of a repository. It is a SHA-1 if it does not say what it is. `Input::getRev`
    pub fn parse_revision(&mut self, text: &[u8]) -> Result<Digest, Failed> {
        if let Some((name, rest, is_sri)) = split_prefix(text) {
            let algo = self.need_algo(name)?;
            if let Ok(digest) = read_digest(rest, algo, is_sri) {
                return Ok(digest);
            }
        }
        self.parse_hash(text, Some(Algo::Sha1))
    }

    /// The digest of a `narHash`. An empty text is a digest of zeros. `Input::getNarHash`
    pub fn parse_nar_hash(&mut self, text: &[u8]) -> Result<Digest, Failed> {
        if text.is_empty() {
            return Ok(Digest::zero(Algo::Sha256));
        }
        let Some(at) = text.iter().position(|&c| c == b'-') else {
            return Err(self.failed(Class::Other, Msg::new("hash '").bytes(text).text("' is not SRI")));
        };
        let algo = self.need_algo(&text[..at])?;
        let digest = read_digest(&text[at + 1..], algo, true).map_err(|msg| self.failed(Class::Other, msg))?;
        if algo != Algo::Sha256 {
            return Err(self.failed(Class::Usage, "narHash must use SHA-256"));
        }
        Ok(digest)
    }

    /// As `parse_hash`, but an empty text is a digest of zeros, with a warning.
    pub fn parse_hash_or_empty(&mut self, text: &[u8], algo: Option<Algo>) -> Result<Digest, Failed> {
        if !text.is_empty() {
            return self.parse_hash(text, algo);
        }
        let Some(algo) = algo else {
            return Err(self.failed(Class::Other, "empty hash requires explicit hash algorithm"));
        };
        let digest = Digest::zero(algo);
        self.warn(&format!("found empty hash, assuming '{}'", digest.text(Format::Sri)));
        self.go_on()?;
        Ok(digest)
    }

    pub fn need_hash_format(&mut self, name: &[u8]) -> Result<Format, Failed> {
        Ok(match name {
            b"base16" => Format::Base16,
            b"nix32" => Format::Nix32,
            b"base32" => {
                self.warn("\"base32\" is a deprecated alias for hash format \"nix32\".");
                self.go_on()?;
                Format::Nix32
            }
            b"base64" => Format::Base64,
            b"sri" => Format::Sri,
            _ => {
                let msg = Msg::new("unknown hash format '").bytes(name);
                return Err(self.failed(Class::Usage, msg.text("', expect 'base16', 'base32', 'base64', or 'sri'")));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::vm;

    /// Each digest covers the digests of texts of all lengths around the borders of blocks and chunks. From Nix 2.36.0.
    #[test]
    fn digests_of_many_lengths() {
        let text: String = (0..1500).map(|i| i.to_string()).collect();
        let lengths = (0..300).chain([1023, 1024, 1025, 2047, 2048, 2049, 3072, 3073, 4096, 4097, 4890]);
        let lengths: Vec<usize> = lengths.collect();
        for (algo, expected) in [
            (Algo::Md5, "3fe0aac829f2a6f0c49bd78afbd60db0"),
            (Algo::Sha1, "4b877468002e6f9068b6e9f4fb122e3d962be886"),
            (Algo::Sha256, "84a85469ab0f1c7b80290d76fbe18a42fb077c26b721cfc30531c0faec778821"),
            (
                Algo::Sha512,
                "6e1e7f227a0702eb33488d80b9062fc443f1be0b7cba5a84733b7333bc631f3c80784603e4d16bd02e24f67886d729251263\
                 a97920d9b919093a2aba202eca50",
            ),
            (Algo::Blake3, "72e63a65252305117753647ffdbcc2f2d0022a8d05a5e9984ba0fc6a440a15c4"),
        ] {
            let mut all = Hasher::new(algo);
            for &n in &lengths {
                all.update(hash(algo, &text.as_bytes()[..n]).base16().as_bytes());
            }
            assert_eq!(all.finish().base16(), expected);
        }
    }

    #[test]
    fn each_format_and_back() {
        let (_lock, mut vm) = vm();
        for (algo, nix32) in [
            (Algo::Md5, "3jgzhjhz9zjvbb0kyj7jc500ch"),
            (Algo::Sha1, "kpcd173cq987hw957sx6m0868wv3x6d9"),
            (Algo::Sha256, "1b8m03r63zqhnjf7l5wnldhh7c134ap5vpj0850ymkq1iyzicy5s"),
            (
                Algo::Sha512,
                "2gs8k559z4rlahfx0y688s49m2vvszylcikrfinm30ly9rak69236nkam5ydvly1ai7xac99vxfc4ii84hawjbk876blyk1jfhkbbyx",
            ),
        ] {
            let digest = hash(algo, b"abc");
            assert_eq!(digest.text(Format::Nix32), nix32);
            for format in [Format::Base16, Format::Nix32, Format::Base64] {
                let text = digest.text(format);
                assert_eq!(vm.parse_hash(text.as_bytes(), Some(algo)), Ok(digest));
                assert_eq!(vm.parse_hash(format!("{}:{text}", algo.name()).as_bytes(), None), Ok(digest));
            }
            assert_eq!(vm.parse_hash(digest.text(Format::Sri).as_bytes(), None), Ok(digest));
        }
        assert_eq!(hash(Algo::Sha256, b"abc").text(Format::Sri), "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=");
    }

    #[test]
    fn wrong_hashes() {
        let (_lock, mut vm) = vm();
        for (text, algo, expected) in [
            ("sha256-z", None, "invalid SRI hash 'z', length 0 != expected length 32"),
            ("zz", Some(Algo::Sha256), "hash 'zz' has wrong length for hash algorithm 'sha256'"),
            (
                "d41d8cd98f00b204e9800998ecf8427z",
                Some(Algo::Md5),
                "invalid base16 hash 'd41d8cd98f00b204e9800998ecf8427z', length 0 != expected length 16",
            ),
            ("zz", None, "hash 'zz' does not include a type, nor is the type otherwise known from context"),
            ("md5:zz", Some(Algo::Sha1), "hash 'md5:zz' should have type 'sha1'"),
            ("a-zz", None, "unknown hash algorithm 'a', expect 'blake3', 'md5', 'sha1', 'sha256', or 'sha512'"),
        ] {
            assert_eq!(vm.parse_hash(text.as_bytes(), algo), Err(Failed));
            assert_eq!(String::from_utf8_lossy(vm.error.current.msg.as_bytes()), expected);
        }
    }
}
