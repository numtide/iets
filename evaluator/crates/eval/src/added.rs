//! The files that the evaluator sees: those on the disk, and the store objects that this evaluation computed but did not
//! write.

use std::borrow::Cow;
use std::io::ErrorKind;
use std::sync::{Arc, Mutex, PoisonError};

use crate::ahead::{MOST_AT_ONCE, Pace};
use crate::builtins::messages;
use crate::ctx::{Elem, tag};
use crate::error::{Class, Failed, Msg};
use crate::files::{STATUS, base_name, joined, parent};
use crate::hash::{Algo, Digest, hash, is_nix32};
use crate::internal::{self, inner_path, plain_path};
use crate::maps::{HashMap, HashSet};
use crate::nar::{Guide, Part, Tree, file_for_filter, nar_hash_of, nar_hash_of_files, nar_hash_of_text};
use crate::par::{Parts, Work};
use crate::spath::{self, HASH_DIGITS, Method};
use crate::store::{References, Store, Trouble};
use crate::sys::{self, FileKind};
use crate::vm::Vm;
use crate::word::*;
use native::host::{Given, Source, Valid};

/// The files of a tree that a filter kept, as paths that start with the slash of its root.
pub(crate) type Kept = Option<Arc<HashSet<Vec<u8>>>>;

enum Object {
    Text {
        text: &'static [u8],
        references: CtxId,
    },
    /// A folder of the evaluator itself, with the texts of its files.
    Texts {
        names: &'static [&'static [u8]],
        texts: Vec<&'static [u8]>,
        references: CtxId,
    },
    Tree {
        source: Vec<u8>,
        kept: Kept,
        references: CtxId,
    },
}

impl Object {
    fn kept_names(&self) -> Option<Vec<&[u8]>> {
        match self {
            Object::Tree { kept: Some(kept), .. } => Some(kept.iter().map(Vec::as_slice).collect()),
            _ => None,
        }
    }

    fn references(&self) -> CtxId {
        match self {
            Object::Text { references, .. } | Object::Texts { references, .. } | Object::Tree { references, .. } => {
                *references
            }
        }
    }
}

/// The lock of `Files` is for this, too.
pub struct Added {
    /// By their store paths.
    objects: HashMap<Vec<u8>, Object>,
    /// The source trees of flakes among them. Nix has a mount for each.
    mounts: HashSet<Vec<u8>>,
    /// The store paths that pure evaluation may read.
    allowed: HashSet<Vec<u8>>,
    /// The references of objects on the disk. It is `None` for an object that is not valid.
    stored: HashMap<Vec<u8>, Option<CtxId>>,
    /// See `Vm::is_only_shown`.
    shown: HashSet<Vec<u8>>,
    /// Behind a lock of its own, as an answer can take 20 ms.
    store: Mutex<Store>,
    /// Folders without the links in them.
    folders: HashMap<Vec<u8>, Vec<u8>>,
    /// The copies of whole files and folders that the host has, by path, method and name. Nix keeps the first one of each until
    /// the end of the process, also if the source changes.
    sources: HashMap<(Vec<u8>, Method, Vec<u8>), Sym>,
    /// The objects that the host has, and whether it only keeps one until `need_object`.
    given: Parts<HashMap<Sym, bool>>,
}

/// Where the bytes of a file are.
pub enum Located<'p> {
    Disk(Cow<'p, [u8]>),
    Text(&'static [u8]),
    /// The files in a folder of the evaluator itself.
    Names(&'static [&'static [u8]]),
    Nothing,
}

/// What `add_tree` needs to know beside the path.
pub struct Adding<'n> {
    pub name: &'n [u8],
    pub method: Method,
    /// A function of Nix, or `NONE`.
    pub filter: Word,
    pub references: CtxId,
    /// Whether a link as the source is what the evaluation wants.
    pub link: bool,
}

const ENOTDIR: i32 = 20;
const EISDIR: i32 = 21;

/// The limit of Nix for a chain of links.
const MAX_LINKS: usize = 1024;

/// On macOS, a file system can find a file by another form of its name, and a copy can have other names than its source. So the
/// evaluator reads the copy there, as Nix does everywhere, and it waits for the copy.
const READS_COPIES: bool = cfg!(target_os = "macos");

pub(crate) fn is_kept(kept: &Kept, rest: &[u8]) -> bool {
    kept.as_ref().is_none_or(|kept| rest.is_empty() || kept.contains(rest))
}

pub(crate) fn is_missing(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

impl Added {
    pub fn new() -> Added {
        Added {
            objects: HashMap::default(),
            mounts: HashSet::default(),
            allowed: HashSet::default(),
            stored: HashMap::default(),
            shown: HashSet::default(),
            store: Mutex::default(),
            folders: HashMap::default(),
            sources: HashMap::default(),
            given: Parts::new(),
        }
    }

    /// What is on the disk can be another one from now on.
    pub(crate) fn forget_files(&mut self) {
        self.objects.clear();
        self.stored.clear();
        self.shown.clear();
        self.folders.clear();
    }

    fn locate<'p>(&self, store: &[u8], path: &'p [u8]) -> Located<'p> {
        if self.objects.is_empty() {
            return Located::Disk(path.into());
        }
        let Some((object, rest)) = spath::split(store, path) else { return Located::Disk(path.into()) };
        match self.objects.get(object) {
            None => Located::Disk(path.into()),
            Some(Object::Tree { .. }) if self.is_read_as_copy(object) => Located::Disk(path.into()),
            Some(Object::Text { text, .. }) if rest.is_empty() => Located::Text(text),
            Some(Object::Texts { names, .. }) if rest.is_empty() => Located::Names(names),
            Some(Object::Texts { names, texts, .. }) => {
                let at = names.iter().position(|name| rest.strip_prefix(b"/") == Some(name));
                at.map_or(Located::Nothing, |at| Located::Text(texts[at]))
            }
            Some(Object::Tree { source, kept, .. }) if is_kept(kept, rest) => {
                Located::Disk([&source[..], rest].concat().into())
            }
            Some(_) => Located::Nothing,
        }
    }

    /// Nix reads a mount from its source.
    fn is_read_as_copy(&self, object: &[u8]) -> bool {
        READS_COPIES && native::host::is_there() && !self.mounts.contains(object)
    }

    /// The filter that hides files below a path.
    fn kept_below(&self, store: &[u8], path: &[u8]) -> (Kept, Vec<u8>) {
        match spath::split(store, path) {
            Some((object, rest)) => match self.objects.get(object) {
                Some(Object::Tree { kept, .. }) if !self.is_read_as_copy(object) => (kept.clone(), rest.to_vec()),
                _ => (None, Vec::new()),
            },
            None => (None, Vec::new()),
        }
    }
}

