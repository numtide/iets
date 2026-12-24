//! The hash of a file tree in the NAR format, N/../libutil/archive.cc.

use std::io::Error;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use native::files::{FileReader, HERE, read_into};
use native::sha256::Sha256;

use crate::added::is_missing;
use crate::error::{Class, Failed};
use crate::files::STATUS;
use crate::hash::{Algo, Digest, Hasher};
use crate::sys::{FileKind, STORE_TIME};
use crate::vm::Vm;

#[derive(Debug)]
pub enum NarError {
    /// What the function did, and with which file.
    Io(&'static str, Vec<u8>, Error),
    Msg(String),
    /// The filter failed. The error is in `vm.error`.
    Failed,
}

/// A file that cannot change, with its text in memory.
#[derive(Clone, Copy)]
pub struct Known {
    pub text: &'static [u8],
    pub executable: bool,
}

/// What the caller says about a file of the tree.
pub enum Part {
    Out,
    In,
    Known(Known),
}

impl From<bool> for Part {
    fn from(is_in: bool) -> Part {
        if is_in { Part::In } else { Part::Out }
    }
}

/// Whether a file is a part of the tree. The path starts with a slash that stands for the root of the tree.
pub type Keep<'f> = dyn FnMut(&[u8], FileKind) -> Result<Part, Failed> + 'f;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tree {
    pub digest: Digest,
    /// The time of the last change of any file in it, in seconds since 1970.
    pub newest: i64,
}

const MAGIC: &[u8] = b"nix-archive-1";
const MAX_DEPTH: usize = 64;
/// The largest file that goes through `Dump::buffer`.
const SMALL_FILE: usize = 128 << 10;
const BUFFER: usize = 2 * SMALL_FILE;

/// The hash of the tree at `path`. `path` can be a file. Links in it are not followed.
///
/// `buffer` can be empty. It is there so that small trees need no new one.
pub fn nar_hash(algo: Algo, path: &[u8], buffer: &mut Vec<u8>, keep: &mut Keep) -> Result<Tree, NarError> {
    let mut dump = Dump::new(algo, path, buffer, keep);
    dump.text(MAGIC);
    dump.node(0)?;
    Ok(dump.finish())
}

/// The hash of a tree that is one file.
pub fn nar_hash_of_text(algo: Algo, text: &[u8]) -> Digest {
    let mut keep = |_: &[u8], _| Ok(Part::In);
    let mut buffer = Vec::new();
    let mut dump = Dump::new(algo, b"", &mut buffer, &mut keep);
    for word in [MAGIC, b"(", b"type", b"regular", b"contents", text, b")"] {
        dump.text(word);
    }
    dump.finish().digest
}

/// The hash of a folder that has only files. The names are in order.
pub fn nar_hash_of_files(algo: Algo, names: &[&[u8]], texts: &[&[u8]]) -> Digest {
    let mut keep = |_: &[u8], _| Ok(Part::In);
    let mut buffer = Vec::new();
    let mut dump = Dump::new(algo, b"", &mut buffer, &mut keep);
    let start: [&[u8]; 4] = [MAGIC, b"(", b"type", b"directory"];
    start.iter().for_each(|word| dump.text(word));
    for (name, text) in names.iter().zip(texts) {
        let start: [&[u8]; 6] = [b"entry", b"(", b"name", name, b"node", b"("];
        let file: [&[u8]; 6] = [b"type", b"regular", b"contents", text, b")", b")"];
        start.iter().chain(&file).for_each(|word| dump.text(word));
    }
    dump.text(b")");
    dump.finish().digest
}

enum Sum {
    /// Almost every tree uses this one.
    Sha256(Sha256),
    Other(Hasher),
}

struct Dump<'k, 'f> {
    sum: Sum,
    /// The bytes that are not hashed yet are at its start.
    buffer: &'k mut Vec<u8>,
    used: usize,
    large: Option<FileReader>,
    path: Vec<u8>,
    root: usize,
    newest: i64,
    keep: &'k mut Keep<'f>,
}

fn padded(size: usize) -> usize {
    size.next_multiple_of(8)
}

impl<'k, 'f> Dump<'k, 'f> {
    fn new(algo: Algo, path: &[u8], buffer: &'k mut Vec<u8>, keep: &'k mut Keep<'f>) -> Self {
        buffer.resize(BUFFER, 0);
        let sum = if algo == Algo::Sha256 { Sum::Sha256(Sha256::new()) } else { Sum::Other(Hasher::new(algo)) };
        let root = if path == b"/" { 0 } else { path.len() };
        Dump { sum, buffer, used: 0, large: None, path: path.to_vec(), root, newest: 0, keep }
    }

