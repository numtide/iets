//! Checks a recorded read set against the world, on a few threads. Any
//! mismatch is a miss. Stat-only checks come first; a file whose stat
//! changed is rehashed and accepted when its content did not.

use crate::sys::{self, OsStrExt};
use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::{fs, thread};

use super::{
    Digest32, DirBuf, Kind, Obs, UNTRUSTED_MTIME, UNTRUSTED_TREE, cmd_hash, dir_hash, env_hash,
    hash_to_digest, link_target, mtime_ns, references_digest, run_query, stable_before,
    stamped_file_obs, stat_metadata, tree_fingerprint_with, tree_rehash_with,
};
#[cfg(test)]
use super::{dir_listing_hash, read_dir_kinds};
use crate::cachefs;
use crate::session::Session;
use crate::source::{revs, scm};
use crate::store::hash::{HashAlgo, Hasher};
use crate::store::locate::ReferenceQuery;
use crate::{session, treestore};

#[derive(Debug, Default)]
pub struct Report {
    pub entries: usize,
    /// Files and trees rehashed after their metadata or filtered directory listing changed.
    pub rehashed: usize,
    /// Entries whose stat fields were refreshed; the read set should be rewritten.
    pub refreshed: usize,
}

/// The lowest-indexed observation that no longer holds, and why. The read
/// set has one order, so one change always names the same observation,
/// whichever thread saw it (docs/reference/errors.md, `cache-invalidated`).
#[derive(Debug)]
pub struct Mismatch(pub String);

enum Outcome {
    Same,
    // Renew this mapping only when the rest of the command read set also matches.
    Touch,
    /// Content still matches; the entry's stat fields are stale.
    Refresh(Obs),
    Changed(String),
}

/// A recorded path as the user's system writes it.
fn lossy(p: &[u8]) -> String {
    sys::native_path(p).to_string_lossy().into_owned()
}

/// Why a path no longer reads: it is not there, or it is there and the read
/// failed. The message says which, because the two need different fixes.
fn unreadable(path: &[u8], e: &io::Error) -> Outcome {
    let what = if e.kind() == ErrorKind::NotFound {
        "is gone"
    } else {
        "cannot be read"
    };
    Outcome::Changed(format!("{} {what}", lossy(path)))
}

/// A kind as the invalidation message names it.
fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Missing => "missing",
        Kind::Regular => "a regular file",
        Kind::Directory => "a directory",
        Kind::Symlink => "a symbolic link",
        Kind::Other => "another kind of file",
    }
}

fn open_for_rehash(path: &Path, follow: bool) -> io::Result<fs::File> {
    if follow {
        sys::fs::open_nonblocking(path)
    } else {
        sys::fs::no_follow_no_block(fs::File::options().read(true)).open(path)
    }
}

/// Refresh only from the open file that furnished the digest. Its name can
/// be replaced between the initial stat and open.
fn rehash_file(
    path: &[u8],
    mut file: &fs::File,
    size: u64,
    expected: Digest32,
    follow: bool,
    stable_before: i64,
) -> io::Result<Option<Obs>> {
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != size {
        return Ok(None);
    }
    let stamp = sys::fs::opened_stamp(file, &meta)?;
    let mut h = Hasher::new(HashAlgo::Sha256);
    if io::copy(&mut file, &mut h)? != size || hash_to_digest(&h.finish()) != expected {
        return Ok(None);
    }
    Ok(Some(stamped_file_obs(
        path,
        &meta,
        expected,
        Some(stamp),
        follow,
        stable_before,
    )))
}

/// On Unix an exact wire spelling proves membership. A wire-order miss
/// still needs native Path equality (and stored records may be unsorted).
fn membership(paths: Option<&[Vec<u8>]>) -> impl FnMut(&Path) -> bool + '_ {
    let mut next = 0;
    let mut fallback = None;
    move |p| {
        let Some(paths) = paths else { return true };
        if cfg!(unix) {
            let bytes = p.as_os_str().as_bytes();
            if paths.get(next).is_some_and(|v| v.as_slice() == bytes) {
                next += 1;
                return true;
            }
            let i = paths.partition_point(|v| v.as_slice() < bytes);
            if paths.get(i).is_some_and(|v| v.as_slice() == bytes) {
                next = i + 1;
                return true;
            }
        }
        fallback
            .get_or_insert_with(|| {
                paths
                    .iter()
                    .map(|v| sys::native_path(v))
                    .collect::<HashSet<_>>()
            })
            .contains(p)
    }
}

