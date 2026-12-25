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

/// The file's age is the answer's age, so a read never touches it.
pub fn get(dir: &Path, url: &str, ttl: Duration) -> Option<String> {
    let limit = 64 + cachefs::SUM as u64;
    let (_, md, bytes) = keyed::read(dir, &keyed::file_name(url), limit)?;

    if md.modified().ok()?.elapsed().ok()? >= ttl {
        return None;
    }
    let rev = keyed::checked(url, &bytes)?;
    flakeref::is_rev(rev).then(|| rev.to_string())
}

/// Errors are ignored: a missing entry only means another request.
pub fn put(dir: &Path, url: &str, rev: &str) {
    keyed::write_checked(dir, url, rev);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const REV: &str = "264a6e8b00000000000000000000000000000000";

    #[test]
    fn an_answer_is_kept_for_the_ttl_only() {
        let d = tempdir().unwrap();
        put(d.path(), "https://x/commits/main", REV);
        let hour = Duration::from_secs(3600);
        assert_eq!(
            get(d.path(), "https://x/commits/main", hour).as_deref(),
            Some(REV)
        );
        assert_eq!(
            get(d.path(), "https://x/commits/main", Duration::ZERO),
            None
        );
        assert_eq!(get(d.path(), "https://x/commits/other", hour), None);
    }

    #[test]
    fn a_sha256_rev_is_kept() {
        let d = tempdir().unwrap();
        let rev = "a".repeat(64);
        put(d.path(), "u", &rev);

        assert_eq!(get(d.path(), "u", Duration::from_secs(3600)), Some(rev));
    }

    #[test]
    fn an_entry_that_is_not_a_rev_is_ignored() {
        let d = tempdir().unwrap();
        put(d.path(), "u", "main");
        assert_eq!(get(d.path(), "u", Duration::from_secs(3600)), None);
    }
}
