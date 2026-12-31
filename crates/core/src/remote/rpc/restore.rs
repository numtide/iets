//! Safe restoration of `nix.store.v1.TreeEntry` streams onto the local file system.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::store_proto::__buffa::view::oneof::tree_entry::Entry as EntryView;
use super::store_proto::TreeEntryView;
use crate::error::{Error, Result};
use crate::sys::OsStrExt;
use crate::sys::fs::{is_executable, make_executable, symlink};
use crate::sys::path_from_internal;

/// Removes `path` on drop unless [`CleanupGuard::disarm`] is called.
#[must_use]
struct CleanupGuard(Option<PathBuf>);

impl CleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn empty() -> Self {
        Self(None)
    }

    fn arm(&mut self, path: &Path) {
        if self.0.is_none() {
            self.0 = Some(path.to_path_buf());
        }
    }

    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let Some(path) = self.0.take() else {
            return;
        };
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

struct OpenFile {
    file: File,
    remaining: u64,
}

struct DirFrame {
    name: Vec<u8>,
    last_child: Option<Vec<u8>>,
}

enum RootState {
    Empty,
    Leaf,
    Dir {
        /// Open directory stack below the root; index 0 is the root itself
        /// (with an empty `name`).
        stack: Vec<DirFrame>,
    },
    Done,
}

/// Restores one store object's canonical pre-order `TreeEntry` stream at
/// `dest`, removing partial output on error or drop.
pub(crate) struct Restorer {
    dest: PathBuf,
    guard: CleanupGuard,
    root: RootState,
    open_file: Option<OpenFile>,
}

impl Restorer {
    pub(crate) fn new(dest: PathBuf) -> Self {
        Self {
            dest,
            guard: CleanupGuard::empty(),
            root: RootState::Empty,
            open_file: None,
        }
    }

    /// Applies one entry. Returns `Ok(true)` once `TreeEnd` completes the object.
    pub(crate) fn push(&mut self, entry: &TreeEntryView<'_>) -> Result<bool> {
        let Some(kind) = &entry.entry else {
            return Err(proto_err("source entry has no variant set"));
        };
        if matches!(self.root, RootState::Done) {
            return Err(proto_err("source entry received after TreeEnd"));
        }
        match kind {
            EntryView::FileChunk(chunk) => {
                let data = chunk.data.unwrap_or_default();
                let Some(open) = self.open_file.as_mut() else {
                    return Err(proto_err("file_chunk received without an open file"));
                };
                let len = data.len() as u64;
                if len > open.remaining {
                    return Err(proto_err("file_chunk exceeds declared size_bytes"));
                }
                open.file
                    .write_all(data)
                    .map_err(|e| Error::io(format!("writing '{}'", self.dest.display()), e))?;
                open.remaining -= len;
                if open.remaining == 0 {
                    self.open_file = None;
                }
                Ok(false)
            }
            EntryView::Abort(abort) => {
                let msg = abort.message.unwrap_or("server aborted stream");
                Err(Error::Store(format!("store aborted object stream: {msg}")).local())
            }
            EntryView::End(_) => {
                self.finish_open_file()?;
                if matches!(self.root, RootState::Empty) {
                    return Err(proto_err("TreeEnd received before any root entry"));
                }
                self.root = RootState::Done;
                Ok(true)
            }
            EntryView::Directory(dir) => {
                self.finish_open_file()?;
                let target = self.place(dir.path, true)?;
                fs::create_dir(&target)
                    .map_err(|e| Error::io(format!("creating '{}'", target.display()), e))?;
                self.guard.arm(&self.dest);
                Ok(false)
            }
            EntryView::Symlink(sym) => {
                self.finish_open_file()?;
                let link_target = sym
                    .target
                    .filter(|t| !t.is_empty() && !t.contains(&0))
                    .ok_or_else(|| proto_err("symlink entry has empty or NUL target"))?;
                let target = self.place(sym.path, false)?;
                symlink(OsStr::from_bytes(link_target), &target)
                    .map_err(|e| Error::io(format!("symlinking '{}'", target.display()), e))?;
                self.guard.arm(&self.dest);
                Ok(false)
            }
            EntryView::File(file) => {
                self.finish_open_file()?;
                let size = file
                    .size_bytes
                    .ok_or_else(|| proto_err("file entry is missing size_bytes"))?;
                let executable = file.executable.unwrap_or(false);
                let target = self.place(file.path, false)?;
                let fh = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(|e| Error::io(format!("creating '{}'", target.display()), e))?;
                self.guard.arm(&self.dest);
                if executable {
                    make_executable(&fh)
                        .map_err(|e| Error::io(format!("chmod '{}'", target.display()), e))?;
                }
                if size > 0 {
                    self.open_file = Some(OpenFile {
                        file: fh,
                        remaining: size,
                    });
                }
                Ok(false)
            }
        }
    }