    fn finish(mut self) -> Tree {
        self.flush();
        let digest = match self.sum {
            Sum::Sha256(sum) => Digest::of_sha256(sum.finish()),
            Sum::Other(sum) => sum.finish(),
        };
        Tree { digest, newest: self.newest }
    }

    fn hash(&mut self, bytes: &[u8]) {
        add(&mut self.sum, bytes);
    }

    fn flush(&mut self) {
        add(&mut self.sum, &self.buffer[..self.used]);
        self.used = 0;
    }

    fn need_room(&mut self, bytes: usize) {
        if self.buffer.len() - self.used < bytes {
            self.flush();
        }
    }

    fn put(&mut self, bytes: &[u8]) {
        self.buffer[self.used..self.used + bytes.len()].copy_from_slice(bytes);
        self.used += bytes.len();
    }

    /// Fills up the text that ends here to 8 bytes.
    fn pad(&mut self, size: usize) {
        self.put(&[0; 8][..padded(size) - size]);
    }

    fn text(&mut self, text: &[u8]) {
        self.need_room(16);
        self.put(&(text.len() as u64).to_le_bytes());
        if text.len() > SMALL_FILE {
            self.flush();
            self.hash(text);
        } else {
            self.need_room(padded(text.len()));
            self.put(text);
        }
        self.pad(text.len());
    }

    fn io(&self, doing: &'static str) -> impl FnOnce(Error) -> NarError + use<> {
        let path = self.path.clone();
        move |error| NarError::Io(doing, path, error)
    }

    fn node(&mut self, depth: usize) -> Result<(), NarError> {
        let path = Path::new(std::ffi::OsStr::from_bytes(&self.path));
        let meta = std::fs::symlink_metadata(path).map_err(self.io(STATUS))?;
        self.newest = self.newest.max(meta.mtime());
        self.text(b"(");
        self.text(b"type");
        let kind = meta.file_type();
        if kind.is_file() {
            self.text(b"regular");
            if meta.mode() & 0o100 != 0 {
                self.text(b"executable");
                self.text(b"");
            }
            self.text(b"contents");
            self.contents()?;
        } else if kind.is_dir() {
            self.text(b"directory");
            self.entries(depth + 1)?;
        } else if kind.is_symlink() {
            self.text(b"symlink");
            self.text(b"target");
            let path = Path::new(std::ffi::OsStr::from_bytes(&self.path));
            let target = std::fs::read_link(path).map_err(self.io("reading symbolic link"))?;
            self.text(target.as_os_str().as_bytes());
        } else {
            return Err(NarError::Msg(format!("file '{}' has an unsupported type", self.shown_path())));
        }
        self.text(b")");
        Ok(())
    }

    fn known(&mut self, file: Known) {
        self.newest = self.newest.max(STORE_TIME);
        let mode: &[&[u8]] = if file.executable { &[b"executable", b""] } else { &[] };
        let start: [&[u8]; 3] = [b"(", b"type", b"regular"];
        let end: [&[u8]; 3] = [b"contents", file.text, b")"];
        start.iter().chain(mode).chain(&end).for_each(|word| self.text(word));
    }

    fn shown_path(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }

    fn contents(&mut self) -> Result<(), NarError> {
        self.need_room(8 + SMALL_FILE + 8);
        let start = self.used + 8;
        let size = read_into(HERE, &self.path, &mut self.buffer[start..start + SMALL_FILE]);
        let size = size.map_err(self.io("opening"))?;
        if size <= SMALL_FILE {
            self.put(&(size as u64).to_le_bytes());
            self.used += size;
            self.pad(size);
            return Ok(());
        }
        let mut reader = self.large.take().unwrap_or_else(FileReader::new);
        // The file can have another size by now.
        let text = reader.read(HERE, &self.path).map_err(self.io("opening"))?;
        self.put(&(text.len() as u64).to_le_bytes());
        self.flush();
        add(&mut self.sum, text);
        self.pad(text.len());
        self.large = Some(reader);
        Ok(())
    }

