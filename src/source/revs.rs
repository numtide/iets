//! The `narHash` and `lastModified` of archives fetched by `rev` alone, so
//! each is downloaded once. One file per archive under `<cache root>/revs/`,
//! named by the sha256 of its URL.
//!
//! Entries are not verified: anyone who can write the cache directory can
//! change which tree a revision maps to. Nix's fetcher cache is the same.

use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};

use super::keyed::{self, Layer};
use super::parse_nar_hash;
use crate::cachefs;
use crate::store::hash::Hash;
use crate::trace::{Digest32, Obs, Trace, sha256};

pub fn dir(cache_dir: Option<&str>) -> Option<PathBuf> {
    Some(cachefs::root(cache_dir)?.join("revs"))
}

/// The entry for `key` in the primary `dir`, else in the base's `revs/`
/// (`keyed::layers`). Either records what it read, which `trace::validate`
/// checks in the same layers ([`matching_layer`]).
pub fn lookup(dir: Option<&Path>, key: &str, trace: &Trace) -> Option<(Hash, u64)> {
    keyed::layers(dir, "revs")
        .iter()
        .find_map(|layer| get_in(layer, key, trace))
}

fn get_in(layer: &Layer, key: &str, trace: &Trace) -> Option<(Hash, u64)> {
    let id = sha256(key.as_bytes());
    let name = keyed::name(&id);
    let (f, md, bytes) = keyed::read(&layer.dir, &name, cachefs::MAX_ENTRY, layer.trusted)?;
    let found = parse(keyed::checked(key, &bytes)?)?;
    if trace.is_on() {
        trace.record(Obs::RevMapping {
            key: id,
            size: md.len(),
            hash: sha256(&bytes),
        });
    }
    // the sweep goes by when an entry was last used; the base is never touched
    if layer.writable {
        cachefs::touch_open(&f, md.modified().ok());
    }
    Some(found)
}

/// The hash and date a record's text gives.
fn parse(text: &str) -> Option<(Hash, u64)> {
    let (hash, last_modified) = text.split_once(' ')?;
    Some((parse_nar_hash(hash).ok()?, last_modified.parse().ok()?))
}

/// The exact record that passed the URL checksum and supplied the hash and
/// date, with whether this run may renew it, when it is still the record
/// [`lookup`] takes: the first layer's that reads as one decides, so a base's
/// old record does not vouch for a primary's new one.
pub fn matching_layer(
    key: &Digest32,
    size: u64,
    hash: &Digest32,
) -> Option<(File, Metadata, bool)> {
    let layers = keyed::layers(dir(None).as_deref(), "revs");
    matching_in(&layers, key, size, hash)
}

fn matching_in(
    layers: &[Layer],
    key: &Digest32,
    size: u64,
    hash: &Digest32,
) -> Option<(File, Metadata, bool)> {
    let (layer, (f, md, bytes)) = layers.iter().find_map(|l| Some((l, record_in(l, key)?)))?;
    (md.len() == size && sha256(&bytes) == *hash).then_some((f, md, layer.writable))
}

/// The record for `key` in `layer`, when it reads as one: its checksum needs
/// the URL, which the trace keeps only hashed.
fn record_in(layer: &Layer, key: &Digest32) -> Option<(File, Metadata, Vec<u8>)> {
    let (f, md, bytes) = keyed::read(
        &layer.dir,
        &keyed::name(key),
        cachefs::MAX_ENTRY,
        layer.trusted,
    )?;
    let text = bytes.len().checked_sub(cachefs::SUM).map(|n| &bytes[..n])?;
    parse(str::from_utf8(text).ok()?)?;
    Some((f, md, bytes))
}

/// Errors are ignored: a missing entry only means another download.
pub fn put(dir: &Path, key: &str, hash: &Hash, last_modified: u64) {
    keyed::write_checked(dir, key, &format!("{} {last_modified}", hash.to_sri()));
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

    fn get(dir: &Path, key: &str, trace: &Trace) -> Option<(Hash, u64)> {
        lookup(Some(dir), key, trace)
    }

    fn matching(dir: &Path, key: &Digest32, size: u64, hash: &Digest32) -> Option<File> {
        let layer = Layer {
            dir: dir.to_path_buf(),
            trusted: true,
            writable: true,
        };
        matching_in(&[layer], key, size, hash).map(|(f, ..)| f)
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
        let record = base.join("revs").join(keyed::file_name("k"));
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

    /// A record the primary gained since the run read the base's is the one
    /// a lookup takes now, so the base's no longer vouches for that run.
    #[test]
    fn a_new_primary_record_outranks_the_base_one_a_run_read() {
        let d = tempdir().unwrap();
        let base = d.path().join("base");
        let hash = parse_nar_hash(HASH).unwrap();
        {
            let seeding = Session::with_env(Env::isolated());
            let _entered = seeding.enter();
            put(&base.join("revs"), "k", &hash, 7);
        }
        let env = Env::isolated().with([("IETS_CACHE_BASE_DIR", base.to_str().unwrap())]);
        let session = Session::with_env(env);
        let _entered = session.enter();
        session.set_cache_dir(d.path().join("cache").to_str().unwrap());
        let primary = dir(None).unwrap();
        let trace = Trace::enabled();
        assert_eq!(lookup(Some(&primary), "k", &trace), Some((hash, 7)));
        let mut obs = trace.take();
        assert!(validate::validate(&mut obs, 1).is_ok());
        put(&primary, "k", &hash, 8);
        let none = Trace::default();
        assert_eq!(lookup(Some(&primary), "k", &none), Some((hash, 8)));
        assert!(validate::validate(&mut obs, 1).is_err());
        // a record that does not read as one is skipped, as a lookup skips it
        fs::write(primary.join(keyed::file_name("k")), "damaged").unwrap();
        assert_eq!(lookup(Some(&primary), "k", &none), Some((hash, 7)));
        assert!(validate::validate(&mut obs, 1).is_ok());
    }

    /// A read-only run reads the primary's record and renews nothing. On
    /// Windows, where iets cannot tell who may write the record, it reads none.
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
        let record = dir.join(keyed::file_name("k"));
        let old = SystemTime::UNIX_EPOCH;
        File::options()
            .write(true)
            .open(&record)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let trace = Trace::enabled();
        if cfg!(windows) {
            assert_eq!(get(&dir, "k", &trace), None);
        } else {
            assert_eq!(get(&dir, "k", &trace), Some((hash, 7)));
            let mut obs = trace.take();
            assert!(validate::validate(&mut obs, 1).is_ok());
        }
        assert_eq!(fs::metadata(&record).unwrap().modified().unwrap(), old);
        put(&dir, "other", &hash, 7);
        assert!(!dir.join(keyed::file_name("other")).exists());
    }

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

    #[test]
    fn a_damaged_entry_is_a_miss() {
        let d = tempdir().unwrap();
        put(d.path(), "k", &parse_nar_hash(HASH).unwrap(), 7);
        let path = d.path().join(keyed::file_name("k"));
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
        let path = d.path().join(keyed::file_name(key));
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

        let path = dir.join(keyed::file_name(key));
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