    /// Commits the restored object after `TreeEnd` has been observed.
    pub(crate) fn finish(self) -> Result<()> {
        if !matches!(self.root, RootState::Done) {
            return Err(proto_err("object stream ended without TreeEnd"));
        }
        self.guard.disarm();
        Ok(())
    }

    fn finish_open_file(&mut self) -> Result<()> {
        if let Some(open) = self.open_file.take()
            && open.remaining != 0
        {
            return Err(proto_err("file ended before declared size_bytes"));
        }
        Ok(())
    }

    /// Validates canonical pre-order and returns the full destination path.
    /// Every parent directory must already be on `stack`, so a symlink created
    /// earlier can never be traversed as a parent.
    fn place(&mut self, rel: Option<&[u8]>, is_dir: bool) -> Result<PathBuf> {
        let Some(rel) = rel else {
            if !matches!(self.root, RootState::Empty) {
                return Err(proto_err("duplicate root entry in object stream"));
            }
            self.root = if is_dir {
                RootState::Dir {
                    stack: vec![DirFrame {
                        name: Vec::new(),
                        last_child: None,
                    }],
                }
            } else {
                RootState::Leaf
            };
            return Ok(self.dest.clone());
        };

        let RootState::Dir { stack } = &mut self.root else {
            return Err(proto_err("child entry without a root directory"));
        };
        if rel.is_empty() {
            return Err(proto_err("empty relative path in object stream"));
        }
        let mut parts: Vec<&[u8]> = Vec::new();
        for part in rel.split(|&b| b == b'/') {
            if !valid_component(part) {
                return Err(proto_err("invalid path component in object stream"));
            }
            parts.push(part);
        }
        let (leaf, parents) = parts
            .split_last()
            .ok_or_else(|| proto_err("empty relative path in object stream"))?;

        // `stack[0]` is root; `stack[1..]` holds the currently open parent dirs.
        if parents.len() + 1 > stack.len() {
            return Err(proto_err("entry appeared before its parent directory"));
        }
        for (frame, &want) in stack[1..].iter().zip(parents.iter()) {
            if frame.name.as_slice() != want {
                return Err(proto_err("entries are not in canonical pre-order"));
            }
        }
        stack.truncate(parents.len() + 1);
        let parent = stack
            .last_mut()
            .expect("root frame is always present on stack");
        if let Some(prev) = &parent.last_child
            && prev.as_slice() >= *leaf
        {
            return Err(proto_err(
                "directory entries are not strictly sorted by byte name",
            ));
        }
        parent.last_child = Some(leaf.to_vec());
        if is_dir {
            stack.push(DirFrame {
                name: leaf.to_vec(),
                last_child: None,
            });
        }

        let mut out = self.dest.clone();
        for part in &parts {
            out.push(path_from_internal(part));
        }
        Ok(out)
    }
}

