//! The commit a forge said a reference names, kept for `tarball-ttl`, as
//! Nix's fetcher cache does. One file per API URL under
//! `<cache root>/refs/`, named by the sha256 of the URL.
//!
//! Like `revs`, entries are not verified.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::keyed;
use crate::cachefs;
use crate::flake::flakeref;

pub fn dir(cache_dir: Option<&str>) -> Option<PathBuf> {
    Some(cachefs::root(cache_dir)?.join("refs"))
}

/// The answer for `url` younger than `ttl` in the primary `dir`, else in the
/// base's `refs/` (`keyed::layers`). The file's age is the answer's age, so a
/// read never touches it.
pub fn lookup(dir: Option<&Path>, url: &str, ttl: Duration) -> Option<String> {
    keyed::layers(dir, "refs")
        .iter()
        .find_map(|layer| get(&layer.dir, url, ttl, layer.trusted))
}

fn get(dir: &Path, url: &str, ttl: Duration, trusted: bool) -> Option<String> {
    let (_, md, bytes) = keyed::read(dir, &keyed::file_name(url), 64, trusted)?;
    if md.modified().ok()?.elapsed().ok()? >= ttl {
        return None;
    }
    let rev = keyed::checked(url, &bytes)?;
    flakeref::is_rev(rev).then(|| rev.to_string())
}

/// Errors are ignored: a missing entry only means another request. A
/// read-only cache, or a `dir` in the base, keeps nothing (`keyed::write`).
pub fn put(dir: &Path, url: &str, rev: &str) {
    keyed::write_checked(dir, url, rev);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
    #[cfg(unix)]
    use crate::sys::fs::symlink;
    #[cfg(unix)]
    use std::fs;
    use tempfile::tempdir;

    const REV: &str = "264a6e8b00000000000000000000000000000000";

    #[test]
    fn an_answer_is_kept_for_the_ttl_only() {
        let d = tempdir().unwrap();
        put(d.path(), "https://x/commits/main", REV);
        let hour = Duration::from_secs(3600);
        assert_eq!(
            get(d.path(), "https://x/commits/main", hour, true).as_deref(),
            Some(REV)
        );
        assert_eq!(
            get(d.path(), "https://x/commits/main", Duration::ZERO, true),
            None
        );
        assert_eq!(get(d.path(), "https://x/commits/other", hour, true), None);
    }

    #[test]
    fn an_entry_that_is_not_a_rev_is_ignored() {
        let d = tempdir().unwrap();
        put(d.path(), "u", "main");
        assert_eq!(get(d.path(), "u", Duration::from_secs(3600), true), None);
    }

    #[test]
    fn the_base_answers_and_a_read_only_run_keeps_nothing() {
        let (d, base) = (tempdir().unwrap(), tempdir().unwrap());
        let s = Session::new();
        s.set_cache_base_dir(base.path().to_str().unwrap());
        let _entered = s.enter();
        let hour = Duration::from_secs(3600);
        let refs = base.path().join("refs");
        put(&refs, "u", REV);
        assert!(!refs.exists(), "the base was written");
        // as the run that made the base wrote it
        let sum = cachefs::checksum("u", &[REV.as_bytes()]);
        cachefs::create_dir(&refs).unwrap();
        cachefs::write_atomic(&refs, &keyed::file_name("u"), &[REV.as_bytes(), &sum]).unwrap();
        let primary = d.path().join("refs");
        assert_eq!(lookup(Some(&primary), "u", hour).as_deref(), Some(REV));
        s.set_cache_read_only();
        put(&primary, "v", REV);
        assert!(!primary.exists(), "a read-only run kept an answer");
    }

    /// A primary `refs/` that links to the base's is the base: read as it,
    /// and never written through.
    #[cfg(unix)]
    #[test]
    fn a_primary_that_links_to_the_base_is_not_written() {
        let (d, base) = (tempdir().unwrap(), tempdir().unwrap());
        let s = Session::new();
        s.set_cache_base_dir(base.path().to_str().unwrap());
        let _entered = s.enter();
        let refs = base.path().join("refs");
        cachefs::create_dir(&refs).unwrap();
        let primary = d.path().join("refs");
        symlink(&refs, &primary).unwrap();
        put(&primary, "u", REV);
        assert_eq!(
            fs::read_dir(&refs).unwrap().count(),
            0,
            "the base was written"
        );
    }
}