fn check(
    o: &Obs,
    rehashed: &AtomicUsize,
    dirs: &mut DirBuf,
    stable_before: i64,
    refs: &mut ReferenceQuery<'_>,
) -> Outcome {
    match o {
        Obs::File {
            path,
            follow,
            size,
            mtime_ns: mt,
            ctime_ns: ct,
            dev,
            ino,
            hash,
        } => {
            let at = sys::native_path(path);
            if !follow && !cfg!(unix) {
                return Outcome::Changed(format!("{} needs regular-file validation", lossy(path)));
            }
            let m = match stat_metadata(&at, *follow) {
                Ok(m) => m,
                // The original non-following stat counts a missing ancestor
                // or an ancestor that is no longer a directory as absence.
                Err(e) if !follow && e.kind() == ErrorKind::NotADirectory => {
                    return Outcome::Changed(format!("{} is gone", lossy(path)));
                }
                Err(e) => return unreadable(path, &e),
            };
            if !m.is_file() {
                return Outcome::Changed(format!(
                    "{} is now {}, not a regular file",
                    lossy(path),
                    kind_name(Kind::of(&Ok(m)))
                ));
            }
            // A sized reader would see a different prefix even if a full read hashes the same.
            if m.len() != *size {
                return Outcome::Changed(format!("{} changed", lossy(path)));
            }
            if *mt != UNTRUSTED_MTIME
                && mtime_ns(&m) == *mt
                && sys::fs::followed_stamp(&at, &m).ok() == Some(((*dev, *ino), *ct))
            {
                return Outcome::Same;
            }
            rehashed.fetch_add(1, Ordering::Relaxed);
            match open_for_rehash(&at, *follow)
                .and_then(|f| rehash_file(path, &f, *size, *hash, *follow, stable_before))
            {
                Ok(Some(current)) if current == *o => Outcome::Same,
                Ok(Some(current)) => Outcome::Refresh(current),
                Ok(None) => Outcome::Changed(format!("{} changed", lossy(path))),
                Err(e) => unreadable(path, &e),
            }
        }
        Obs::Dir { path, hash } => match dir_hash(&sys::native_path(path), dirs) {
            Ok(now) => {
                if now == *hash {
                    Outcome::Same
                } else {
                    Outcome::Changed(format!("directory {} has different entries", lossy(path)))
                }
            }
            Err(e) => unreadable(path, &e),
        },
        Obs::Stat { path, follow, kind } => {
            let now = match Kind::observed(&stat_metadata(&sys::native_path(path), *follow)) {
                Ok(kind) => kind,
                Err(e) => return unreadable(path, e),
            };
            match (now, *kind) {
                (now, was) if now == was => Outcome::Same,
                (Kind::Missing, _) => Outcome::Changed(format!("{} is gone", lossy(path))),
                (_, Kind::Missing) => Outcome::Changed(format!("{} now exists", lossy(path))),
                (now, was) => Outcome::Changed(format!(
                    "{} is now {}, not {}",
                    lossy(path),
                    kind_name(now),
                    kind_name(was)
                )),
            }
        }
        Obs::Tree {
            root,
            nar_hash,
            stat_hash,
            filtered,
            newest,
        } => {
            let mut accept = membership(filtered.as_ref().map(|f| f.accepted.as_slice()));
            let root_p = sys::native_path(root);
            let expected_seen = filtered.as_ref().and_then(|f| f.seen_hash);
            if *stat_hash != UNTRUSTED_TREE {
                match tree_fingerprint_with(&root_p, &mut accept, expected_seen.is_some()) {
                    Ok((sh, seen))
                        if sh == *stat_hash && expected_seen.is_none_or(|s| s == seen) =>
                    {
                        return Outcome::Same;
                    }
                    Ok(_) => {}
                    Err(e) => return unreadable(root, &e),
                }
            }
            rehashed.fetch_add(1, Ordering::Relaxed);
            let (nar, seen, sh, now) =
                match tree_rehash_with(&root_p, &mut accept, Some(stable_before)) {
                    Ok(t) => t,
                    Err(e) => return unreadable(root, &e),
                };
            if nar != *nar_hash || expected_seen.is_some_and(|s| s != seen) {
                return Outcome::Changed(format!("source tree {} changed", lossy(root)));
            }
            if newest.is_some_and(|n| n != now) {
                return Outcome::Changed(format!(
                    "source tree {} has another modification time",
                    lossy(root)
                ));
            }
            if sh == *stat_hash {
                return Outcome::Same;
            }
            Outcome::Refresh(Obs::Tree {
                root: root.clone(),
                nar_hash: *nar_hash,
                stat_hash: sh,
                filtered: filtered.clone(),
                newest: *newest,
            })
        }
        Obs::Canon { path, target } => {
            let now = sys::fs::canonicalize(&sys::native_path(path))
                .ok()
                .map(|p| p.as_os_str().as_bytes().to_vec());
            if now == *target {
                Outcome::Same
            } else {
                Outcome::Changed(format!("{} resolves to a different path", lossy(path)))
            }
        }
        Obs::ReadLink { .. } => Outcome::Same, // checked before following any path below
        Obs::Env { name, value } => {
            let now = env_hash(name);
            let what = match (&now, value) {
                _ if now == *value => return Outcome::Same,
                (Some(_), None) => "is now set",
                (None, Some(_)) => "is no longer set",
                _ => "changed",
            };
            Outcome::Changed(format!("environment variable ${} {what}", lossy(name)))
        }
        Obs::Cmd { dir, query, hash } => match run_query(&sys::native_path(dir), *query) {
            Ok((status, out)) if cmd_hash(status, &out) == *hash => Outcome::Same,
            _ => Outcome::Changed(format!(
                "the output of `{}` in {} changed",
                query.argv().join(" "),
                lossy(dir)
            )),
        },
        Obs::RevMapping { key, size, hash } => {
            match revs::dir(None).and_then(|d| revs::matching(&d, key, *size, hash)) {
                Some((_, md)) if cachefs::touch_due(md.modified().ok()) => Outcome::Touch,
                Some(_) => Outcome::Same,
                None => Outcome::Changed("archive revision mapping changed".into()),
            }
        }
        Obs::StoreReferences { path, hash } => {
            if refs.with(path, references_digest) == Some(*hash) {
                Outcome::Same
            } else {
                Outcome::Changed(format!(
                    "store references for {path} changed or are unavailable"
                ))
            }
        }
        // One `stat` per entry, no bytes: the name is the content address, so an
        // entry that is still there still holds what the run read.
        Obs::Input { entry, version } => {
            if treestore::has(entry, *version) {
                Outcome::Same
            } else {
                Outcome::Changed(format!("input store entry {} is gone", lossy(entry)))
            }
        }
    }
}

