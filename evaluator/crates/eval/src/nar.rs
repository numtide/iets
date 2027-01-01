//! The hash of a file tree in the NAR format, N/../libutil/archive.cc.

use std::io::Error;

use native::files::FileReader;
use native::sha256::Sha256;

use crate::added::is_missing;
use crate::ahead::{may_make, must_end};
use crate::error::{Class, Failed};
use crate::files::STATUS;
use crate::hash::Digest;
use crate::par::Work;
use crate::pipe::Ahead;
use crate::sys::{self, FileKind, OWNER_RUNS, STORE_TIME};
use crate::vm::Vm;

#[derive(Debug)]
pub enum NarError {
    /// What the function did, and with which file.
    Io(&'static str, Vec<u8>, Error),
    Msg(String),
    /// The guide failed. The error is in `vm.error`.
    Failed,
    /// A file failed after the guide had seen files behind it, which it does not see in Nix.
    Late,
}

/// A file that cannot change, with its text in memory.
#[derive(Clone, Copy)]
pub struct Known {
    pub text: &'static [u8],
    pub executable: bool,
}

/// What the guide says about a file of the tree.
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

/// What a walk through a tree asks its caller.
pub trait Guide {
    /// Whether a file is a part of the tree. The path starts with a slash that stands for the root of the tree.
    fn part(&mut self, path: &[u8], kind: FileKind) -> Result<Part, Failed>;

    /// Whether Nix asks for the state of a file before `part`.
    fn needs_state(&self) -> bool {
        false
    }

    /// Whether other threads can help. After a `true`, calls of `part` come before the files in front of them are read.
    fn start_sharing(&mut self) -> bool {
        false
    }