/// The files of a tree that becomes a store object.
struct Files<'a> {
    vm: &'a mut Vm,
    path: &'a [u8],
    /// Where the tree is on the disk.
    source: &'a [u8],
    /// The files that are there for the evaluation, below `rest`.
    hidden: Kept,
    rest: &'a [u8],
    filter: Word,
    /// Those that are a part of the object, if anything can be missing in it.
    kept: Option<HashSet<Vec<u8>>>,
    is_ahead: bool,
}

impl Files<'_> {
    /// `None`: it is a link, and `link` is not set.
    fn hash(&mut self, link: bool) -> Result<Option<Tree>, Failed> {
        let mut buffer = std::mem::take(&mut self.vm.ops.buffer);
        let tree = nar_hash_of(self.source, link, &mut buffer, self);
        self.vm.ops.buffer = buffer;
        tree.map_err(|error| self.vm.fail_nar(error))
    }

    fn keeps(&mut self, file: &[u8], kind: FileKind) -> Result<bool, Failed> {
        let is_there = self.hidden.is_none() || is_kept(&self.hidden, &[self.rest, file].concat());
        Ok(is_there && (self.filter == NONE || self.vm.filter_keeps(self.filter, self.path, file, kind)?))
    }

    /// The text of a file that the evaluator has read already.
    fn known(&self, file: &[u8], kind: FileKind) -> Part {
        if !file.ends_with(b".nix") || !matches!(kind, FileKind::Regular { .. }) {
            return Part::In;
        }
        let path = [self.source, file].concat();
        let _lock = self.vm.files.lock();
        self.vm.files.known.get(&path[..]).map_or(Part::In, |&file| Part::Known(file))
    }
}

impl Guide for Files<'_> {
    fn part(&mut self, file: &[u8], kind: FileKind) -> Result<Part, Failed> {
        if !self.keeps(file, kind)? {
            return Ok(Part::Out);
        }
        // Nix fails here, before it asks the filter about another file.
        if self.is_ahead && self.filter != NONE && !sys::is_readable(&[self.source, file].concat(), kind) {
            self.vm.need_order("a file that nobody can read, before the next question to a filter")?;
        }
        if let Some(kept) = &mut self.kept {
            kept.insert(file.to_vec());
        }
        Ok(self.known(file, kind))
    }

    fn needs_state(&self) -> bool {
        self.filter != NONE
    }

    fn start_sharing(&mut self) -> bool {
        self.is_ahead = self.vm.start_ahead();
        self.is_ahead
    }

    fn share(&mut self, work: Work) {
        self.vm.offer_work(work);
    }
}

