//! Small cache files named by the sha256 of their key. `revs`, `refs` and
//! `valid_paths` each keep one directory of them.

use std::fs::{File, Metadata};
use std::io::Read;
use std::path::Path;

use crate::cachefs;
use crate::store::hash::base16_encode_into;
use crate::trace::{Digest32, sha256};

/// The file name for `key`.
pub fn file_name(key: &str) -> String {
    name(&sha256(key.as_bytes()))
}

pub fn name(key: &Digest32) -> String {
    let mut s = String::with_capacity(64);
    base16_encode_into(&mut s, key);
    s
}

/// The whole file, or `None` when it is missing or longer than `limit`.
pub fn read(dir: &Path, name: &str, limit: u64) -> Option<(File, Metadata, Vec<u8>)> {
    let (f, md) = cachefs::open_entry(&dir.join(name)).file()?;
    if md.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    (&f).take(md.len() + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == md.len()).then_some((f, md, bytes))
}

/// Write errors are ignored: a missing file is a cache miss.
pub fn write(dir: &Path, name: &str, chunks: &[&[u8]]) {
    if cachefs::create_dir(dir).is_ok() {
        let _ = cachefs::write_atomic(dir, name, chunks);
    }
}

/// Writes `text` followed by its checksum.
pub fn write_checked(dir: &Path, key: &str, text: &str) {
    let sum = cachefs::checksum(key, &[text.as_bytes()]);
    write(dir, &file_name(key), &[text.as_bytes(), &sum]);
}

/// The text of a file that [`write_checked`] wrote for `key`.
pub fn checked<'a>(key: &str, bytes: &'a [u8]) -> Option<&'a str> {
    let n = bytes.len().checked_sub(cachefs::SUM)?;
    if bytes[n..] != cachefs::checksum(key, &[&bytes[..n]]) {
        return None;
    }
    str::from_utf8(&bytes[..n]).ok()
}