    /// Lets another thread do this. Perhaps nobody does.
    fn share(&mut self, _work: Work) {}
}

impl<F: FnMut(&[u8], FileKind) -> Result<Part, Failed>> Guide for F {
    fn part(&mut self, path: &[u8], kind: FileKind) -> Result<Part, Failed> {
        self(path, kind)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tree {
    pub digest: Digest,
    /// The time of the last change of any file in it, in seconds since 1970.
    pub newest: i64,
    /// Of the archive.
    pub size: u64,
}

const MAGIC: &[u8] = b"nix-archive-1";
const MAX_DEPTH: usize = 64;
/// The largest file that goes through `Text`.
const SMALL_FILE: usize = 128 << 10;
const BUFFER: usize = 2 * SMALL_FILE;
/// A smaller tree is ready before other threads could help.
const FEW_FILES: usize = 64;

/// The SHA-256 of the tree at `path`. `path` can be a file. Links in it are not followed.
///
/// `buffer` can be empty. It is there so that small trees need no new one.
pub fn nar_hash(path: &[u8], buffer: &mut Vec<u8>, guide: &mut dyn Guide) -> Result<Tree, NarError> {
    nar_hash_of(path, true, buffer, guide).map(|tree| tree.expect("a link is fine, too"))
}

/// `nar_hash`, or `None` if `path` itself is a link and `link` is not set.
pub(crate) fn nar_hash_of(
    path: &[u8],
    link: bool,
    buffer: &mut Vec<u8>,
    guide: &mut dyn Guide,
) -> Result<Option<Tree>, NarError> {
    let kind = sys::lstat(path).map_err(|error| NarError::Io(STATUS, path.to_vec(), error))?;
    if kind == FileKind::Link && !link {
        return Ok(None);
    }
    let archive = Archive::new(std::mem::take(buffer));
    let root = if path == b"/" { 0 } else { path.len() };
    let mut walk = Walk { archive, ahead: None, path: path.to_vec(), root, newest: 0, files: 0, guide };
    walk.word(MAGIC);
    let walked = walk.node(kind, None, 0);
    let Walk { mut archive, ahead, mut newest, .. } = walk;
    if let Some(ahead) = ahead {
        let (hash, last) = ahead.finish().ok_or(NarError::Late)?;
        (archive.hash, newest) = (hash, newest.max(last));
    }
    let (digest, size) = archive.finish(buffer);
    walked?;
    Ok(Some(Tree { digest, newest, size }))
}

/// The hash of a tree that is one file.
pub fn nar_hash_of_text(text: &[u8]) -> Digest {
    let mut archive = Archive::new(Vec::new());
    archive.words(&[MAGIC, b"(", b"type", b"regular", b"contents", text, b")"]);
    archive.finish(&mut Vec::new()).0
}

/// The hash of a folder that has only files. The names are in order.
pub fn nar_hash_of_files(names: &[&[u8]], texts: &[&[u8]]) -> Digest {
    let mut archive = Archive::new(Vec::new());
    archive.words(&[MAGIC, b"(", b"type", b"directory"]);
    for (name, text) in names.iter().zip(texts) {
        archive.words(&[b"entry", b"(", b"name", name, b"node", b"("]);
        archive.words(&[b"type", b"regular", b"contents", text, b")", b")"]);
    }
    archive.words(&[b")"]);
    archive.finish(&mut Vec::new()).0
}

/// The hash of an archive until now.
pub(crate) struct Hash {
    sum: Sha256,
    size: u64,
    reader: Option<FileReader>,
}

impl Hash {
    fn new() -> Hash {
        Hash { sum: Sha256::new(), size: 0, reader: None }
    }

    pub fn add(&mut self, text: &[u8]) {
        self.size += text.len() as u64;
        self.sum.update(text);
    }

    /// Adds a word of any size.
    fn add_word(&mut self, word: &[u8]) {
        self.add(&(word.len() as u64).to_le_bytes());
        self.add(word);
        self.pad(word.len());
    }

    fn pad(&mut self, size: usize) {
        self.add(&[0; 8][..padded(size) - size]);
    }

    /// Adds the text of a file of any size.
    pub fn add_file(&mut self, path: &[u8], known: Option<Known>) -> Result<(), Error> {
        if let Some(file) = known {
            self.add_word(file.text);
            return Ok(());
        }
        let mut reader = self.reader.take();
        let mut whole = None;
        sys::read_parts(path, &mut reader, &mut |size, part| {
            if whole.replace(size).is_none() {
                self.add(&(size as u64).to_le_bytes());
            }
            self.add(part);
        })?;
        self.reader = reader;
        self.pad(whole.unwrap_or(0));
        Ok(())
    }
}

const fn padded(size: usize) -> usize {
    size.next_multiple_of(8)
}

/// Text of an archive that is not hashed yet, at the start of a buffer.
#[derive(Default)]
pub(crate) struct Text {
    pub bytes: Vec<u8>,
    pub used: usize,
}

/// The words `(`, `type`, `regular` and `contents`, and the size of a file.
const HEAD: usize = 4 * 16 + 8;
/// The word `executable`, and an empty one.
const RUNS: usize = 24 + 8;

impl Text {
    /// The room that `file` needs.
    pub const FILE: usize = HEAD + RUNS + padded(SMALL_FILE);

    pub fn all(&self) -> &[u8] {
        &self.bytes[..self.used]
    }

    pub fn has_room(&self, bytes: usize) -> bool {
        self.bytes.len() - self.used >= bytes
    }

    pub fn put(&mut self, bytes: &[u8]) {
        self.bytes[self.used..self.used + bytes.len()].copy_from_slice(bytes);
        self.used += bytes.len();
    }

    /// Fills up the text that ends here to 8 bytes.
    fn pad(&mut self, size: usize) {
        self.put(&[0; 8][..padded(size) - size]);
    }

    pub fn word(&mut self, word: &[u8]) {
        self.put(&(word.len() as u64).to_le_bytes());
        self.put(word);
        self.pad(word.len());
    }

    fn head(&mut self, is_executable: bool) {
        [&b"("[..], b"type", b"regular"].iter().for_each(|word| self.word(word));
        if is_executable {
            self.word(b"executable");
            self.word(b"");
        }
        self.word(b"contents");
    }

    /// Adds a regular file without the `)` after it. Gives the time of its last change, and whether its text is missing because
    /// it is large.
    pub fn file(&mut self, path: &[u8], known: Option<Known>) -> Result<(i64, bool), Error> {
        if let Some(file) = known {
            self.head(file.executable);
            let is_large = file.text.len() > SMALL_FILE;
            if !is_large {
                self.word(file.text);
            }
            return Ok((STORE_TIME, is_large));
        }
        let start = self.used + HEAD;
        let (size, facts) = sys::read_with_facts(path, &mut self.bytes[start..start + SMALL_FILE])?;
        let (is_executable, is_large) = (facts.mode & OWNER_RUNS != 0, size > SMALL_FILE);
        if is_large && !may_make(size) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        if is_executable && !is_large {
            self.bytes.copy_within(start..start + size, start + RUNS);
        }
        self.head(is_executable);
        if !is_large {
            self.put(&(size as u64).to_le_bytes());
            self.used += size;
            self.pad(size);
        }
        Ok((facts.changed, is_large))
    }
}

/// An archive that one thread reads and hashes.
struct Archive {
    hash: Hash,
    text: Text,
}

impl Archive {
    fn new(mut buffer: Vec<u8>) -> Archive {
        buffer.resize(BUFFER, 0);
        Archive { hash: Hash::new(), text: Text { bytes: buffer, used: 0 } }
    }

    /// Gives the buffer back, too.
    fn finish(mut self, buffer: &mut Vec<u8>) -> (Digest, u64) {
        self.flush();
        *buffer = self.text.bytes;
        (Digest::of_sha256(self.hash.sum.finish()), self.hash.size)
    }

    fn flush(&mut self) {
        self.hash.add(self.text.all());
        self.text.used = 0;
    }

    fn need_room(&mut self, bytes: usize) {
        if !self.text.has_room(bytes) {
            self.flush();
        }
    }

    fn word(&mut self, word: &[u8]) {
        if word.len() > SMALL_FILE {
            self.flush();
            self.hash.add_word(word);
        } else {
            self.need_room(8 + padded(word.len()));
            self.text.word(word);
        }
    }

    fn words(&mut self, words: &[&[u8]]) {
        words.iter().for_each(|word| self.word(word));
    }

    fn file(&mut self, path: &[u8], known: Option<Known>) -> Result<i64, Error> {
        self.need_room(Text::FILE);
        let (changed, is_large) = self.text.file(path, known)?;
        if is_large {
            self.flush();
            self.hash.add_file(path, known)?;
        }
        Ok(changed)
    }
}

/// The setting `use-case-hack`: on a file system that does not see the case of letters, Nix gives a file of an archive another name if
/// it would replace one.
const HAS_CASE_HACK: bool = cfg!(target_os = "macos");
/// What Nix puts after such a name, with a number after it.
const CASE_HACK: &[u8] = b"~nix~case~hack~";

fn name_in_archive(name: &[u8]) -> &[u8] {
    let mark = HAS_CASE_HACK.then(|| name.windows(CASE_HACK.len()).position(|part| part == CASE_HACK)).flatten();
    &name[..mark.unwrap_or(name.len())]
}

struct Walk<'k> {
    archive: Archive,
    /// It gets the text if other threads help.
    ahead: Option<Ahead>,
    path: Vec<u8>,
    root: usize,
    newest: i64,
    files: usize,
    guide: &'k mut dyn Guide,
}

impl Walk<'_> {
    fn word(&mut self, word: &[u8]) {
        match &mut self.ahead {
            Some(ahead) => ahead.word(word),
            None => self.archive.word(word),
        }
    }

