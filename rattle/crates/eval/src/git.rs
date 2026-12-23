//! Commits of Git repositories that are on this computer. The program `git` reads them, as Nix needs it for a fetch.
//!
//! The source in Nix is git.cc in libfetchers. A tree is written to a folder of the user's cache at its first use.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{Error, Result};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use native::program::run;

use crate::files::joined;
use crate::hash::{Algo, hash, write_nix32};
use crate::sys;

pub struct Repository {
    /// `--git-dir=…`
    place: Vec<u8>,
    /// The folder for trees and for the files of one call.
    cache: Vec<u8>,
}

/// A line of `git ls-tree`.
struct Entry {
    mode: Vec<u8>,
    id: Vec<u8>,
    path: Vec<u8>,
}

fn path_of(path: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(path))
}

fn wrong(what: &str) -> Error {
    Error::other(format!("git {what}"))
}

/// `$NAME`, or a folder in the home of the user.
fn user_folder(name: &[u8], in_home: &[u8]) -> Vec<u8> {
    match sys::env(name).filter(|folder| !folder.is_empty()) {
        Some(folder) => folder,
        None => joined(&sys::env(b"HOME").unwrap_or_default(), in_home),
    }
}

/// Where Nix has its copy of the repository at an URL. `getCachePath` in git.cc.
pub fn nix_copy(url: &str, is_shallow: bool) -> Vec<u8> {
    let cache = match sys::env(b"NIX_CACHE_HOME") {
        Some(folder) => folder,
        None => joined(&user_folder(b"XDG_CACHE_HOME", b".cache"), b"nix"),
    };
    let mut name = Vec::new();
    write_nix32(hash(Algo::Sha256, url.as_bytes()).as_bytes(), &mut name);
    if is_shallow {
        name.extend_from_slice(b"-shallow");
    }
    joined(&joined(&cache, b"gitv3"), &name)
}

pub fn own_cache() -> Vec<u8> {
    joined(&user_folder(b"XDG_CACHE_HOME", b".cache"), b"nixeval/git")
}

impl Repository {
    pub fn new(git_folder: &[u8], cache: Vec<u8>) -> Repository {
        Repository { place: [b"--git-dir=", git_folder].concat(), cache }
    }

    /// A name that no other process uses.
    fn own_file(&self, name: &str) -> Vec<u8> {
        joined(&self.cache, format!(".{}.{name}", std::process::id()).as_bytes())
    }

    /// What `git` writes. `input` is the text for it.
    fn ask(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        let (list, output) = (self.own_file("in"), self.own_file("out"));
        fs::create_dir_all(path_of(&self.cache))?;
        fs::write(path_of(&list), input)?;
        let mut words = vec![&b"git"[..], b"--no-replace-objects", &self.place];
        words.extend(args.iter().map(|arg| arg.as_bytes()));
        let status = run(&words, Some(&list), &output);
        let text = sys::read_file(&output);
        for file in [list, output] {
            let _ = fs::remove_file(path_of(&file));
        }
        if status? == 0 { text } else { Err(wrong(args[0])) }
    }

    fn number(&self, args: &[&str]) -> Result<u64> {
        let text = self.ask(args, b"")?;
        String::from_utf8_lossy(&text).trim().parse().map_err(|_| wrong(args[0]))
    }

    pub fn has(&self, revision: &str) -> bool {
        self.ask(&["cat-file", "-e", &format!("{revision}^{{commit}}")], b"").is_ok()
    }

    /// The time of a commit, in seconds since 1970.
    pub fn time_of(&self, revision: &str) -> Result<u64> {
        self.number(&["log", "-1", "--no-show-signature", "--format=%ct", revision])
    }

    /// How many commits a commit has before it, with itself.
    pub fn count_of(&self, revision: &str) -> Result<u64> {
        self.number(&["rev-list", "--count", revision])
    }

    pub fn is_shallow(&self) -> bool {
        self.ask(&["rev-parse", "--is-shallow-repository"], b"").is_ok_and(|answer| answer.starts_with(b"true"))
    }