    fn entries(&mut self, depth: usize) -> Result<(), NarError> {
        if depth >= MAX_DEPTH {
            let path = self.shown_path();
            return Err(NarError::Msg(format!("path '{path}' exceeds maximum NAR directory depth of {MAX_DEPTH}")));
        }
        let mut entries = crate::sys::read_dir(&self.path).map_err(self.io("opening directory"))?;
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let folder = self.path.len();
        for (name, kind) in entries {
            if self.path != b"/" {
                self.path.push(b'/');
            }
            self.path.extend_from_slice(&name);
            let part = (self.keep)(&self.path[self.root..], kind).map_err(|Failed| NarError::Failed)?;
            if !matches!(part, Part::Out) {
                for word in [&b"entry"[..], b"(", b"name", &name, b"node"] {
                    self.text(word);
                }
                match part {
                    Part::Known(file) => self.known(file),
                    _ => self.node(depth)?,
                }
                self.text(b")");
            }
            self.path.truncate(folder);
        }
        Ok(())
    }
}

fn add(sum: &mut Sum, bytes: &[u8]) {
    match sum {
        Sum::Sha256(sum) => sum.update(bytes),
        Sum::Other(sum) => sum.update(bytes),
    }
}

impl Vm {
    /// Makes the error of the evaluator from the error of a walk.
    #[cold]
    pub fn fail_nar(&mut self, error: NarError) -> Failed {
        match error {
            NarError::Failed => Failed,
            NarError::Msg(msg) => self.failed(Class::Io, msg),
            NarError::Io(_, path, error) if is_missing(&error) => self.fail_no_path(&path),
            NarError::Io(doing, path, error) => self.fail_io(doing, &path, error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;

    /// The hashes are from `nix hash path` of Nix 2.36.0.
    #[test]
    fn trees() {
        let dir = std::env::temp_dir().join(format!("nixeval-nar-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub.d")).unwrap();
        std::fs::write(dir.join("sub"), "x").unwrap();
        std::fs::write(dir.join("empty"), "").unwrap();
        std::fs::write(dir.join("sub.d/large"), "0123456789".repeat(30_000)).unwrap();
        std::fs::write(dir.join("run"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(dir.join("run"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("sub.d/large", dir.join("link")).unwrap();
        let path = dir.clone().into_os_string().into_vec();
        let hash = |keep: &mut Keep| nar_hash(Algo::Sha256, &path, &mut Vec::new(), keep).unwrap().digest.base16();
        let all = hash(&mut |_, _| Ok(Part::In));
        let mut seen = Vec::new();
        let some = hash(&mut |path, kind| {
            seen.push(String::from_utf8_lossy(path).into_owned());
            Ok((kind != FileKind::Dir).into())
        });
        let known = hash(&mut |path, _| {
            Ok(match path {
                b"/sub" => Part::Known(Known { text: b"x", executable: false }),
                b"/run" => Part::Known(Known { text: b"#!/bin/sh\n", executable: true }),
                _ => Part::In,
            })
        });
        let of_file = nar_hash(Algo::Sha256, &[&path[..], b"/sub"].concat(), &mut Vec::new(), &mut |_, _| Ok(Part::In));
        let of_file = of_file.unwrap().digest;
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(known, all);
        assert_eq!(seen, ["/empty", "/link", "/run", "/sub", "/sub.d"]);
        assert_eq!(of_file, nar_hash_of_text(Algo::Sha256, b"x"));
        assert_eq!(
            [all, some, of_file.base16()],
            [
                "750b08a6e3f7afb2b635175612b1305fc077b6afc013ab6bb91686bfe09ee696",
                "8727e09e3416c87451ab10a0097f98b9824f97524e67f68ccadfdf010ee898dd",
                "2ca0b8ce996f865db37619bfe91023559305aad8158042fc6ddb0ef1d43c5b67"
            ]
        );
    }
}
