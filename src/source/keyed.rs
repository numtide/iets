//! Small cache files named by the sha256 of their key. `revs`, `refs` and
//! `valid_paths` each keep one directory of them, in the primary cache and,
//! read-only, in the base (`--cache-base-dir`).

use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};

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

/// A directory a lookup reads.
pub struct Layer {
    pub dir: PathBuf,
    /// read as [`cachefs::open_layer_entry`] takes it
    pub trusted: bool,
    /// this run writes and touches it
    pub writable: bool,
}

/// The layers a lookup in the primary `dir` reads: `dir`, then the base's
/// `sub`. A `dir` that is the base's is read once, as the base. Under
/// `--cache-read-only` the primary is read as it stands, so an entry there
/// that another user owns or can write is skipped.
pub fn layers(dir: Option<&Path>, sub: &str) -> Vec<Layer> {
    let base = cachefs::base_root().map(|b| b.join(sub));
    let writable = !cachefs::is_read_only();
    let primary = dir.filter(|d| !in_base(d));
    let primary = primary.map(|d| Layer {
        dir: d.to_path_buf(),
        trusted: writable,
        writable,
    });
    let base = base.map(|dir| Layer {
        dir,
        trusted: true,
        writable: false,
    });
    primary.into_iter().chain(base).collect()
}

/// Whether the store `dir` is the base's, however spelled: the one check
/// reads and writes share, so a store that links to the base's is read as
/// the base and never written.
fn in_base(dir: &Path) -> bool {
    let base = cachefs::base_root()
        .zip(dir.file_name())
        .map(|(b, sub)| b.join(sub));
    base.is_some_and(|b| cachefs::same_store(dir, &b))
}

/// The whole file, or `None` when it is missing or longer than `limit`, in
/// a layer `trusted` or not.
pub fn read(
    dir: &Path,
    name: &str,
    limit: u64,
    trusted: bool,
) -> Option<(File, Metadata, Vec<u8>)> {
    let (f, md) = cachefs::open_layer_entry(&dir.join(name), trusted).file()?;
    if md.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    (&f).take(md.len() + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == md.len()).then_some((f, md, bytes))
}

/// Write errors are ignored: a missing file is a cache miss. A read-only
/// cache keeps nothing, and the base is never written.
pub fn write(dir: &Path, name: &str, chunks: &[&[u8]]) {
    if cachefs::is_read_only() || in_base(dir) {
        return;
    }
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