impl Vm {
    fn locate<'p>(&self, path: &'p [u8]) -> Located<'p> {
        let _lock = self.files.lock();
        self.files.added.locate(&self.options.store_dir, path)
    }

    /// Where a file is, if the evaluation may read it. `follow` says whether the last part can be a link to follow.
    pub fn access<'p>(&mut self, path: &'p [u8], follow: bool) -> Result<Located<'p>, Failed> {
        if let Some(file) = internal::find(path) {
            return Ok(Located::Text(file.text));
        }
        if inner_path(path).is_some() {
            return Ok(internal::names_in(path).map_or(Located::Nothing, Located::Names));
        }
        if path.ends_with(b".drv") {
            self.prepare_derivation(path)?;
        } else if READS_COPIES {
            self.prepare_copy(path)?;
        }
        // A host follows no links.
        if !self.options.pure && !native::host::is_there() {
            return Ok(self.locate(path));
        }
        let path = self.resolved(path, follow)?;
        self.check_allowed(&path)?;
        Ok(match self.locate(&path) {
            Located::Disk(path) => Located::Disk(path.into_owned().into()),
            Located::Text(text) => Located::Text(text),
            Located::Names(names) => Located::Names(names),
            Located::Nothing => Located::Nothing,
        })
    }

    /// `access` for a builtin that reads a file. Nix follows the links before it reads: `realisePath` in N/primops.cc.
    pub(crate) fn access_to_read<'p>(&mut self, path: &'p [u8]) -> Result<Located<'p>, Failed> {
        self.access(path, true).inspect_err(|_| {
            if self.error.current.class.is_of_file() {
                self.trace_reading(path);
            }
        })
    }

    #[cold]
    fn trace_reading(&mut self, path: &[u8]) {
        self.trace(Msg::new("while realising the context of path '").bytes(path).text("'"), None);
    }

    /// Nix writes each derivation to its store, so an expression can read it. A host has them all, and only it knows who may
    /// read one, but it does not show one that a helper made too early.
    fn prepare_derivation(&mut self, path: &[u8]) -> Result<(), Failed> {
        if !native::host::is_there() {
            return self.add_made_derivation(path);
        }
        let drv = self.syms.intern(path);
        if self.is_helper() && self.is_kept_by_host(drv) { self.need_main() } else { Ok(()) }
    }

    /// The host has not written what a helper made too early.
    fn prepare_copy(&mut self, path: &[u8]) -> Result<(), Failed> {
        if !self.is_helper() {
            return Ok(());
        }
        let Some((object, _)) = spath::split(&self.options.store_dir, path) else { return Ok(()) };
        let object = object.to_vec();
        let object = self.syms.intern(&object);
        if self.is_kept_by_host(object) { self.need_main() } else { Ok(()) }
    }

    fn add_made_derivation(&mut self, path: &[u8]) -> Result<(), Failed> {
        let drv = self.syms.intern(path);
        if self.options.read_only || self.is_added(drv) {
            return Ok(());
        }
        let Some(text) = self.derivation_text(drv)? else { return Ok(()) };
        let references = self.references_of(drv)?.into_iter().map(|item| Elem { item, tag: tag::PATH }).collect();
        let object = Object::Text { text: text.leak(), references: self.ctxs.from_elems(references) };
        // Pure evaluation can import it, but not read it.
        let _lock = self.files.lock();
        self.files.added.objects.insert(path.to_vec(), object);
        Ok(())
    }

    pub fn is_allowed(&self, path: &[u8]) -> bool {
        if !self.options.pure || native::host::is_there() || inner_path(path).is_some() {
            return true;
        }
        let store = &self.options.store_dir[..];
        let _lock = self.files.lock();
        match spath::split(store, path) {
            Some((object, _)) => self.files.added.allowed.contains(object),
            // The folders above an allowed path are allowed.
            None if self.files.added.allowed.is_empty() => false,
            None => path == b"/" || store.strip_prefix(path).is_some_and(|rest| matches!(rest, [] | [b'/', ..])),
        }
    }

    fn check_allowed(&mut self, path: &[u8]) -> Result<(), Failed> {
        if self.is_allowed(path) {
            return Ok(());
        }
        let msg = Msg::new("access to absolute path '").bytes(path);
        let msg = msg.text("' is forbidden in pure evaluation mode (use '--impure' to override)");
        Err(self.failed(Class::Forbidden, msg))
    }

    /// Lets pure evaluation read a store object.
    pub fn allow(&mut self, path: &[u8]) {
        if self.options.pure {
            let _lock = self.files.lock();
            self.files.added.allowed.insert(path.to_vec());
        }
    }

    /// The path without links in its folders, and with `last` none at its end. A part that does not exist stays.
    pub fn resolved(&mut self, path: &[u8], last: bool) -> Result<Vec<u8>, Failed> {
        self.check_allowed(path)?;
        if path == b"/" {
            return Ok(path.to_vec());
        }
        let folder = self.resolved_folder(parent(path), path)?;
        self.walk(folder, base_name(path), last, path)
    }

    /// `whole` is the path in messages.
    fn resolved_folder(&mut self, folder: &[u8], whole: &[u8]) -> Result<Vec<u8>, Failed> {
        if folder == b"/" {
            return Ok(folder.to_vec());
        }
        let known = {
            let _lock = self.files.lock();
            self.files.added.folders.get(folder).cloned()
        };
        if let Some(found) = known {
            return Ok(found);
        }
        let above = self.resolved_folder(parent(folder), whole)?;
        let found = self.walk(above, base_name(folder), true, whole)?;
        let _lock = self.files.lock();
        self.files.added.folders.insert(folder.to_vec(), found.clone());
        Ok(found)
    }

    /// Goes from a folder without links along `rest`, and follows each link. With `last`, the last part can be one, too.
    fn walk(&mut self, mut path: Vec<u8>, rest: &[u8], last: bool, whole: &[u8]) -> Result<Vec<u8>, Failed> {
        let mut parts: Vec<Vec<u8>> = parts_reversed(rest);
        let mut links = 0;
        while let Some(part) = parts.pop() {
            path = joined(&path, &part);
            if part == b".." || !last && parts.is_empty() {
                continue;
            }
            if let Some(target) = self.link_target(&path)? {
                links += 1;
                if links > MAX_LINKS {
                    let msg = Msg::new("infinite symlink recursion in path '").bytes(whole).text("'");
                    return Err(self.failed(Class::Io, msg));
                }
                path = if target.starts_with(b"/") { b"/".to_vec() } else { parent(&path).to_vec() };
                parts.extend(parts_reversed(&target));
            }
        }
        Ok(path)
    }

    /// The text of a link, or `None` if the file is no link. The folders of `path` have no links.
    fn link_target(&mut self, path: &[u8]) -> Result<Option<Vec<u8>>, Failed> {
        self.check_allowed(path)?;
        let Located::Disk(real) = self.locate(path) else { return Ok(None) };
        match sys::lstat(&real) {
            Ok(FileKind::Link) => {}
            Ok(_) => return Ok(None),
            Err(error) if is_missing(&error) => return Ok(None),
            Err(error) => return Err(self.fail_io(STATUS, path, error)),
        }
        sys::read_link(&real).map(Some).map_err(|error| self.fail_io("reading symbolic link", path, error))
    }

    /// The text of a file that is a link.
    pub(crate) fn read_link(&mut self, path: &[u8]) -> Result<Vec<u8>, Failed> {
        let Located::Disk(real) = self.access(path, false)? else { return Err(self.fail_no_path(path)) };
        sys::read_link(&real).map_err(|error| self.fail_io("reading symbolic link", path, error))
    }

    /// The kind of a file, or `None` if there is none.
    pub fn file_kind(&mut self, path: &[u8], follow: bool) -> Result<Option<FileKind>, Failed> {
        let found = match self.access(path, follow)? {
            Located::Disk(real) => {
                if follow {
                    sys::stat(&real)
                } else {
                    sys::lstat(&real)
                }
            }
            Located::Text(_) => Ok(FileKind::Regular { executable: false }),
            Located::Names(_) => Ok(FileKind::Dir),
            Located::Nothing => return Ok(None),
        };
        match found {
            Ok(kind) => Ok(Some(kind)),
            Err(error) if is_missing(&error) => Ok(None),
            Err(error) => {
                // A loop of links has an error of its own.
                self.resolved(path, follow)?;
                Err(self.fail_io(STATUS, path, error))
            }
        }
    }

    pub fn file_text(&mut self, path: &[u8]) -> Result<Cow<'static, [u8]>, Failed> {
        self.read_file(path, |file| sys::read_source(file).map(Cow::Owned), Cow::Borrowed)
    }

    pub(crate) fn file_digest(&mut self, path: &[u8], algo: Algo) -> Result<Digest, Failed> {
        let digest =
            self.read_file(path, |file| sys::hash_file(file, algo).map(|(digest, _)| digest), |text| hash(algo, text))?;
        self.go_on_ahead()?;
        Ok(digest)
    }

    /// `read` gets the path on the disk, and `known` gets the text of a file that is only in memory.
    fn read_file<T>(
        &mut self,
        path: &[u8],
        read: impl FnOnce(&[u8]) -> std::io::Result<T>,
        known: impl FnOnce(&'static [u8]) -> T,
    ) -> Result<T, Failed> {
        match self.access_to_read(path)? {
            Located::Disk(real) => {
                self.ask_to_read(&real, MOST_AT_ONCE)?;
                read(&real).map_err(|error| self.fail_read("opening", path, error))
            }
            Located::Text(text) => Ok(known(text)),
            Located::Names(_) => Err(self.fail_in_memory(path, "is not a regular file")),
            Located::Nothing => Err(self.fail_absent(path)),
        }
    }

    /// The names in a folder with their kinds, in no order.
    pub fn folder_files(&mut self, path: &[u8]) -> Result<Vec<(Vec<u8>, FileKind)>, Failed> {
        let real = match self.access_to_read(path)? {
            Located::Disk(real) => real,
            Located::Names(names) => {
                let kind = FileKind::Regular { executable: false };
                return Ok(names.iter().map(|name| (name.to_vec(), kind)).collect());
            }
            Located::Text(_) if inner_path(path).is_some() => {
                return Err(self.fail_in_memory(path, "is not a directory"));
            }
            Located::Text(_) => {
                return Err(self.fail_io("opening directory", path, ErrorKind::NotADirectory.into()));
            }
            Located::Nothing => return Err(self.fail_absent(path)),
        };
        self.ask_to_list(&real)?;
        let mut files = match sys::read_dir(&real) {
            Ok(files) => files,
            Err(error) => return Err(self.fail_read("opening directory", path, error)),
        };
        let (kept, rest) = self.kept_below(path);
        if kept.is_some() {
            files.retain(|(name, _)| is_kept(&kept, &[&rest[..], b"/", name].concat()));
        }
        Ok(files)
    }

    /// Before a list of the store or a copy of it: only after the evaluation before it, the store has all of its new objects.
    fn ask_to_list(&mut self, path: &[u8]) -> Result<(), Failed> {
        let is_store = self.options.store_dir.strip_prefix(path).is_some_and(|rest| matches!(rest, [] | [b'/', ..]));
        if self.is_helper() && (is_store || path == b"/") { self.need_main() } else { Ok(()) }
    }

    fn kept_below(&self, path: &[u8]) -> (Kept, Vec<u8>) {
        let _lock = self.files.lock();
        self.files.added.kept_below(&self.options.store_dir, path)
    }

    #[cold]
    fn fail_in_memory(&mut self, path: &[u8], why: &str) -> Failed {
        self.failed(Class::Io, Msg::new("file '").path(path).text("' ").text(why))
    }

    /// For an operation that reads. Nix has another message for the files that it keeps in memory.
    #[cold]
    pub(crate) fn fail_absent(&mut self, path: &[u8]) -> Failed {
        if inner_path(path).is_some() { self.fail_in_memory(path, "does not exist") } else { self.fail_no_path(path) }
    }

    #[cold]
    pub(crate) fn fail_read(&mut self, doing: &str, path: &[u8], mut error: std::io::Error) -> Failed {
        let Ok(path) = self.resolved(path, true) else {
            self.trace_reading(path);
            return Failed;
        };
        match self.failure_of_copy(doing, &path) {
            Ok(of_copy) => error = of_copy.unwrap_or(error),
            Err(failed) => return failed,
        }
        if let Some(number) = native::host::number_of(&error) {
            if !self.is_helper() {
                self.note_unread(&path, number);
            }
            return self.fail_host_file(number);
        }
        let msg = match error.raw_os_error() {
            Some(EISDIR) if path == b"/" => Msg::new("'/' is not a regular file"),
            Some(EISDIR) => Msg::new("file '").bytes(&path).text("' is not a regular file"),
            Some(ENOTDIR) if sys::stat(&path).is_ok() => Msg::new("'").bytes(&path).text("' is not a directory"),
            _ if is_missing(&error) => return self.fail_no_path(&path),
            _ if sys::lstat(&path).is_err() => return self.fail_io(STATUS, &path, error),
            _ => return self.fail_io(doing, &path, error),
        };
        self.failed(Class::Io, msg)
    }

    /// The error for the copy of a file in the store of the host. The core reads the source, and the error names that.
    fn failure_of_copy(&mut self, doing: &str, path: &[u8]) -> Result<Option<std::io::Error>, Failed> {
        let is_there = native::host::is_there() && !self.options.read_only;
        if !is_there || !matches!(self.locate(path), Located::Disk(real) if *real != *path) {
            return Ok(None);
        }
        self.need_main()?;
        Ok(match doing {
            "opening directory" => sys::read_dir(path).err(),
            _ => sys::hash_file(path, Algo::Sha256).err(),
        })
    }

    /// Whether the store has the object. With `--readonly-mode`, it does not get a derivation of this evaluation.
    pub(crate) fn is_valid(&mut self, path: Sym) -> Result<bool, Failed> {
        let is_new = self.is_added(path) || !self.options.read_only && self.is_made(path);
        Ok(is_new || self.is_stored(path)?)
    }

    /// Whether only the host can make the object valid, which Nix does in `ensurePath`: it gets it from another store.
    pub(crate) fn is_missing_object(&mut self, path: Sym) -> Result<bool, Failed> {
        Ok(native::host::is_there() && !self.options.read_only && !self.is_valid(path)?)
    }

    /// Whether the store does not have this valid object. It can have it since the last question.
    pub(crate) fn is_only_shown(&self, path: Sym) -> bool {
        let _lock = self.files.lock();
        !self.options.read_only && self.files.added.shown.contains(self.syms.text(path))
    }

    /// Whether the store had the object before this evaluation.
    pub(crate) fn is_stored(&mut self, path: Sym) -> Result<bool, Failed> {
        let text = self.syms.text(path).to_vec();
        match self.stored_references(&text) {
            Ok(references) => Ok(references.is_some() && !self.is_only_named(path)?),
            Err(trouble) => Err(self.fail_store(&text, trouble)),
        }
    }

    /// Nix asks the store about each object that it imports. The answer changes nothing, but without a daemon it is an error, and
    /// mostly that of the whole evaluation. One answer is enough.
    pub(crate) fn need_store(&mut self, path: &[u8]) -> Result<(), Failed> {
        if !native::host::is_there() || self.is_helper() {
            return Ok(());
        }
        let has_answered = {
            let _lock = self.files.lock();
            !self.files.added.stored.is_empty()
        };
        if !has_answered {
            let object = self.syms.intern(path);
            self.is_stored(object)?;
        }
        Ok(())
    }

    /// Whether the host knows the object only from this evaluation, and does not write it.
    fn is_only_named(&mut self, path: Sym) -> Result<bool, Failed> {
        Ok(self.options.read_only && self.is_given(path) && !self.host_has_object(path)?)
    }

    /// Whether this evaluation made the store object.
    pub fn is_added(&self, path: Sym) -> bool {
        let _lock = self.files.lock();
        self.files.added.objects.contains_key(self.syms.text(path))
    }

    /// `add_tree` for the file that the path leads to. Another process can put a link there after `resolved`. Nix copies the
    /// source at once, but here its hash comes in between.
    pub(crate) fn add_resolved_tree(&mut self, path: &[u8], adding: &Adding) -> Result<Sym, Failed> {
        for _ in 0..MAX_LINKS {
            let resolved = self.resolved(path, true)?;
            if let Some(item) = self.add_tree(&resolved, adding)? {
                return Ok(item);
            }
        }
        Err(self.failed(Class::Io, Msg::new("path '").path(path).text("' is a symlink")))
    }

    /// Computes the store path of a file or a folder, and remembers where its bytes are. `None`: it is a link, which
    /// `adding` does not want.
    pub(crate) fn add_tree(&mut self, path: &[u8], adding: &Adding) -> Result<Option<Sym>, Failed> {
        if !native::host::is_there() || adding.filter != NONE || adding.references != 0 {
            return self.add_new_tree(path, adding);
        }
        let key = (path.to_vec(), adding.method, adding.name.to_vec());
        let known = {
            let _lock = self.files.lock();
            self.files.added.sources.get(&key).copied()
        };
        if let Some(item) = known {
            self.use_object(item);
            return Ok(Some(item));
        }
        let Some(item) = self.add_new_tree(path, adding)? else { return Ok(None) };
        let _lock = self.files.lock();
        Ok(Some(*self.files.added.sources.entry(key).or_insert(item)))
    }

    fn add_new_tree(&mut self, path: &[u8], adding: &Adding) -> Result<Option<Sym>, Failed> {
        let source = match self.access(path, false)? {
            Located::Disk(real) => real,
            Located::Text(text) => {
                let digest =
                    if adding.method == Method::Nar { nar_hash_of_text(text) } else { hash(Algo::Sha256, text) };
                if native::host::is_there() {
                    return Err(self.leave_to_host("a copy of a file that is only in memory"));
                }
                self.go_on_ahead()?;
                let object = Object::Text { text, references: adding.references };
                return self.add_object(adding, &digest, object, None);
            }
            Located::Names(names) => return self.add_own_folder(path, names, adding),
            Located::Nothing if adding.method != Method::Nar => return Err(self.fail_absent(path)),
            Located::Nothing => return Err(self.fail_no_path(path)),
        };
        if native::host::is_there()
            && adding.filter == NONE
            && adding.references == 0
            && self.kept_below(path).0.is_none()
            && let Some(hash) = native::host::known_hash(path, adding.method == Method::Nar)
        {
            self.go_on_ahead()?;
            let object = Object::Tree { source: source.into_owned(), kept: None, references: 0 };
            return self.add_object(adding, &Digest::of_sha256(hash), object, None);
        }
        let mut kept = None;
        let size;
        let digest = if adding.method == Method::Nar {
            self.ask_to_list(&source)?;
            let Some((tree, new_kept)) = self.hash_tree(path, &source, adding)? else { return Ok(None) };
            (kept, size) = (new_kept, tree.size);
            tree.digest
        } else {
            self.ask_to_read(&source, MOST_AT_ONCE)?;
            let (digest, bytes) =
                sys::hash_file(&source, Algo::Sha256).map_err(|error| self.fail_read("opening", path, error))?;
            size = bytes;
            digest
        };
        // After a sign to end, a digest is wrong.
        self.go_on_ahead()?;
        let object = Object::Tree { source: source.into_owned(), kept, references: adding.references };
        self.add_object(adding, &digest, object, Some(size))
    }

    fn add_own_folder(&mut self, path: &[u8], names: &[&'static [u8]], adding: &Adding) -> Result<Option<Sym>, Failed> {
        if adding.method != Method::Nar {
            return Err(self.fail_in_memory(path, "is not a regular file"));
        }
        if native::host::is_there() {
            return Err(self.leave_to_host("a copy of a folder that is only in memory"));
        }
        let (mut kept, mut texts) = (Vec::new(), Vec::new());
        for &name in names {
            let file = [b"/", name].concat();
            let kind = FileKind::Regular { executable: false };
            if adding.filter != NONE && !self.filter_keeps(adding.filter, plain_path(path), &file, kind)? {
                continue;
            }
            if let Located::Text(text) = self.access(&[path, &file[..]].concat(), false)? {
                kept.push(name);
                texts.push(text);
            }
        }
        let digest = nar_hash_of_files(&kept, &texts);
        let object = Object::Texts { names: kept.leak(), texts, references: adding.references };
        self.add_object(adding, &digest, object, None)
    }

    fn hash_tree(&mut self, path: &[u8], source: &[u8], adding: &Adding) -> Result<Option<(Tree, Kept)>, Failed> {
        let filter = adding.filter;
        let (hidden, rest) = self.kept_below(path);
        let kept = (filter != NONE || hidden.is_some()).then(HashSet::default);
        let mut files = Files { vm: self, path, source, hidden, rest: &rest, filter, kept, is_ahead: false };
        let tree = files.hash(adding.link)?;
        let kept = files.kept.map(Arc::new);
        Ok(tree.map(|tree| (tree, kept)))
    }

    /// The hash of a folder, or of those of its files that are `kept`.
    pub(crate) fn hash_folder(&mut self, folder: &[u8], kept: Kept) -> Result<Tree, Failed> {
        let (hidden, rest) = (kept, &b""[..]);
        let mut files =
            Files { vm: self, path: folder, source: folder, hidden, rest, filter: NONE, kept: None, is_ahead: false };
        Ok(files.hash(true)?.expect("a link is fine, too"))
    }

    fn filter_keeps(&mut self, filter: Word, root: &[u8], file: &[u8], kind: FileKind) -> Result<bool, Failed> {
        let root = if root == b"/" { &b""[..] } else { root };
        let path = self.heap.string(&[root, file_for_filter(file)].concat(), 0);
        let kind = self.word_of_kind(kind);
        let kept = self.called(filter, &[path, kind])?;
        let kept = self.need_bool(kept);
        self.explain(kept, "while evaluating the return value of the path filter function")
    }

    /// The string for a kind of file.
    pub fn word_of_kind(&mut self, kind: FileKind) -> Word {
        let name: &[u8] = match kind {
            FileKind::Regular { .. } => b"regular",
            FileKind::Dir => b"directory",
            FileKind::Link => b"symlink",
            FileKind::Other => b"unknown",
        };
        sym_word(self.syms.intern(name))
    }

    fn add_object(
        &mut self,
        adding: &Adding,
        digest: &Digest,
        object: Object,
        size: Option<u64>,
    ) -> Result<Option<Sym>, Failed> {
        let mut path = self.fixed_path(adding.name, adding.method, digest, adding.references)?;
        let mut item = self.syms.intern(&path);
        if native::host::is_there() {
            let references: Vec<Sym> = self.ctxs.elems(object.references()).iter().map(|elem| elem.item).collect();
            let names = object.kept_names();
            let sum = size.map(|size| (*digest.bytes.first_chunk().expect("a SHA-256"), size));
            item = match &object {
                Object::Text { text, .. } => self.give_to_host(item, &references, Source::Text(text))?,
                Object::Tree { source, .. } if adding.method == Method::Flat => {
                    self.give_to_host(item, &references, Source::Flat(source, sum))?
                }
                Object::Tree { source, .. } => {
                    self.give_to_host(item, &references, Source::Tree(source, names.as_deref(), sum))?
                }
                Object::Texts { .. } => item,
            };
            let now = self.syms.text(item).to_vec();
            if now != path && !adding.link && self.file_kind(&now, false)? == Some(FileKind::Link) {
                return Ok(None);
            }
            path = now;
        }
        self.keep_object(&path, object);
        Ok(Some(item))
    }

    /// Gives a new object to the host, one time. No other thread sees the path before the host has the object. Returns the
    /// path, which is another one if the source has changed.
    pub(crate) fn give_to_host(&mut self, mut path: Sym, references: &[Sym], source: Source) -> Result<Sym, Failed> {
        for &reference in references {
            self.expect_used(reference);
        }
        let is_early = self.is_helper();
        let given = self.files.added.given.with(self.par.me, path, |given| {
            if given.contains_key(&path) {
                return Given::Good;
            }
            let references: Vec<&[u8]> = references.iter().map(|&path| self.syms.text(path)).collect();
            let answer = native::host::add(self.syms.text(path), &references, source, is_early);
            if matches!(answer, Given::Good) {
                given.insert(path, is_early);
            }
            answer
        });
        match given {
            Given::Good => {}
            Given::Changed(now) => {
                path = self.syms.intern(&now);
                self.files.added.given.with(self.par.me, path, |given| given.insert(path, is_early));
            }
            Given::TooEarly => self.need_main()?,
        }
        self.use_object(path);
        Ok(path)
    }

    /// The host lets the evaluation read a source that the store has already, and then does not look at `path`.
    pub(crate) fn show_stored_source(
        &mut self,
        item: Sym,
        path: &[u8],
        method: Method,
        references: CtxId,
    ) -> Result<(), Failed> {
        if native::host::is_there() {
            let references: Vec<Sym> = self.ctxs.elems(references).iter().map(|elem| elem.item).collect();
            let source = if method == Method::Flat { Source::Flat(path, None) } else { Source::Tree(path, None, None) };
            self.give_to_host(item, &references, source)?;
        }
        Ok(())
    }

    /// Whether the host has this object, but does not know if the evaluation needs it.
    pub(crate) fn is_kept_by_host(&self, path: Sym) -> bool {
        self.files.added.given.with(self.par.me, path, |given| given.get(&path) == Some(&true))
    }

    fn is_given(&self, path: Sym) -> bool {
        self.files.added.given.with(self.par.me, path, |given| given.contains_key(&path))
    }

    /// Says to the host that the evaluation needs an object that `is_kept_by_host`.
    pub(crate) fn need_object(&mut self, path: Sym) {
        self.files.added.given.with(self.par.me, path, |given| {
            if let Some(is_early @ true) = given.get_mut(&path) {
                *is_early = false;
                native::host::need(self.syms.text(path));
            }
        });
    }

    fn keep_object(&mut self, path: &[u8], object: Object) {
        self.allow(path);
        let _lock = self.files.lock();
        // Nix writes nothing then, so nobody can read the object.
        if self.options.read_only && !self.files.added.mounts.contains(path) {
            return;
        }
        self.files.added.objects.entry(path.to_vec()).or_insert(object);
    }

    /// Says that a store path has the files of a folder, or those of them that are `kept`.
    pub(crate) fn mount(&mut self, path: &[u8], source: Vec<u8>, kept: Kept) {
        let _lock = self.files.lock();
        self.files.added.mounts.insert(path.to_vec());
        self.keep_object(path, Object::Tree { source, kept, references: 0 });
    }

    pub(crate) fn is_mounted(&self, path: &[u8]) -> bool {
        let object = spath::split(&self.options.store_dir, path).map_or(path, |parts| parts.0);
        let _lock = self.files.lock();
        self.files.added.mounts.contains(object)
    }

    /// The path of an object that is known by its content.
    pub fn fixed_path(
        &mut self,
        name: &[u8],
        method: Method,
        digest: &Digest,
        references: CtxId,
    ) -> Result<Vec<u8>, Failed> {
        let elems = self.ctxs.elems(references);
        let mut references: Vec<&[u8]> = elems.iter().map(|elem| self.syms.text(elem.item)).collect();
        references.sort_unstable();
        let path = spath::fixed_path(&self.options.store_dir, method, digest, name, &references);
        path.map_err(|error| self.fail_name(error))
    }

    /// `builtins.toFile`
    pub fn add_text(&mut self, name: &[u8], text: &[u8], references: CtxId) -> Result<Sym, Failed> {
        self.ask_room(text.len())?;
        let digest = hash(Algo::Sha256, text);
        // After a sign to end, the digest is wrong.
        self.go_on_ahead()?;
        let path = self.fixed_path(name, Method::Text, &digest, references)?;
        let item = self.syms.intern(&path);
        if native::host::is_there() {
            let references: Vec<Sym> = self.ctxs.elems(references).iter().map(|elem| elem.item).collect();
            self.give_to_host(item, &references, Source::Text(text))?;
        }
        let _lock = self.files.lock();
        if !self.files.added.objects.contains_key(&path) {
            // `keep_object` does not keep it then.
            let text = if self.options.read_only { &[] } else { self.files.keep_text(text) };
            self.keep_object(&path, Object::Text { text, references });
        }
        Ok(item)
    }

    /// The references of a store object that is no derivation. It must be valid.
    pub(crate) fn references_of_file(&mut self, path: Sym) -> Result<CtxId, Failed> {
        let path = self.syms.text(path).to_vec();
        match self.references_if_valid(&path) {
            Ok(Some(references)) => Ok(references),
            Ok(None) => Err(self.fail_not_valid(&path)),
            Err(trouble) => Err(self.fail_store(&path, trouble)),
        }
    }

    #[cold]
    pub(crate) fn fail_not_valid(&mut self, path: &[u8]) -> Failed {
        self.failed(Class::Io, Msg::new("path '").bytes(path).text("' is not valid"))
    }

    /// The references as a context, or `None` if there is no such object.
    fn references_if_valid(&mut self, path: &[u8]) -> Result<Option<CtxId>, Trouble> {
        let known = {
            let _lock = self.files.lock();
            self.files.added.objects.get(path).map(Object::references)
        };
        match known {
            Some(references) => Ok(Some(references)),
            None => self.stored_references(path),
        }
    }

    /// Of an object that this evaluation reads. Nix takes no references if its store has an error.
    pub(crate) fn references_for_reading(&mut self, path: &[u8]) -> Result<CtxId, Failed> {
        match self.references_if_valid(path) {
            Ok(references) => Ok(references.unwrap_or(0)),
            Err(Trouble::Same(_) | Trouble::Host(_)) => Ok(0),
            Err(trouble) => Err(self.fail_store(path, trouble)),
        }
    }

    fn stored_references(&mut self, path: &[u8]) -> Result<Option<CtxId>, Trouble> {
        let known = {
            let _lock = self.files.lock();
            self.files.added.stored.get(path).copied()
        };
        if let Some(stored) = known {
            return Ok(stored);
        }
        let mut said = Vec::new();
        let answer = if native::host::is_there() {
            match native::host::references(path) {
                Ok(valid) => Ok(valid.map(|Valid { references, is_only_shown }| {
                    if is_only_shown {
                        let _lock = self.files.lock();
                        self.files.added.shown.insert(path.to_vec());
                    }
                    references
                })),
                Err(error) => Err(Trouble::Host(native::host::number_of(&error).expect("an error of the host"))),
            }
        } else {
            let mut store = self.files.added.store.lock().unwrap_or_else(PoisonError::into_inner);
            match self.is_helper() {
                true => store.known(&self.options.store, path).ok_or_else(|| Trouble::Own(String::new())),
                false => store.references(&self.options.store, path, &mut said),
            }
        };
        if self.is_helper() && !self.is_sure_answer(path, &answer) {
            return Err(Trouble::Own("the main thread asks".to_string()));
        }
        if !said.is_empty() && self.may_write() {
            said.iter().for_each(|text| messages::log(text));
        }
        let references = answer?.map(|paths| {
            let elem = |path: &Vec<u8>| Elem { item: self.syms.intern(path), tag: tag::PATH };
            let elems = paths.iter().map(elem).collect();
            self.ctxs.from_elems(elems)
        });
        // The host can make the object later.
        if references.is_some() || !native::host::is_there() {
            let _lock = self.files.lock();
            self.files.added.stored.insert(path.to_vec(), references);
        }
        Ok(references)
    }

    /// Whether the main thread gets the same answer later. The host can still make an object that is not valid now, and an object
    /// that a helper made too early is perhaps not there for Nix.
    fn is_sure_answer(&mut self, path: &[u8], answer: &References) -> bool {
        match answer {
            Ok(Some(_)) => {
                let path = self.syms.intern(path);
                !native::host::is_there() || !self.is_given(path)
            }
            Ok(None) => !native::host::is_there(),
            Err(_) => false,
        }
    }

    #[cold]
    fn fail_store(&mut self, path: &[u8], trouble: Trouble) -> Failed {
        if let Trouble::Host(number) = trouble {
            return self.fail_host_file(number);
        }
        // Only the first question gets the first error.
        if self.need_order("the first question to the store that failed").is_err() {
            return Failed;
        }
        match trouble {
            Trouble::Same(text) => self.failed(Class::Io, text),
            Trouble::Host(_) => unreachable!("see above"),
            Trouble::Own(text) => {
                let msg = Msg::new("cannot ask the store for '").bytes(path).text("': ").text(&text);
                self.fail_unsupported(msg)
            }
        }
    }

    /// Makes sure that the store objects of a context are there. The result is the text with the paths that a build gave, or
    /// the path of an object that is not valid.
    pub fn realise(&mut self, text: Vec<u8>, context: CtxId) -> Result<Result<Vec<u8>, Vec<u8>>, Failed> {
        let elems = self.sorted_context(context);
        if native::host::is_there() && elems.iter().any(|elem| elem.tag & 3 == tag::OUTPUT) {
            return self.realise_by_host(&text, context).map(Ok);
        }
        for elem in &elems {
            if !self.is_valid(elem.item)? {
                return Ok(Err(self.syms.text(elem.item).to_vec()));
            }
        }
        let outputs = elems.iter().filter(|elem| elem.tag & 3 == tag::OUTPUT);
        let outputs: Vec<(Sym, Sym)> = outputs.map(|elem| (elem.item, elem.tag >> 2)).collect();
        self.check_outputs(&outputs)?;
        for (drv, output) in outputs {
            self.need_output(drv, output)?;
        }
        Ok(Ok(text))
    }

    /// Only the first output has a message.
    fn check_outputs(&mut self, outputs: &[(Sym, Sym)]) -> Result<(), Failed> {
        if !self.options.refuse_outputs && !self.options.trace_outputs {
            return Ok(());
        }
        let names = outputs.iter().map(|&(drv, output)| (self.syms.text(drv), self.syms.text(output)));
        let Some((drv, output)) = names.min() else { return Ok(()) };
        let shown = String::from_utf8_lossy(&[drv, b"^", output].concat()).into_owned();
        if self.options.refuse_outputs {
            let why = "' during evaluation because the option 'allow-import-from-derivation' is disabled";
            let msg = Msg::new("cannot build '").shown(shown).text(why);
            return Err(self.failed(Class::Eval, msg));
        }
        self.warn(&format!("built '{shown}' during evaluation due to an import from derivation"));
        self.go_on()
    }

    /// Nix builds the output here. This evaluator can only use what is there already.
    fn need_output(&mut self, drv: Sym, output: Sym) -> Result<(), Failed> {
        let path = self.output_text(drv, output)?;
        let path = self.syms.intern(&path);
        if self.is_stored(path)? {
            if self.options.pure {
                for path in self.closure(vec![path])? {
                    self.allow(&self.syms.text(path).to_vec());
                }
            }
            return Ok(());
        }
        let msg = Msg::new("not supported yet: a build during the evaluation, of '").bytes(self.syms.text(drv));
        let msg = msg.text("^").bytes(self.syms.text(output)).text("'");
        Err(self.fail_unsupported(msg))
    }

    /// The context of the text of a file: the references of its store object that occur in the text.
    pub fn context_of_text(&mut self, path: &[u8], text: &[u8]) -> Result<CtxId, Failed> {
        let hashes = hash_parts(text);
        if hashes.is_empty() {
            return Ok(0);
        }
        let path = self.resolved(path, true)?;
        let Some((object, _)) = spath::split(&self.options.store_dir, &path) else { return Ok(0) };
        let references = self.references_for_reading(object)?;
        let elems = self.ctxs.elems(references).iter();
        let is_there =
            |elem: &&Elem| hashes.contains(spath::hash_part(&self.options.store_dir, self.syms.text(elem.item)));
        let elems = elems.filter(is_there).copied().collect();
        Ok(self.ctxs.from_elems(elems))
    }
}

/// The parts of a path, the last one first.
fn parts_reversed(path: &[u8]) -> Vec<Vec<u8>> {
    path.split(|&c| c == b'/').rev().filter(|part| !matches!(part, [] | [b'.'])).map(<[u8]>::to_vec).collect()
}

/// All parts of a text that can be the hash of a store path.
fn hash_parts(text: &[u8]) -> HashSet<&[u8]> {
    let mut parts = HashSet::default();
    let mut start = 0;
    let mut pace = Pace::default();
    while pace.goes_on(100)
        && let Some(part) = text.get(start..start + HASH_DIGITS)
    {
        match part.iter().rposition(|&c| !is_nix32(c)) {
            Some(other) => start += other + 1,
            None => {
                parts.insert(part);
                start += 1;
            }
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_hashes_in_texts() {
        let text = b"x /nix/store/0123456789abcdfghijklmnpqrsvwxyz-a 0123456789abcdfghijklmnpqrsvwxyze";
        assert_eq!(hash_parts(text).len(), 1);
        assert_eq!(hash_parts(&[b'0'; 31]).len(), 0);
        assert_eq!(hash_parts(b"0123456789abcdfghijklmnpqrsvwxyz0").len(), 2);
    }
}
