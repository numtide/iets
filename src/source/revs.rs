//! The `narHash` and `lastModified` of archives fetched by `rev` alone, so
//! each is downloaded once. One file per archive under `<cache root>/revs/`,
//! named by the sha256 of its URL.
//!
//! Entries are not verified: anyone who can write the cache directory can
//! change which tree a revision maps to. Nix's fetcher cache is the same.

use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::parse_nar_hash;
use crate::cachefs;
use crate::store::hash::{Hash, base16_encode_into};
use crate::trace::{Digest32, Obs, Trace, sha256};

pub fn dir(cache_dir: Option<&str>) -> Option<PathBuf> {
    Some(cachefs::root(cache_dir)?.join("revs"))
}

/// The file name for `key`.
pub fn file_name(key: &str) -> String {
    name(&sha256(key.as_bytes()))
}

fn name(key: &Digest32) -> String {
    let mut s = String::with_capacity(64);
    base16_encode_into(&mut s, key);
    s
}

/// The record `key` names in `dir`, a layer `trusted` or not
/// (`cachefs::open_layer_entry`), of `size` bytes when given.
fn read(
    dir: &Path,
    key: &Digest32,
    size: Option<u64>,
    trusted: bool,
) -> Option<(File, Metadata, Vec<u8>)> {
    let (f, md) = cachefs::open_layer_entry(&dir.join(name(key)), trusted).file()?;
    if size.is_some_and(|n| md.len() != n) {
        return None;
    }
    let mut bytes = Vec::new();
    (&f).take(md.len() + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == md.len()).then_some((f, md, bytes))
}

/// The entry for `key` in the primary `dir`. A primary read as it stands is
/// not made private, so there an entry another user owns or can write is
/// skipped.
pub fn get(dir: &Path, key: &str, trace: &Trace) -> Option<(Hash, u64)> {
    let (found, f, md) = get_in(dir, key, trace, !cachefs::is_read_only())?;
    // the sweep goes by when an entry was last used; a read-only run touches nothing
    cachefs::touch_open(&f, md.modified().ok());
    Some(found)
}

/// The entry for `key` in the primary `dir`, else in the base layer's
/// `revs/` (`--cache-base-dir`), which is read and never touched. Either
/// records what it read, which `trace::validate` checks in the same layers.
pub fn lookup(dir: Option<&Path>, key: &str, trace: &Trace) -> Option<(Hash, u64)> {
    // a directory both name is the trusted base, read once and never
    // written, as `cachefs::Layered::open` takes it
    let dir = dir.filter(|d| !is_base(d));
    dir.and_then(|d| get(d, key, trace))
        .or_else(|| Some(get_in(&base()?, key, trace, true)?.0))
}

/// The base's `revs/`.
fn base() -> Option<PathBuf> {
    Some(cachefs::base_root()?.join("revs"))
}

/// Whether `dir` is the base's `revs/`, however spelled.
fn is_base(dir: &Path) -> bool {
    base().is_some_and(|b| cachefs::same_dir(dir, &b))
}

/// The entry for `key` in `dir`, recorded in the read set as the exact
/// record that passed the URL checksum and supplied the hash and date.
fn get_in(
    dir: &Path,
    key: &str,
    trace: &Trace,
    trusted: bool,
) -> Option<((Hash, u64), File, Metadata)> {
    let id = sha256(key.as_bytes());
    let (f, md, bytes) = read(dir, &id, None, trusted)?;
    let n = bytes.len().checked_sub(cachefs::SUM)?;
    if bytes[n..] != cachefs::checksum(key, &[&bytes[..n]]) {
        return None;
    }
    let text = str::from_utf8(&bytes[..n]).ok()?;
    let (hash, last_modified) = text.split_once(' ')?;
    let found = (parse_nar_hash(hash).ok()?, last_modified.parse().ok()?);
    if trace.is_on() {
        trace.record(Obs::RevMapping {
            key: id,
            size: md.len(),
            hash: sha256(&bytes),
        });
    }
    Some((found, f, md))
}

/// The exact record that passed the URL checksum and supplied the hash and
/// date, in a trusted `dir`; a run checks it with [`matching_layer`].
#[cfg(test)]
pub fn matching(
    dir: &Path,
    key: &Digest32,
    size: u64,
    hash: &Digest32,
) -> Option<(File, Metadata)> {
    matching_in(dir, key, size, hash, true)
}