/// Returns whether `part` is a safe single path component for `TreeEntry` or `PathFilter`.
pub fn valid_component(part: &[u8]) -> bool {
    if part.is_empty() || part == b"." || part == b".." || part.contains(&0) {
        return false;
    }
    // `C:x` replaces the path it is joined to, and `x:y` is a stream of `x`
    #[cfg(windows)]
    if part.iter().any(|b| matches!(b, b'\\' | b':')) {
        return false;
    }
    true
}

fn proto_err(msg: &str) -> Error {
    Error::Protocol(msg.to_string())
}

/// Writes an `inline_content` non-executable regular file at `dest`.
pub(crate) fn write_inline(data: &[u8], dest: &Path) -> Result<()> {
    let mut fh = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|e| Error::io(format!("creating '{}'", dest.display()), e))?;
    let guard = CleanupGuard::new(dest.to_path_buf());
    fh.write_all(data)
        .map_err(|e| Error::io(format!("writing '{}'", dest.display()), e))?;
    guard.disarm();
    Ok(())
}

/// Copies a local store object tree at `src` into `dest` without following
/// symlinks.
pub(crate) fn copy_local(src: &Path, dest: &Path) -> Result<()> {
    let mut guard = CleanupGuard::empty();
    copy_node(src, dest, &mut guard, dest).map_err(|e| {
        Error::io(
            format!("copying '{}' to '{}'", src.display(), dest.display()),
            e,
        )
    })?;
    guard.disarm();
    Ok(())
}