/// Check the pure resolver's route before a content reader can follow a
/// changed path outside the project. A link's own target needs no following.
fn validate_links(obs: &[Obs]) -> Result<(), Mismatch> {
    for o in obs {
        if let Obs::ReadLink { path, target } = o {
            match link_target(path) {
                Ok(now) if now == *target => {}
                Ok(_) => {
                    return Err(Mismatch(format!(
                        "{} has a different symlink target",
                        lossy(path)
                    )));
                }
                Err(e) => return Err(Mismatch(format!("{} cannot be read: {e}", lossy(path)))),
            }
        }
    }
    Ok(())
}

/// Validates every observation on `threads` threads. On success the
/// refreshed entries are written back into `obs`.
/// Path authority is checked first. Within each pass the [`Mismatch`] names
/// the lowest-indexed observation that failed, so one
/// change always names the same thing. The threads still stop at the first
/// failure: every index below it was already handed out, and a thread finishes
/// the check it started, so the lowest failing index is among the ones seen.
pub fn validate(obs: &mut [Obs], threads: usize) -> Result<Report, Mismatch> {
    validate_with_cutoff(obs, threads, stable_before())
}

fn validate_with_cutoff(
    obs: &mut [Obs],
    threads: usize,
    stable_before: i64,
) -> Result<Report, Mismatch> {
    validate_links(obs)?;
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let rehashed = AtomicUsize::new(0);
    let first: Mutex<Option<(usize, String)>> = Mutex::new(None);
    let touches = Mutex::new(Vec::new());
    let refreshes: Mutex<Vec<(usize, Obs)>> = Mutex::new(Vec::new());
    let threads = threads.clamp(1, obs.len().max(1));
    let session = Session::current();
    thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(session::bind(|| {
                let mut mine = Vec::new();
                let mut dirs = DirBuf::default();
                let mut refs = ReferenceQuery::new(&session);
                loop {
                    if failed.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= obs.len() {
                        break;
                    }
                    match check(&obs[i], &rehashed, &mut dirs, stable_before, &mut refs) {
                        Outcome::Same => {}
                        Outcome::Touch => touches.lock().unwrap().push(i),
                        Outcome::Refresh(o) => mine.push((i, o)),
                        Outcome::Changed(why) => {
                            let why = scm::changed(&obs[i]).unwrap_or(why);
                            failed.store(true, Ordering::Relaxed);
                            let mut lowest = first.lock().unwrap();
                            if lowest.as_ref().is_none_or(|(j, _)| i < *j) {
                                *lowest = Some((i, why));
                            }
                            drop(lowest);
                            break;
                        }
                    }
                }
                refreshes.lock().unwrap().extend(mine);
            }));
        }
    });
    if failed.load(Ordering::Relaxed) {
        let why = first.into_inner().unwrap().map(|(_, w)| w);
        return Err(Mismatch(why.unwrap_or_default()));
    }
    // Reopen an aged mapping only after accepting the read set. Holding every
    // mapping open across validation can exhaust the process descriptor limit.
    for i in touches.into_inner().unwrap() {
        if let Obs::RevMapping { key, size, hash } = &obs[i]
            && let Some(dir) = revs::dir(None)
            && let Some((file, md)) = revs::matching(&dir, key, *size, hash)
        {
            cachefs::touch_open(&file, md.modified().ok());
        }
    }
    let refreshes = refreshes.into_inner().unwrap();
    let refreshed = refreshes.len();
    for (i, o) in refreshes {
        obs[i] = o;
    }
    Ok(Report {
        entries: obs.len(),
        rehashed: rehashed.into_inner(),
        refreshed,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{Filtered, Trace, TreeFp, file_obs, sha256, tree_fingerprint, tree_rehash};
    use super::*;
    use crate::store::nar;
    use crate::store::path::StorePath;
    #[cfg(unix)]
    use crate::sys::fs::symlink;
    use crate::sys::fs::{ctime_ns, file_id};
    use std::path::PathBuf;
    use tempfile::tempdir;

    use std::collections::BTreeSet;
    use std::time::{self, Duration, SystemTime};

    #[cfg(unix)]
    #[test]
    fn a_combined_file_cannot_follow_a_replacement_link_on_rehash() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("source");
        fs::write(&path, b"42").unwrap();
        fs::rename(&path, dir.path().join("target")).unwrap();
        symlink("target", &path).unwrap();
        assert!(open_for_rehash(&path, false).is_err());
    }

    #[test]
    fn membership_preserves_native_path_equality_after_misses() {
        let paths = ["z", "a/./b", "a/b", "z/", "q", "a/c"].map(|p| p.as_bytes().to_vec());
        let reference: HashSet<_> = paths.iter().map(|p| sys::path_from_internal(p)).collect();
        let mut accept = membership(Some(&paths));
        for q in [
            "z", "a//b", "missing", "z/", "a/c", "a/b/", "q", "a", "./z", "z",
        ] {
            assert_eq!(
                accept(Path::new(q)),
                reference.contains(Path::new(q)),
                "{q}"
            );
        }
        assert!(membership(None)(Path::new("q")));
        assert!(!membership(Some(&[]))(Path::new("q")));
    }

    /// Windows lets only a handle opened for writing change the times.
    fn open_rw(p: &Path) -> fs::File {
        fs::OpenOptions::new().write(true).open(p).unwrap()
    }

    #[test]
    fn a_filtered_tree_checks_offered_names_when_its_stat_matches() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let accepted = HashSet::new();
        fs::write(root.join("before"), b"").unwrap();
        let (_, seen) = tree_fingerprint(root, Some(&accepted)).unwrap();
        fs::rename(root.join("before"), root.join("after")).unwrap();

        // A directory can change names without changing its metadata (e.g.
        // procfs). Use the current stat to exercise that case on any filesystem.
        let (nar, _, stat, _) = tree_rehash(root, Some(&accepted)).unwrap();
        let root = sys::path_to_internal(root);
        let expected = format!("source tree {} changed", lossy(&root));
        let mut obs = [Obs::Tree {
            root,
            nar_hash: nar,
            stat_hash: stat,
            filtered: Some(Filtered {
                seen_hash: Some(seen),
                accepted: Vec::new(),
            }),
            newest: None,
        }];
        assert_eq!(validate(&mut obs, 1).unwrap_err().0, expected);
    }

    #[test]
    fn a_racy_regular_file_in_a_nar_needs_a_content_check() {
        let dir = tempdir().unwrap();
        let leaf = dir.path().join("leaf");
        let fixed = time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let write = |bytes| {
            fs::write(&leaf, bytes).unwrap();
            open_rw(&leaf).set_modified(fixed).unwrap();
        };
        let record = |root: &Path, accepted: Option<&HashSet<PathBuf>>, external| {
            let trace = Trace::enabled();
            let mut fp = TreeFp::with_cutoff(root, i64::MIN).unwrap();
            let mut select = |p: &Path, kind| {
                let keep = accepted.is_none_or(|set| set.contains(p));
                fp.entry(p, kind, keep);
                keep
            };
            let (nar, _) = nar::nar_hash_filtered(root, HashAlgo::Sha256, &mut select).unwrap();
            let hash = hash_to_digest(&nar);
            if external {
                trace.tree_external(root, hash, accepted.unwrap(), Some(fp));
            } else {
                trace.tree(root, hash, accepted, Some(fp));
            }
            trace.take()
        };

        for root in [dir.path(), leaf.as_path()] {
            write(b"AAAA");
            let mut obs = record(root, None, false);
            let r = validate_with_cutoff(&mut obs, 1, i64::MIN).unwrap();
            assert_eq!((r.rehashed, r.refreshed), (1, 0));
            let mut promoted = obs.clone();
            let r = validate_with_cutoff(&mut promoted, 1, i64::MAX).unwrap();
            if ctime_ns(&leaf, &fs::metadata(&leaf).unwrap()) != 0 {
                assert_eq!((r.rehashed, r.refreshed), (1, 1));
                assert_eq!(validate(&mut promoted, 1).unwrap().rehashed, 0);
            }
            write(b"BBBB");
            assert!(validate(&mut obs, 1).is_err());
        }

        // Metadata collected after the dump cannot attest to the old bytes.
        let old_nar = nar::nar_hash(dir.path()).unwrap();
        write(b"next");
        let trace = Trace::enabled();
        trace.tree(dir.path(), hash_to_digest(&old_nar), None, None);
        assert!(validate(&mut trace.take(), 1).is_err());

        // Excluded bytes never enter the NAR. New offers still matter to a Nix
        // filter, while an external set names exactly which paths to include.
        let excluded = HashSet::new();
        let mut filtered = record(dir.path(), Some(&excluded), false);
        let mut external = record(dir.path(), Some(&excluded), true);
        let Obs::Tree { stat_hash, .. } = &filtered[0] else {
            panic!("expected a tree observation")
        };
        assert_ne!(stat_hash, &super::UNTRUSTED_TREE);
        write(b"CCCC");
        assert!(validate(&mut filtered, 1).is_ok());
        fs::write(dir.path().join("new"), b"").unwrap();
        assert!(validate(&mut filtered, 1).is_err());
        assert!(validate(&mut external, 1).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_proc_stream_and_a_sized_read_observe_different_bytes() {
        let proc = Path::new("/proc/version");
        let Ok(bytes) = fs::read(proc) else { return };
        if bytes.len() as u64 <= fs::metadata(proc).unwrap().len() {
            return;
        }
        let dir = tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, &bytes).unwrap();
        let trace = Trace::enabled();
        assert_eq!(trace.read_file(&path).unwrap(), bytes);
        let mut obs = trace.take();

        fs::remove_file(&path).unwrap();
        symlink(proc, &path).unwrap();
        assert!(validate(&mut obs, 1).is_err());

        assert_eq!(trace.read_file(&path).unwrap(), bytes);
        assert!(!trace.is_cacheable());
    }

    /// A rewrite of the same size in the same timestamp tick leaves the stat
    /// as it was, so a file that fresh is hashed again.
    #[test]
    fn a_file_written_just_now_is_rehashed() {
        let trace = Trace::enabled();
        let cutoff = stable_before();
        let d = tempdir().unwrap();
        let f = d.path().join("a.nix");
        fs::write(&f, b"1").unwrap();
        trace.read_file(&f).unwrap();
        let mut obs = trace.take();
        let r = validate_with_cutoff(&mut obs, 2, cutoff).unwrap();
        assert_eq!((r.rehashed, r.refreshed), (1, 0));

        let ahead = SystemTime::now() + Duration::from_secs(60);
        open_rw(&f).set_modified(ahead).unwrap();
        trace.read_file(&f).unwrap();
        let mut obs = trace.take();
        let r = validate(&mut obs, 2).unwrap();
        assert_eq!(r.rehashed, 1, "a future mtime is not trusted either");
    }

    #[test]
    fn file_touch_through_a_symlink_refreshes_once() {
        let d = tempdir().unwrap();
        let target = d.path().join("target");
        fs::write(&target, b"1").unwrap();
        let f = d.path().join("a.nix");
        sys::fs::symlink("target", &f).unwrap();
        let earlier = SystemTime::now() - Duration::from_secs(60);
        open_rw(&f).set_modified(earlier).unwrap();
        let m = fs::metadata(&f).unwrap();
        let p = f.as_os_str().as_bytes().to_vec();
        let mut obs = vec![file_obs(&p, &m, sha256(b"1"))];
        // A later validation rehashes the previously untrusted observation
        // and promotes it only after both timestamps are old.
        let r = validate_with_cutoff(&mut obs, 2, i64::MAX).unwrap();
        assert_eq!((r.rehashed, r.refreshed), (1, 1));
        let r = validate(&mut obs, 2).unwrap();
        assert_eq!((r.rehashed, r.refreshed), (0, 0));

        // same content, new mtime: rehash once, refresh
        let later = SystemTime::now() - Duration::from_secs(30);
        open_rw(&f).set_modified(later).unwrap();
        let r = validate_with_cutoff(&mut obs, 2, i64::MAX).unwrap();
        assert_eq!((r.rehashed, r.refreshed), (1, 1));
        let r = validate(&mut obs, 2).unwrap();
        assert_eq!((r.rehashed, r.refreshed), (0, 0));

        fs::write(&f, b"2").unwrap();
        assert!(validate(&mut obs, 2).is_err());
    }

    #[test]
    fn a_rehash_keeps_the_open_files_identity_after_a_replacement() {
        let d = tempdir().unwrap();
        let p = d.path().join("value");
        let mtime = SystemTime::now() - Duration::from_secs(60);
        fs::write(&p, b"A").unwrap();
        open_rw(&p).set_modified(mtime).unwrap();
        let opened = fs::File::open(&p).unwrap();
        fs::rename(&p, d.path().join("saved")).unwrap();
        fs::write(&p, b"B").unwrap();
        open_rw(&p).set_modified(mtime).unwrap();
        let path = p.as_os_str().as_bytes();
        let supplied = file_obs(path, &p.metadata().unwrap(), sha256(b"A"));
        assert!(validate(&mut [supplied], 1).is_err());

        let refreshed = rehash_file(path, &opened, 1, sha256(b"A"), true, i64::MAX)
            .unwrap()
            .unwrap();
        assert!(validate(&mut [refreshed], 1).is_err());

        let trace = Trace::enabled();
        let mut opened = opened;
        io::Seek::rewind(&mut opened).unwrap();
        assert_eq!(
            trace
                .read_open_file(&p, &opened, &opened.metadata().unwrap())
                .unwrap(),
            b"A"
        );
        assert!(validate(&mut trace.take(), 1).is_err());
    }

    /// The recorder reads a native path.
    /// The validator must read back what the recorder stored.
    #[test]
    fn what_a_native_path_records_validates() {
        let d = tempdir().unwrap();
        let f = d.path().join("flake.nix");
        fs::write(&f, b"1").unwrap();
        open_rw(&f)
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        let trace = Trace::enabled();
        assert_eq!(trace.read_file(&f).unwrap(), b"1");
        trace.stat_now(d.path().join("missing").as_os_str().as_bytes(), true);
        let mut obs = trace.take();
        assert_eq!(obs.len(), 2);
        validate(&mut obs, 2).unwrap();
        fs::write(&f, b"22").unwrap();
        assert!(validate(&mut obs, 2).is_err());
    }

    /// The evaluator records the resolved path from `sys::fs::canonicalize`.
    /// The validator must resolve to the same form, which on Windows has no
    /// `\\?\` prefix.
    #[test]
    fn a_resolved_path_validates_as_the_same() {
        let d = tempdir().unwrap();
        let f = d.path().join("a.nix");
        fs::write(&f, b"1").unwrap();
        let resolved = sys::fs::canonicalize(&f).unwrap();
        let trace = Trace::enabled();
        trace.canon(&sys::path_to_internal(&f), Some(&resolved));
        let mut obs = trace.take();
        assert_eq!(obs.len(), 1);
        assert!(validate(&mut obs, 2).is_ok());
    }

    /// `cp -p` over a file of the same length keeps the size, the mtime and
    /// the inode, and only `ctime` says the bytes are new.
    #[test]
    fn a_copy_in_place_that_keeps_the_stat_still_misses() {
        let d = tempdir().unwrap();
        let f = d.path().join("a.nix");
        let trace = Trace::enabled();
        fs::write(&f, b"AAAA").unwrap();
        let fixed = time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        open_rw(&f).set_modified(fixed).unwrap();
        let m = fs::metadata(&f).unwrap();
        trace.read_file(&f).unwrap();
        let mut obs = trace.take();
        assert_eq!(
            validate(&mut obs, 1).unwrap().rehashed,
            1,
            "a preserved mtime does not age the ctime"
        );

        let mut bytes = fs::File::create(&f).unwrap();
        io::Write::write_all(&mut bytes, b"BBBB").unwrap();
        drop(bytes);
        open_rw(&f).set_modified(fixed).unwrap();
        let now = fs::metadata(&f).unwrap();
        assert_eq!(
            (now.len(), mtime_ns(&now), file_id(&f, &now).1),
            (m.len(), mtime_ns(&m), file_id(&f, &m).1),
            "size, mtime and inode are the ones the entry holds"
        );
        assert!(validate(&mut obs, 1).is_err(), "and the content changed");
    }

    #[test]
    fn dir_stat_env_checks() {
        let d = tempdir().unwrap();
        fs::write(d.path().join("x"), b"").unwrap();
        let p = d.path().as_os_str().as_bytes().to_vec();
        let mut entries = read_dir_kinds(d.path()).unwrap();
        let mut obs = vec![
            Obs::Dir {
                path: p.clone(),
                hash: dir_listing_hash(&mut entries),
            },
            Obs::Stat {
                path: p.clone(),
                follow: true,
                kind: Kind::Directory,
            },
            Obs::Env {
                name: b"IETS_TRACE_TEST_UNSET".to_vec(),
                value: None,
            },
        ];
        validate(&mut obs, 3).unwrap();
        fs::write(d.path().join("y"), b"").unwrap();
        assert!(validate(&mut obs, 3).is_err());
    }

    #[test]
    fn the_lowest_failing_observation_is_the_one_reported() {
        let gone = |n: usize| Obs::Stat {
            path: format!("/nonexistent/iets-validate-{n}").into_bytes(),
            follow: true,
            kind: Kind::Regular,
        };
        let here = Obs::Env {
            name: b"IETS_TRACE_TEST_UNSET".to_vec(),
            value: None,
        };
        let mut obs: Vec<Obs> = (0..64)
            .map(|n| if n % 7 == 3 { gone(n) } else { here.clone() })
            .collect();
        for _ in 0..50 {
            let e = validate(&mut obs, 4).expect_err("the missing paths fail");
            assert_eq!(
                e.0,
                format!("{} is gone", lossy(b"/nonexistent/iets-validate-3"))
            );
        }
    }

    /// The store answers, but with other references than the run recorded.
    #[test]
    fn changed_store_references_miss() {
        let session = Session::new();
        let _entered = session.enter();
        let path = StorePath::from_base_name("00000000000000000000000000000000-input").unwrap();
        let dep = StorePath::from_base_name("11111111111111111111111111111111-dep").unwrap();
        let refs = BTreeSet::from([dep]);
        session.references.answer(&path, refs.clone());
        let obs = |refs: BTreeSet<StorePath>| Obs::StoreReferences {
            path: path.clone(),
            hash: references_digest(&refs),
        };
        validate(&mut [obs(refs)], 1).unwrap();
        assert!(validate(&mut [obs(BTreeSet::new())], 1).is_err());
    }
}