    pub fn has_file(&self, revision: &str, file: &str) -> bool {
        self.ask(&["cat-file", "-e", &format!("{revision}:{file}")], b"").is_ok()
    }

    fn entries(&self, revision: &str) -> Result<Vec<Entry>> {
        let text = self.ask(&["ls-tree", "-r", "-t", "-z", "--full-tree", revision], b"")?;
        let mut entries = Vec::new();
        for line in text.split(|&c| c == 0).filter(|line| !line.is_empty()) {
            let (head, path) = line.split_at(line.iter().position(|&c| c == b'\t').ok_or(wrong("ls-tree"))?);
            let words: Vec<&[u8]> = head.split(|&c| c == b' ').collect();
            let &[mode, _, id] = &words[..] else { return Err(wrong("ls-tree")) };
            entries.push(Entry { mode: mode.to_vec(), id: id.to_vec(), path: path[1..].to_vec() });
        }
        Ok(entries)
    }

    /// The folder with the files of a commit. With `leave_out`, it has no file with the attribute `export-ignore`.
    pub fn tree(&self, revision: &str, leave_out: bool) -> Result<Vec<u8>> {
        let name = if leave_out { format!("{revision}-exported") } else { revision.to_string() };
        let folder = joined(&self.cache, name.as_bytes());
        if sys::lstat(&folder).is_ok() {
            return Ok(folder);
        }
        let new = self.own_file("tree");
        let written = self.write_tree(revision, leave_out, path_of(&new));
        let written = written.and_then(|()| fs::rename(path_of(&new), path_of(&folder)));
        if let Err(error) = written {
            let _ = fs::remove_dir_all(path_of(&new));
            // Another process can be the first one.
            sys::lstat(&folder).map_err(|_| error)?;
        }
        Ok(folder)
    }

