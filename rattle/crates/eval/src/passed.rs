//! The store files that passed the check of `check.rs` in an earlier run, as a sorted file of hashes.
//!
//! Such a file does not change, so another check gives the same answer. A cache that is lost, damaged or cannot be written
//! only costs time.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

/// All that decides whether a text passes, so that another check has another cache.
const SOURCES: [&str; 12] = [
    include_str!("check.rs"),
    include_str!("exact.rs"),
    include_str!("grammar.rs"),
    include_str!("lanes_scan.rt"),
    include_str!("lex.rs"),
    include_str!("parse.rs"),
    include_str!("quick.rs"),
    include_str!("quick/names.rs"),
    include_str!("quick/runs.rs"),
    include_str!("scan.rs"),
    include_str!("skip.rs"),
    include_str!("strings.rs"),
];

const VERSION: u64 = {
    let (mut hash, mut next) = (0, 0);
    while next < SOURCES.len() {
        hash = hashed(hash, SOURCES[next].as_bytes());
        next += 1;
    }
    hash
};

/// About 30 versions of nixpkgs. A full cache starts again.
const MOST: usize = 1 << 17;

const SPREAD: u64 = 0x9E37_79B9_7F4A_7C15;

/// It also runs in the compiler, where `as_chunks` cannot run.
pub const fn hashed(seed: u64, bytes: &[u8]) -> u64 {
    let (mut hash, mut at) = (seed ^ bytes.len() as u64, 0);
    while bytes.len() - at >= 8 {
        let (low, high) = (half_at(bytes, at), half_at(bytes, at + 4));
        hash = mixed(hash, low | high << 32);
        at += 8;
    }
    let mut last = 0;
    while at < bytes.len() {
        last = last << 8 | bytes[at] as u64;
        at += 1;
    }
    mixed(mixed(hash, last), SPREAD)
}

#[inline(always)]
const fn half_at(bytes: &[u8], at: usize) -> u64 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as u64
}

#[inline(always)]
const fn mixed(hash: u64, word: u64) -> u64 {
    let product = (hash ^ word ^ SPREAD) as u128 * 0xD6E8_FEB8_6659_FD93_u128;
    (product as u64 ^ (product >> 64) as u64).wrapping_add(word)
}

pub struct Passed {
    place: PathBuf,
    /// Sorted.
    old: Vec<u64>,
    new: Vec<u64>,
}

impl Passed {
    pub fn open(folder: &[u8]) -> Passed {
        let place = PathBuf::from(OsStr::from_bytes(folder)).join(format!("check-v{VERSION:016x}"));
        let bytes = std::fs::read(&place).unwrap_or_default();
        let old = bytes.as_chunks::<8>().0.iter().map(|word| u64::from_le_bytes(*word)).collect();
        Passed { place, old, new: Vec::new() }
    }

    pub fn has(&self, key: u64) -> bool {
        self.old.binary_search(&key).is_ok()
    }

    pub fn add(&mut self, key: u64) {
        self.new.push(key);
    }

    pub fn remove(&mut self, key: u64) {
        self.new.retain(|&new| new != key);
    }

    /// Two programs at once can lose what one of them adds.
    pub fn write(&mut self) {
        if self.new.is_empty() {
            return;
        }
        if self.old.len() + self.new.len() > MOST {
            self.old.clear();
        }
        self.old.append(&mut self.new);
        self.old.sort_unstable();
        self.old.dedup();
        let bytes: Vec<u8> = self.old.iter().flat_map(|key| key.to_le_bytes()).collect();
        let own = self.place.with_extension(std::process::id().to_string());
        let folder = self.place.parent().map_or(Ok(()), std::fs::create_dir_all);
        // The next run checks the files again if this fails.
        if folder.and_then(|()| std::fs::write(&own, bytes)).and_then(|()| std::fs::rename(&own, &self.place)).is_err()
        {
            let _ = std::fs::remove_file(&own);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("passed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    fn open(folder: &PathBuf) -> Passed {
        Passed::open(folder.as_os_str().as_bytes())
    }

    fn files_in(folder: &PathBuf) -> usize {
        std::fs::read_dir(folder).unwrap().count()
    }

    #[test]
    fn keeps_what_it_wrote() {
        let folder = folder("keeps");
        for (add, old) in [(3, vec![]), (1, vec![3]), (2, vec![1, 3])] {
            let mut passed = open(&folder);
            assert_eq!(passed.old, old);
            assert!(!passed.has(add));
            passed.add(add);
            passed.add(7);
            passed.remove(7);
            passed.write();
        }
        assert!(open(&folder).has(2) && files_in(&folder) == 1);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_damaged_file_has_no_wrong_entry() {
        let folder = folder("damaged");
        let mut passed = open(&folder);
        (1..100).for_each(|key| passed.add(key << 32));
        passed.write();
        let bytes = std::fs::read(&passed.place).unwrap();
        std::fs::write(&passed.place, &bytes[..bytes.len() - 5]).unwrap();
        assert_eq!(open(&folder).old.len(), 98);
        std::fs::write(&passed.place, vec![0; 9]).unwrap();
        let mut passed = open(&folder);
        assert!(!passed.has(1 << 32));
        passed.add(5);
        passed.write();
        assert!(open(&folder).has(5));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_be_written_is_no_error() {
        let mut passed = Passed::open(b"/proc/none");
        passed.add(1);
        passed.write();
        assert!(passed.has(1));
    }

    #[test]
    fn each_byte_counts() {
        let text = b"/nix/store/abc-source/a.nix";
        let whole = hashed(1, text);
        for size in 0..text.len() {
            assert_ne!(hashed(1, &text[..size]), whole);
            let mut other = text.to_vec();
            other[size] ^= 1;
            assert_ne!(hashed(1, &other), whole);
        }
        assert_ne!(hashed(2, text), whole);
    }
}