// TODO: the tree holds a non-UTF-8 name and a symlink, which Windows cannot make
// without privileges.
#[cfg(all(test, unix))]
mod dir_hash_tests {
    use super::super::{DirBuf, dir_hash, dir_listing_hash, read_dir_kinds};
    use crate::sys::OsStrExt;
    use crate::sys::fs::symlink;
    use std::ffi::OsStr;
    use std::fs;
    use tempfile::tempdir;

    /// The buffered hash must answer exactly what the allocating one does, or
    /// a cache entry written by one generation is unreadable by the next.
    #[test]
    fn dir_hash_agrees_with_dir_listing_hash() {
        let d = tempdir().unwrap();
        // names that exercise the ordering: sorts differ for case, digits,
        // length-prefix collisions and a non-UTF-8 byte
        for n in [
            "b",
            "a",
            "B",
            "A",
            "a-long-one",
            "a0",
            "_0",
            "zz",
            "10",
            "2",
        ] {
            fs::write(d.path().join(n), b"x").unwrap();
        }
        fs::create_dir(d.path().join("adir")).unwrap();
        symlink("a", d.path().join("alink")).unwrap();
        // Some filesystems require UTF-8 names.
        if let Err(e) = fs::write(d.path().join(OsStr::from_bytes(b"non\xffutf8")), b"x") {
            assert_eq!(e.raw_os_error(), Some(libc::EILSEQ), "{e}");
        }

        let mut entries = read_dir_kinds(d.path()).unwrap();
        let want = dir_listing_hash(&mut entries);
        let mut buf = DirBuf::default();
        assert_eq!(dir_hash(d.path(), &mut buf).unwrap(), want);
        // the buffer is reused, so a second directory must not see the first
        let e = tempdir().unwrap();
        let mut none = read_dir_kinds(e.path()).unwrap();
        assert_eq!(
            dir_hash(e.path(), &mut buf).unwrap(),
            dir_listing_hash(&mut none)
        );
        assert_eq!(dir_hash(d.path(), &mut buf).unwrap(), want);
    }
}