    fn io(&self, doing: &'static str) -> impl FnOnce(Error) -> NarError + use<> {
        let path = self.path.clone();
        move |error| NarError::Io(doing, path, error)
    }

    fn node(&mut self, kind: FileKind, known: Option<Known>, depth: usize) -> Result<(), NarError> {
        // See `ahead.rs`.
        if must_end() {
            return Err(NarError::Failed);
        }
        if matches!(kind, FileKind::Regular { .. }) {
            self.file(known)?;
        } else {
            self.other_node(kind, depth)?;
        }
        self.word(b")");
        Ok(())
    }

    fn file(&mut self, known: Option<Known>) -> Result<(), NarError> {
        self.files += 1;
        if self.files == FEW_FILES && self.guide.start_sharing() {
            self.archive.flush();
            self.ahead = Some(Ahead::new(std::mem::replace(&mut self.archive.hash, Hash::new())));
        }
        if let Some(ahead) = &mut self.ahead {
            return ahead.file(&self.path, known, self.guide);
        }
        let changed = self.archive.file(&self.path, known).map_err(self.io("opening"))?;
        self.newest = self.newest.max(changed);
        Ok(())
    }

    fn other_node(&mut self, kind: FileKind, depth: usize) -> Result<(), NarError> {
        let changed = sys::change_time(&self.path).map_err(self.io(STATUS))?;
        self.newest = self.newest.max(changed);
        self.word(b"(");
        self.word(b"type");
        match kind {
            FileKind::Dir => {
                self.word(b"directory");
                self.entries(depth + 1)
            }
            FileKind::Link => {
                self.word(b"symlink");
                self.word(b"target");
                let target = sys::read_link(&self.path).map_err(self.io("reading symbolic link"))?;
                self.word(&target);
                Ok(())
            }
            _ => Err(NarError::Msg(format!("file '{}' has an unsupported type", self.shown_path()))),
        }
    }