fn copy_node(src: &Path, dest: &Path, guard: &mut CleanupGuard, root: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        symlink(target, dest)?;
        guard.arm(root);
        Ok(())
    } else if ft.is_dir() {
        fs::create_dir(dest)?;
        guard.arm(root);
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_node(&entry.path(), &dest.join(entry.file_name()), guard, root)?;
        }
        Ok(())
    } else if ft.is_file() {
        let mut from = File::open(src)?;
        let mut to = OpenOptions::new().write(true).create_new(true).open(dest)?;
        guard.arm(root);
        io::copy(&mut from, &mut to)?;
        if is_executable(&meta) {
            make_executable(&to)?;
        }
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "unsupported file type at '{}'",
            src.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use buffa::bytes::Bytes;
    use buffa::{Message, MessageView};

    use super::{Restorer, write_inline};
    use crate::error::Result;
    use crate::remote::rpc::store_proto::tree_entry::Entry;
    use crate::remote::rpc::store_proto::{
        DirectoryEntry, FileChunk, FileEntry, SymlinkEntry, TreeAbort, TreeData, TreeDataView,
        TreeEnd, TreeEntry,
    };

    fn run(dest: &Path, entries: Vec<Entry>) -> Result<()> {
        let data = TreeData {
            handle: Some(1),
            entries: entries
                .into_iter()
                .map(|e| TreeEntry { entry: Some(e) })
                .collect(),
        };
        let wire = data.encode_to_vec();
        let view = TreeDataView::decode_view(&wire).unwrap();
        let mut r = Restorer::new(dest.to_path_buf());
        for entry in &view.entries {
            r.push(entry)?;
        }
        r.finish()
    }

    fn dir(p: Option<&[u8]>) -> Entry {
        Entry::Directory(DirectoryEntry {
            path: p.map(Bytes::copy_from_slice),
        })
    }

    fn file(p: Option<&[u8]>, executable: bool, size: u64) -> Entry {
        Entry::File(FileEntry {
            path: p.map(Bytes::copy_from_slice),
            executable: Some(executable),
            size_bytes: Some(size),
        })
    }

    fn chunk(b: &[u8]) -> Entry {
        Entry::FileChunk(FileChunk {
            data: Some(Bytes::copy_from_slice(b)),
        })
    }

    fn sym(p: Option<&[u8]>, target: &[u8]) -> Entry {
        Entry::Symlink(SymlinkEntry {
            path: p.map(Bytes::copy_from_slice),
            target: Some(Bytes::copy_from_slice(target)),
        })
    }

    #[test]
    fn restores_canonical_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        run(
            &dest,
            vec![
                dir(None),
                dir(Some(b"bin")),
                file(Some(b"bin/run"), true, 5),
                chunk(b"he"),
                chunk(b"llo"),
                file(Some(b"empty"), false, 0),
                sym(Some(b"link"), b"bin/run"),
                Entry::End(TreeEnd::default()),
            ],
        )
        .unwrap();
        assert_eq!(fs::read(dest.join("bin/run")).unwrap(), b"hello");
        assert_eq!(fs::read(dest.join("empty")).unwrap(), b"");
        assert_eq!(
            fs::read_link(dest.join("link")).unwrap().to_str().unwrap(),
            "bin/run"
        );
        #[cfg(unix)]
        {
            let mode = fs::metadata(dest.join("bin/run"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o111, 0);
        }
    }

    #[test]
    fn rejects_malformed_streams_and_cleans_up() {
        let cases: Vec<(&str, Vec<Entry>)> = vec![
            (
                "dotdot",
                vec![
                    dir(None),
                    file(Some(b"../escape"), false, 0),
                    Entry::End(TreeEnd::default()),
                ],
            ),
            (
                "dot",
                vec![
                    dir(None),
                    file(Some(b"a/./b"), false, 0),
                    Entry::End(TreeEnd::default()),
                ],
            ),
            (
                "leading-slash",
                vec![
                    dir(None),
                    file(Some(b"/abs"), false, 0),
                    Entry::End(TreeEnd::default()),
                ],
            ),
            (
                "nul",
                vec![
                    dir(None),
                    file(Some(b"a\0b"), false, 0),
                    Entry::End(TreeEnd::default()),
                ],
            ),
            (
                "symlink-parent",
                vec![
                    dir(None),
                    sym(Some(b"sub"), b"/tmp"),
                    file(Some(b"sub/pwn"), false, 0),
                    Entry::End(TreeEnd::default()),
                ],
            ),
            (
                "unsorted",
                vec![
                    dir(None),
                    file(Some(b"b"), false, 0),
                    file(Some(b"a"), false, 0),
                    Entry::End(TreeEnd::default()),
                ],
            ),
            (
                "duplicate",
                vec![
                    dir(None),
                    file(Some(b"a"), false, 0),
                    file(Some(b"a"), false, 0),
                    Entry::End(TreeEnd::default()),
                ],
            ),
            (
                "short-file",
                vec![
                    file(None, false, 4),
                    chunk(b"hi"),
                    Entry::End(TreeEnd::default()),
                ],
            ),
            (
                "overflow-file",
                vec![
                    file(None, false, 2),
                    chunk(b"hey"),
                    Entry::End(TreeEnd::default()),
                ],
            ),
            ("missing-end", vec![dir(None), file(Some(b"a"), false, 0)]),
            (
                "abort",
                vec![
                    dir(None),
                    file(Some(b"a"), false, 0),
                    Entry::Abort(TreeAbort {
                        message: Some("boom".into()),
                    }),
                ],
            ),
            (
                "child-of-leaf",
                vec![
                    file(None, false, 0),
                    file(Some(b"a"), false, 0),
                    Entry::End(TreeEnd::default()),
                ],
            ),
        ];
        let tmp = tempfile::tempdir().unwrap();
        for (name, entries) in cases {
            let dest = tmp.path().join(name);
            assert!(run(&dest, entries).is_err(), "case '{name}' should fail");
            assert!(
                fs::symlink_metadata(&dest).is_err(),
                "case '{name}' left partial output behind"
            );
        }
    }

    #[test]
    fn preserves_preexisting_destination_on_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("existing");
        fs::write(&dest, b"keep").unwrap();
        assert!(write_inline(b"new", &dest).is_err());
        assert!(
            run(
                &dest,
                vec![file(None, false, 0), Entry::End(TreeEnd::default())]
            )
            .is_err()
        );
        assert_eq!(fs::read(&dest).unwrap(), b"keep");
    }
}