fn matching_in(
    dir: &Path,
    key: &Digest32,
    size: u64,
    hash: &Digest32,
    trusted: bool,
) -> Option<(File, Metadata)> {
    let (f, md, bytes) = read(dir, key, Some(size), trusted)?;
    (sha256(&bytes) == *hash).then_some((f, md))
}

/// [`matching`] in the layers [`lookup`] reads, primary first, with whether
/// this run may renew the record it found: only one in a primary it writes.
pub fn matching_layer(
    key: &Digest32,
    size: u64,
    hash: &Digest32,
) -> Option<(File, Metadata, bool)> {
    let read_only = cachefs::is_read_only();
    let primary = dir(None).filter(|d| !is_base(d));
    let in_primary = primary.and_then(|d| matching_in(&d, key, size, hash, !read_only));
    match in_primary {
        Some((f, md)) => Some((f, md, !read_only)),
        None => {
            let (f, md) = matching_in(&base()?, key, size, hash, true)?;
            Some((f, md, false))
        }
    }
}

/// Errors are ignored: a missing entry only means another download. A
/// read-only cache writes nothing.
pub fn put(dir: &Path, key: &str, hash: &Hash, last_modified: u64) {
    if cachefs::is_read_only() || is_base(dir) {
        return;
    }
    let text = format!("{} {last_modified}", hash.to_sri());
    let sum = cachefs::checksum(key, &[text.as_bytes()]);
    if cachefs::create_dir(dir).is_ok() {
        let _ = cachefs::write_atomic(dir, &file_name(key), &[text.as_bytes(), &sum]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Env;
    use crate::session::Session;
    use crate::store::hash::{HashAlgo, hash_bytes};
    use crate::sys::path_to_internal;
    use crate::trace::{Kind, validate, wire};
    use std::fs;
    use std::time::SystemTime;
    use tempfile::tempdir;

    const HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    #[test]
    fn an_entry_reads_back_under_its_own_key_only() {
        let d = tempdir().unwrap();
        let dir = d.path().join("revs");
        let hash = parse_nar_hash(HASH).unwrap();
        assert_eq!(get(&dir, "https://x.org/a", &Trace::default()), None);
        put(&dir, "https://x.org/a", &hash, 7);
        assert_eq!(
            get(&dir, "https://x.org/a", &Trace::default()),
            Some((hash, 7))
        );
        assert_eq!(get(&dir, "https://x.org/b", &Trace::default()), None);
    }

    /// A miss in the primary reads the base layer's entry and writes nothing.
    #[test]
    fn a_miss_falls_back_to_the_base_layer() {
        let d = tempdir().unwrap();
        let (primary, base) = (d.path().join("cache/revs"), d.path().join("base"));
        let hash = parse_nar_hash(HASH).unwrap();
        {
            // the base as the run that made it wrote it, its own primary
            let seeding = Session::with_env(Env::isolated());
            let _entered = seeding.enter();
            put(&base.join("revs"), "k", &hash, 7);
        }
        let env = Env::isolated().with([("IETS_CACHE_BASE_DIR", base.to_str().unwrap())]);
        let session = Session::with_env(env);
        let _entered = session.enter();
        session.set_cache_dir(d.path().join("cache").to_str().unwrap());
        let none = Trace::default();
        assert_eq!(lookup(Some(&primary), "k", &none), Some((hash, 7)));
        assert_eq!(lookup(Some(&primary), "other", &none), None);
        assert!(!primary.exists(), "a base hit writes nothing");
        // named as the primary too, it is still the base, and written by none
        put(&base.join("revs"), "new", &hash, 7);
        assert_eq!(lookup(Some(&base.join("revs")), "new", &none), None);
        assert_eq!(
            lookup(Some(&base.join("revs")), "k", &none),
            Some((hash, 7))
        );

        // the base's record is validated where it was read, and never renewed
        let trace = Trace::enabled();
        assert_eq!(lookup(Some(&primary), "k", &trace), Some((hash, 7)));
        let mut obs = trace.take();
        assert!(matches!(obs.as_slice(), [Obs::RevMapping { .. }]));
        let record = base.join("revs").join(file_name("k"));
        let old = SystemTime::UNIX_EPOCH;
        File::options()
            .write(true)
            .open(&record)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(validate::validate(&mut obs, 1).is_ok());
        assert_eq!(fs::metadata(&record).unwrap().modified().unwrap(), old);
    }

    /// A read-only run reads the primary's record and renews nothing.
    #[test]
    fn a_read_only_run_renews_no_revision() {
        let d = tempdir().unwrap();
        let session = Session::with_env(Env::isolated());
        let _entered = session.enter();
        let _ = session.settings();
        session.set_cache_dir(d.path().to_str().unwrap());
        let dir = dir(None).unwrap();
        let hash = parse_nar_hash(HASH).unwrap();
        put(&dir, "k", &hash, 7);
        session.set_cache_read_only();
        let record = dir.join(file_name("k"));
        let old = SystemTime::UNIX_EPOCH;
        File::options()
            .write(true)
            .open(&record)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let trace = Trace::enabled();
        assert_eq!(get(&dir, "k", &trace), Some((hash, 7)));
        let mut obs = trace.take();
        assert!(validate::validate(&mut obs, 1).is_ok());
        assert_eq!(fs::metadata(&record).unwrap().modified().unwrap(), old);
        put(&dir, "other", &hash, 7);
        assert!(!dir.join(file_name("other")).exists());
    }

    #[test]
    fn a_damaged_entry_is_a_miss() {
        let d = tempdir().unwrap();
        put(d.path(), "k", &parse_nar_hash(HASH).unwrap(), 7);
        let path = d.path().join(file_name("k"));
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert_eq!(get(d.path(), "k", &Trace::default()), None);
    }

    #[test]
    fn a_receipt_tracks_the_selected_tree_and_archive_date() {
        let d = tempdir().unwrap();
        let key = "https://example.org/archive";
        let first = parse_nar_hash(HASH).unwrap();
        let trace = Trace::enabled();
        put(d.path(), key, &first, 7);
        assert_eq!(get(d.path(), key, &trace), Some((first, 7)));
        let obs = trace.take();
        let [
            Obs::RevMapping {
                key: id,
                size,
                hash,
            },
        ] = obs.as_slice()
        else {
            panic!("missing revision observation")
        };
        let valid = || matching(d.path(), id, *size, hash).is_some();
        assert!(valid());
        put(d.path(), key, &first, 9);
        assert!(!valid());
        let other = hash_bytes(HashAlgo::Sha256, b"other");
        put(d.path(), key, &other, 7);
        assert!(!valid());
        let path = d.path().join(file_name(key));
        put(d.path(), key, &first, 7);
        assert!(valid());
        let mut corrupt = fs::read(&path).unwrap();
        *corrupt.last_mut().unwrap() ^= 1;
        fs::write(&path, corrupt).unwrap();
        assert!(!valid());
        fs::remove_file(path).unwrap();
        assert!(!valid());
    }

    #[test]
    fn only_a_valid_readset_renews_the_selected_revision() {
        let d = tempdir().unwrap();
        let session = Session::new();
        let _entered = session.enter();
        session.set_cache_dir(d.path().to_str().unwrap());
        let dir = dir(None).unwrap();
        let key = "https://example.org/archive";
        let hash = parse_nar_hash(HASH).unwrap();
        put(&dir, key, &hash, 7);
        let trace = Trace::enabled();
        get(&dir, key, &trace).unwrap();
        let mut obs = trace.take();
        assert_eq!(
            wire::decode_readset(&wire::encode_readset(&obs)),
            Some(obs.clone())
        );

        let path = dir.join(file_name(key));
        let old = SystemTime::UNIX_EPOCH;
        let age = || {
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(old)
                .unwrap()
        };
        let mtime = || fs::metadata(&path).unwrap().modified().unwrap();
        age();
        obs.push(Obs::Stat {
            path: path_to_internal(&d.path().join("missing")),
            follow: true,
            kind: Kind::Regular,
        });
        assert!(validate::validate(&mut obs, 1).is_err());
        assert_eq!(mtime(), old);
        obs.pop();
        assert!(validate::validate(&mut obs, 1).is_ok());
        assert!(mtime() > old);

        // A rebound mapping cannot be renewed using the original observation.
        put(&dir, key, &hash, 8);
        age();
        assert!(validate::validate(&mut obs, 1).is_err());
        assert_eq!(mtime(), old);
    }
}