    fn shown_path(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }

    fn check_names(&self, entries: &[(Vec<u8>, FileKind)]) -> Result<(), NarError> {
        let same = entries.windows(2).filter(|pair| name_in_archive(&pair[0].0) == name_in_archive(&pair[1].0));
        let same = same.min_by_key(|pair| &pair[1].0);
        same.map_or(Ok(()), |pair| {
            let path = |i: usize| String::from_utf8_lossy(&[&self.path[..], b"/", &pair[i].0].concat()).into_owned();
            Err(NarError::Msg(format!("file name collision between '{}' and '{}'", path(0), path(1))))
        })
    }

    fn entries(&mut self, depth: usize) -> Result<(), NarError> {
        if depth >= MAX_DEPTH {
            let path = self.shown_path();
            return Err(NarError::Msg(format!("path '{path}' exceeds maximum NAR directory depth of {MAX_DEPTH}")));
        }
        let mut entries = sys::read_dir(&self.path).map_err(self.io("opening directory"))?;
        entries.sort_unstable_by(|(a, _), (b, _)| name_in_archive(a).cmp(name_in_archive(b)).then_with(|| a.cmp(b)));
        if HAS_CASE_HACK {
            self.check_names(&entries)?;
        }
        let folder = self.path.len();
        let mut needs_state = self.guide.needs_state();
        for (name, kind) in entries {
            if self.path != b"/" {
                self.path.push(b'/');
            }
            let (name, mark) = name.split_at(name_in_archive(&name).len());
            self.path.extend_from_slice(name);
            let mut shown = kind;
            // One file is enough to see that a folder can be read, but not searched. Without its mark, a path is that of another file.
            if needs_state || HAS_CASE_HACK && !mark.is_empty() && self.guide.needs_state() {
                shown = sys::lstat(&self.path).map_err(self.io(STATUS))?;
                needs_state = false;
            }
            let known = match self.guide.part(&self.path[self.root..], shown).map_err(|Failed| NarError::Failed)? {
                Part::Out => {
                    self.path.truncate(folder);
                    continue;
                }
                Part::Known(file) if mark.is_empty() => Some(file),
                Part::In | Part::Known(_) => None,
            };
            self.path.extend_from_slice(mark);
            for word in [&b"entry"[..], b"(", b"name", name, b"node"] {
                self.word(word);
            }
            self.node(kind, known, depth)?;
            self.word(b")");
            self.path.truncate(folder);
        }
        Ok(())
    }
}

impl Vm {
    /// Makes the error of the evaluator from the error of a walk.
    #[cold]
    pub fn fail_nar(&mut self, error: NarError) -> Failed {
        match error {
            NarError::Failed => Failed,
            NarError::Late => {
                self.note_order("a file that failed after a filter has seen later ones");
                self.stop();
                Failed
            }
            NarError::Msg(msg) => self.failed(Class::Io, msg),
            NarError::Io(doing, path, error) => {
                // Nix copies the path without links in its folders.
                let path = match self.resolved(&path, false) {
                    Ok(path) => path,
                    Err(failed) => return failed,
                };
                if is_missing(&error) { self.fail_no_path(&path) } else { self.fail_io(doing, &path, error) }
            }
        }
    }
}

/// A name that is only the mark of the setting has no text in an archive. The filter then gets the path of the folder.
pub fn file_for_filter(file: &[u8]) -> &[u8] {
    if HAS_CASE_HACK { file.strip_suffix(b"/").unwrap_or(file) } else { file }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;

    /// The hash is from `nix hash path` of Nix 2.36.0 on macOS.
    #[cfg(target_os = "macos")]
    #[test]
    fn names_with_the_case_hack() {
        let dir = std::env::temp_dir().join(format!("nixeval-case-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a~nix~case~hack~1")).unwrap();
        for (name, text) in [("A", "1"), ("b", "2"), ("a~nix~case~hack~1/X", "3"), ("B~nix~case~hack~1", "4")] {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let path = dir.clone().into_os_string().into_vec();
        let mut seen = Vec::new();
        let mut see = |path: &[u8], _: FileKind| {
            seen.push(String::from_utf8_lossy(path).into_owned());
            Ok(Part::In)
        };
        let hash = nar_hash(&path, &mut Vec::new(), &mut see).unwrap().digest.base16();
        assert_eq!(seen, ["/A", "/B", "/a", "/a~nix~case~hack~1/X", "/b"]);
        assert_eq!(hash, "f62411ab5eade18c4998eb30b1aea246dd4655c7e03226879408fcacce67a49f");
        // Nix goes through the names as they are in the folder, and stops at the first one that comes again.
        for name in ["x", "xy", "xy~nix~case~hack~1", "x~nix~case~hack~1"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let error = nar_hash(&path, &mut Vec::new(), &mut |_: &[u8], _: FileKind| Ok(Part::In)).unwrap_err();
        let shown = dir.display();
        let want = format!("file name collision between '{shown}/xy' and '{shown}/xy~nix~case~hack~1'");
        assert!(matches!(error, NarError::Msg(text) if text == want));
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
        let hash = |guide: &mut dyn Guide| nar_hash(&path, &mut Vec::new(), guide).unwrap().digest.base16();
        let all = hash(&mut |_: &[u8], _: FileKind| Ok(Part::In));
        let mut seen = Vec::new();
        let some = hash(&mut |path: &[u8], kind: FileKind| {
            seen.push(String::from_utf8_lossy(path).into_owned());
            Ok((kind != FileKind::Dir).into())
        });
        let known = hash(&mut |path: &[u8], _: FileKind| {
            Ok(match path {
                b"/sub" => Part::Known(Known { text: b"x", executable: false }),
                b"/run" => Part::Known(Known { text: b"#!/bin/sh\n", executable: true }),
                _ => Part::In,
            })
        });
        let of_file =
            nar_hash(&[&path[..], b"/sub"].concat(), &mut Vec::new(), &mut |_: &[u8], _: FileKind| Ok(Part::In));
        let of_file = of_file.unwrap().digest;
        let link = |link| {
            nar_hash_of(&[&path[..], b"/link"].concat(), link, &mut Vec::new(), &mut |_: &[u8], _: FileKind| {
                Ok(Part::In)
            })
        };
        assert!(link(false).unwrap().is_none() && link(true).unwrap().is_some());
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(known, all);
        assert_eq!(seen, ["/empty", "/link", "/run", "/sub", "/sub.d"]);
        assert_eq!(of_file, nar_hash_of_text(b"x"));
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