    fn write_tree(&self, revision: &str, leave_out: bool, to: &Path) -> Result<()> {
        let mut entries = self.entries(revision)?;
        if leave_out {
            let hidden = self.hidden(revision, &entries)?;
            entries.retain(|entry| !is_below(&hidden, &entry.path));
        }
        let is_file = |entry: &&Entry| !matches!(&entry.mode[..], b"040000" | b"160000");
        let ids: Vec<&[u8]> = entries.iter().filter(is_file).flat_map(|entry| [&entry.id[..], b"\n"]).collect();
        let answer = self.ask(&["cat-file", "--batch"], &ids.concat())?;
        let mut rest = &answer[..];
        fs::create_dir_all(to)?;
        for entry in &entries {
            let path = to.join(path_of(&entry.path));
            match &entry.mode[..] {
                // Nix shows a submodule as an empty folder.
                b"040000" | b"160000" => fs::create_dir_all(&path)?,
                b"120000" => std::os::unix::fs::symlink(path_of(next_object(&mut rest)?), &path)?,
                mode => {
                    fs::write(&path, next_object(&mut rest)?)?;
                    if mode == b"100755" {
                        fs::set_permissions(&path, PermissionsExt::from_mode(0o755))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The paths with the attribute `export-ignore`.
    fn hidden(&self, revision: &str, entries: &[Entry]) -> Result<HashSet<Vec<u8>>> {
        let has_attributes = |entry: &Entry| entry.path.rsplit(|&c| c == b'/').next() == Some(b".gitattributes");
        if !entries.iter().any(has_attributes) {
            return Ok(HashSet::new());
        }
        let paths: Vec<&[u8]> = entries.iter().flat_map(|entry| [&entry.path[..], b"\0"]).collect();
        let source = format!("--source={revision}");
        let answer = self.ask(&["check-attr", &source, "-z", "--stdin", "export-ignore"], &paths.concat())?;
        let words: Vec<&[u8]> = answer.split(|&c| c == 0).collect();
        Ok(words.chunks_exact(3).filter(|answer| answer[2] == b"set").map(|answer| answer[0].to_vec()).collect())
    }
}

/// Whether a path or a folder above it is in the set.
fn is_below(set: &HashSet<Vec<u8>>, path: &[u8]) -> bool {
    let ends = path.iter().enumerate().filter(|&(_, &c)| c == b'/').map(|(at, _)| at);
    !set.is_empty() && ends.chain([path.len()]).any(|end| set.contains(&path[..end]))
}

/// The next object in what `git cat-file --batch` writes: a line that ends with the size, the bytes, and a line end.
fn next_object<'a>(rest: &mut &'a [u8]) -> Result<&'a [u8]> {
    let line_end = rest.iter().position(|&c| c == b'\n').ok_or(wrong("cat-file"))?;
    let head = String::from_utf8_lossy(&rest[..line_end]).into_owned();
    let size = head.rsplit(' ').next().and_then(|size| size.parse::<usize>().ok());
    let start = line_end + 1;
    let end = start + size.ok_or(wrong("cat-file"))?;
    let bytes = rest.get(start..end).ok_or(wrong("cat-file"))?;
    *rest = rest.get(end + 1..).unwrap_or_default();
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two versions of a few files, for `git fast-import`.
    const HISTORY: &str = "blob\nmark :1\ndata 4\none\n\nblob\nmark :2\ndata 4\ntwo\n\nblob\nmark :3\ndata 21\n\
        hidden export-ignore\n\nblob\nmark :4\ndata 1\na\n\
        commit refs/heads/main\ncommitter t <t@example.org> 1704164645 +0000\ndata 3\none\nM 100644 :1 a\n\n\
        commit refs/heads/main\ncommitter t <t@example.org> 1704164646 +0000\ndata 3\ntwo\nM 100644 :2 a\n\
        M 100755 :1 x\nM 120000 :4 link\nM 100644 :3 .gitattributes\nM 100644 :1 sub/hidden\nM 100644 :1 sub/shown\n\n";

    #[test]
    fn reads_commits() {
        let folder = std::env::temp_dir().join(format!("nixeval-git-{}", std::process::id()));
        let place = |name: &str| joined(folder.as_os_str().as_bytes(), name.as_bytes());
        let git = |args: &[&[u8]], input: Option<&[u8]>| {
            let source = [b"--git-dir=", &place("source")[..]].concat();
            assert_eq!(run(&[&[b"git", &source[..]], args].concat(), input, &place("output")).unwrap(), 0);
        };
        fs::create_dir_all(&folder).unwrap();
        fs::write(path_of(&place("history")), HISTORY).unwrap();
        git(&[b"init", b"--bare"], None);
        git(&[b"fast-import"], Some(&place("history")));
        git(&[b"rev-parse", b"main"], None);
        let revision = String::from_utf8(sys::read_file(&place("output")).unwrap()).unwrap();
        let revision = revision.trim();

        let repository = Repository::new(&place("source"), place("cache"));
        assert!(repository.has(revision) && !repository.has("0000000000000000000000000000000000000000"));
        assert_eq!((repository.count_of(revision).unwrap(), repository.is_shallow()), (2, false));
        assert_eq!(repository.time_of(revision).unwrap(), 1_704_164_646);
        assert!(repository.has_file(revision, "sub/shown") && !repository.has_file(revision, "sub/other"));
        for leave_out in [false, true, true] {
            let tree = repository.tree(revision, leave_out).unwrap();
            assert_eq!(sys::read_file(&joined(&tree, b"a")).unwrap(), b"two\n");
            assert_eq!(sys::read_link(&joined(&tree, b"link")).unwrap(), b"a");
            assert_eq!(sys::lstat(&joined(&tree, b"x")).unwrap(), sys::FileKind::Regular { executable: true });
            assert_eq!(sys::lstat(&joined(&tree, b"sub/shown")).unwrap(), sys::FileKind::Regular { executable: false });
            assert_eq!(sys::lstat(&joined(&tree, b"sub/hidden")).is_err(), leave_out);
        }
        assert_eq!(sys::read_dir(&place("cache")).unwrap().len(), 2);
        fs::remove_dir_all(&folder).unwrap();
    }
}
