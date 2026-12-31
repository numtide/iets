//! Source files: import, search path, copies to the store.

use std::io::{ErrorKind, Result as IoResult};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::added::{Added, Adding, Located};
use crate::ahead::{MOST_CODE, must_end};
use crate::builtins::messages::Level;
use crate::check::CheckMode;
use crate::ctx::{Elem, Union, tag};
use crate::error::{Class, Failed, Msg, Place};
use crate::heap::Heap;
use crate::host::HOST_FILE;
use crate::image::Kept;
use crate::internal::{self, plain_path};
use crate::maps::HashMap;
use crate::nar::Known;
use crate::ops::Coerce;
use crate::padded::Padded;
use crate::par;
use crate::parse::{SyntaxError, canonical_path};
use crate::pos::Pos;
use crate::print::write_path;
use crate::spath::{self, Method};
use crate::sym;
use crate::sys::{self, FileKind, FileMap, SourceText, Texts, own_path};
use crate::table::Table;
use crate::vm::Vm;
use crate::word::*;

#[derive(Clone, Copy)]
pub struct File {
    /// What `__curPos` gives.
    pub path: &'static [u8],
    /// The path in messages.
    pub shown: &'static [u8],
    /// The folder for relative paths in the text.
    pub dir: &'static [u8],
    pub text: Padded<'static>,
    /// The left side of an `==` in an assertion is a file of its own. Then this is the place of the operator, else `NONE`.
    pub left_of: u32,
    /// For a file in the store: a hash of its text, or 0 if nobody needs it.
    pub stored: u64,
    /// See `FileMap::let_go`.
    pub(crate) map: Option<FileMap>,
}

/// The limit of Nix for a chain of links.
const MAX_LINKS: usize = 1024;

/// What a function did when the system gave an error. Nix writes the path in double quotes here.
pub(crate) const STATUS: &str = "getting status of";

/// The fields of `Vm` for this module. Each function that reads one of the maps has the lock.
pub struct Files {
    texts: Texts,
    files: Table<File>,
    /// The files that a thread compiles now.
    importing: Vec<Vec<u8>>,
    /// Changes when a thread is ready with one of these.
    ended_imports: AtomicU32,
    /// For each path that was imported, before and after the links are resolved.
    imported: HashMap<Vec<u8>, Import>,
    /// The code of files that `forget_files` forgot, by path. A file that changes and changes back has its first code.
    compiled: HashMap<Vec<u8>, Vec<(FileId, BodyId)>>,
    /// The results of the search, by the path that was tried.
    searched: HashMap<Vec<u8>, Option<Vec<u8>>>,
    /// Whether an entry of the search path exists.
    entries: HashMap<Vec<u8>, bool>,
    /// All files with code that can go into an image.
    kept: Vec<Kept>,
    copied: HashMap<Vec<u8>, (Sym, CtxId)>,
    /// Files of complete store objects, by their paths on the disk. Each is a regular file.
    pub(crate) known: HashMap<&'static [u8], Known>,
    pub(crate) added: Added,
}

#[derive(Clone, Copy)]
struct Import {
    /// The result.
    cell: Word,
    body: BodyId,
    file: FileId,
}

impl Files {
    /// Nix has no line for a definition in `derivation-internal.nix`.
    pub(crate) fn is_derivation_file(&self, f: FileId) -> bool {
        f != HOST_FILE && self.file(f).shown == internal::find(internal::DERIVATION).expect("a file").shown
    }

    pub fn new() -> IoResult<Files> {
        Ok(Files {
            texts: Texts::new()?,
            files: Table::shared("table of files", 1 << 22, 0),
            importing: Vec::new(),
            ended_imports: AtomicU32::new(0),
            imported: HashMap::default(),
            compiled: HashMap::default(),
            kept: Vec::new(),
            searched: HashMap::default(),
            entries: HashMap::default(),
            copied: HashMap::default(),
            known: HashMap::default(),
            added: Added::new(),
        })
    }

    /// The results of all imports.
    pub(crate) fn cells(&mut self) -> impl Iterator<Item = &mut Word> {
        self.imported.values_mut().map(|import| &mut import.cell)
    }

    /// The files whose cells are not old are not evaluated any more.
    pub(crate) fn renew_cells(&mut self, heap: &mut Heap, is_old: impl Fn(Word) -> bool) {
        let mut renewed: HashMap<Word, Word> = HashMap::default();
        for import in self.imported.values_mut().filter(|import| !is_old(import.cell)) {
            let cell = renewed.entry(import.cell).or_insert_with(|| heap.thunk(import.body, heap.root_frame));
            import.cell = *cell;
        }
    }

    pub(crate) fn kept_code(&self) -> &[Kept] {
        &self.kept
    }

    /// The memory for small files, and for the paths of all files.
    pub fn text_bytes(&self) -> usize {
        self.texts.bytes()
    }

    #[inline(always)]
    pub fn file(&self, f: FileId) -> File {
        self.files[f as usize]
    }

    pub fn text(&self, f: FileId) -> &'static [u8] {
        self.file(f).text.bytes()
    }

    pub fn len(&self) -> usize {
        self.files.len() as usize
    }

    pub(crate) fn keep_text(&mut self, text: &[u8]) -> &'static [u8] {
        self.texts.keep(text).bytes()
    }

    /// A text that is not in a file. `dir` is the folder for its relative paths.
    pub(crate) fn add_text(&mut self, name: &[u8], dir: &[u8], text: &[u8]) -> FileId {
        let text = self.texts.keep(text);
        self.add(name, dir, SourceText::kept(text), 0)
    }

    fn add(&mut self, path: &[u8], dir: &[u8], SourceText { text, map, .. }: SourceText, stored: u64) -> FileId {
        let (path, shown) = match internal::find(path) {
            Some(file) => (file.inner, file.shown),
            None => {
                let path = self.texts.keep_path(path);
                (path, path)
            }
        };
        let dir = if path.starts_with(dir) { &path[..dir.len()] } else { self.texts.keep_path(dir) };
        self.files.push(File { path, shown, dir, text, left_of: NONE, stored, map })
    }

    /// The left side of the `==` at `operator` as a file. Its positions are positions of the whole file.
    pub(crate) fn add_left_side(&mut self, of: File, operator: u32) -> FileId {
        self.files.push(File { left_of: operator, ..of })
    }
}

/// The folder of a path.
pub fn parent(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&c| c == b'/') {
        None | Some(0) => b"/",
        Some(end) => &path[..end],
    }
}

/// It reads all of the text, so it takes 32 bytes at a time.
fn hash_of_text(text: &[u8]) -> u64 {
    const KEYS: [u64; 4] = [0x9E37_79B9_7F4A_7C15, 0xD6E8_FEB8_6659_FD93, 0xA076_1D64_78BD_642F, 0xE703_7ED1_A0B4_28DB];
    let mixed = |a: u64, b: u64| {
        let product = a as u128 * b as u128;
        product as u64 ^ (product >> 64) as u64
    };
    let mut sums = [text.len() as u64 ^ KEYS[2], KEYS[3]];
    let mut add = |part: &[u8; 32]| {
        let words = part.as_chunks::<8>().0;
        let word = |i: usize| u64::from_le_bytes(words[i]);
        sums = [
            mixed(word(0) ^ KEYS[0], word(1) ^ sums[0]).wrapping_add(word(0)),
            mixed(word(2) ^ KEYS[1], word(3) ^ sums[1]).wrapping_add(word(2)),
        ];
    };
    let (parts, rest) = text.as_chunks::<32>();
    parts.iter().for_each(&mut add);
    let mut last = [0; 32];
    last[..rest.len()].copy_from_slice(rest);
    add(&last);
    mixed(sums[0] ^ KEYS[0], sums[1] ^ KEYS[1])
}

/// The text after the last slash.
pub fn base_name(path: &[u8]) -> &[u8] {
    &path[path.iter().rposition(|&c| c == b'/').map_or(0, |slash| slash + 1)..]
}

pub fn joined(dir: &[u8], name: &[u8]) -> Vec<u8> {
    canonical_path(&[dir, b"/", name].concat())
}

impl Vm {
    /// The result cell of a file. It is the same one for each import of the file.
    pub fn import(&mut self, path: &[u8]) -> Word {
        let import = match self.imported(path) {
            Some(import) => Ok(import),
            None => self.import_new(path),
        };
        import.map_or(ERR, |import| {
            // Perhaps another thread has made it.
            self.note_file(import.file);
            import.cell
        })
    }

    fn imported(&self, path: &[u8]) -> Option<Import> {
        let _lock = self.files.lock();
        self.files.imported.get(path).copied()
    }

    #[inline(never)]
    fn import_new(&mut self, path: &[u8]) -> Result<Import, Failed> {
        let plain = self.read_plain(path)?;
        let file = if plain.is_some() { path.to_vec() } else { self.resolve_import(path)? };
        let import = match self.start_import(&file) {
            Some(import) => {
                if let Some(source) = &plain {
                    self.own_texts().take_back(source);
                }
                import
            }
            None => {
                let import = self
                    .failed_before(&file)
                    .and_then(|()| self.import_file(&file, plain).inspect_err(|_| self.note_failed_file(&file)));
                let _lock = self.files.lock();
                self.files.importing.retain(|other| *other != file);
                self.files.ended_imports.fetch_add(1, Ordering::Relaxed);
                let import = import?;
                self.files.imported.insert(file, import);
                import
            }
        };
        let _lock = self.files.lock();
        self.files.imported.insert(path.to_vec(), import);
        Ok(import)
    }

    /// The result of a file, or `None` if this thread has to make it. Another thread can be about to make it.
    fn start_import(&mut self, file: &[u8]) -> Option<Import> {
        loop {
            let ended = {
                let _lock = self.files.lock();
                if let Some(&import) = self.files.imported.get(file) {
                    return Some(import);
                }
                // One that is lost never ends its import.
                if self.par.team.has_lost() || !self.files.importing.iter().any(|other| other == file) {
                    self.files.importing.push(file.to_vec());
                    return None;
                }
                self.files.ended_imports.load(Ordering::Relaxed)
            };
            par::wait_until(|| self.files.ended_imports.load(Ordering::Relaxed) != ended || self.par.team.has_lost());
        }
    }

    fn import_file(&mut self, file: &[u8], plain: Option<SourceText>) -> Result<Import, Failed> {
        self.tell_file(file)?;
        let is_plain = plain.is_some();
        let source = match plain {
            Some(source) => source,
            None => self.source_text(file)?,
        };
        if let Some(known) = self.compiled_before(file, &source) {
            return Ok(known);
        }
        let f = if is_plain { self.add_plain(file, source) } else { self.add_source(file, source) };
        let body = self.code_of_file(f)?;
        Ok(Import { cell: self.heap.thunk(body, self.heap.root_frame), body, file: f })
    }

    /// The code of a file, from `image.rs` if it can be.
    fn code_of_file(&mut self, f: FileId) -> Result<BodyId, Failed> {
        let Some(hash) = self.hash_for_image(f) else { return self.compile(f, &[]) };
        let body = match self.code_from_image(f, hash) {
            Some(body) => {
                self.note_file(f);
                body
            }
            None => self.compile(f, &[])?,
        };
        let _lock = self.files.lock();
        self.files.kept.push(Kept { file: f, body, hash });
        Ok(body)
    }

    /// A new cell for the code that this text at this path has. The new copy of the text goes away.
    fn compiled_before(&mut self, path: &[u8], source: &SourceText) -> Option<Import> {
        let (file, body) = {
            let _lock = self.files.lock();
            let mut all = self.files.compiled.get(path)?.iter();
            *all.find(|before| *self.files.text(before.0) == *source.text)?
        };
        if self.has_finding(file) {
            return None;
        }
        self.own_texts().take_back(source);
        Some(Import { cell: self.heap.thunk(body, self.heap.root_frame), body, file })
    }

    /// Reads a store file that is no link and no folder, without a question for its status. `None` is any other path.
    fn read_plain(&mut self, path: &[u8]) -> Result<Option<SourceText>, Failed> {
        if !path.ends_with(b".nix") || spath::split(&self.options.store_dir, path).is_none() {
            return Ok(None);
        }
        Ok(match self.access(path, false)? {
            // Where only the host can read, a try costs a question.
            Located::Disk(real) if *real == *path && own_path(path).is_some() => self.read_text(path, true, false).ok(),
            _ => None,
        })
    }

    /// The first file of an evaluation. As in Nix, an `import` of the same file evaluates it again.
    pub fn main_file(&mut self, path: &[u8]) -> Result<Word, Failed> {
        let file = self.resolve_import(path)?;
        let f = self.read_source(&file)?;
        let body = self.code_of_file(f)?;
        Ok(self.heap.thunk(body, self.heap.root_frame))
    }

    /// The cell of a text from the host. `name` is what positions show, and the text has no relative paths.
    pub(crate) fn import_text(&mut self, name: &[u8], text: &[u8]) -> Result<Word, Failed> {
        let f = {
            let _lock = self.files.lock();
            self.files.add_text(name, b"/", text)
        };
        let cell = self.compiled(f, &[])?;
        let body = self.heap.waiting_body(cell).expect("a new thunk");
        // For `file_of`.
        let path = self.files.file(f).path.to_vec();
        let _lock = self.files.lock();
        self.files.imported.insert(path, Import { cell, body, file: f });
        Ok(cell)
    }

    /// Files can have changed. The next import reads them again.
    pub(crate) fn forget_files(&mut self) {
        self.forget_files_of_host();
        self.host.failed_files.clear();
        let _lock = self.files.lock();
        let files = &mut *self.files;
        for (path, import) in files.imported.drain() {
            // Not for a text without a path, and not for the path of a link.
            if path.starts_with(b"/") && files.files[import.file as usize].path == path {
                let all = files.compiled.entry(path).or_default();
                if all.iter().all(|other| other.0 != import.file) {
                    all.push((import.file, import.body));
                }
            }
        }
        files.searched.clear();
        files.entries.clear();
        files.copied.clear();
        files.known.clear();
        files.added.forget_files();
        native::host::forget_places();
    }

    /// The path of the file whose value is `cell`, if `import` made it. `pc` is the address of its code.
    pub(crate) fn file_of(&self, cell: Word, pc: u32) -> Option<&'static [u8]> {
        let number = self.code.units.get(self.code.unit_of(pc)?).of.file;
        if number == NONE {
            return None;
        }
        let file = self.files.file(number);
        let _lock = self.files.lock();
        (self.files.imported.get(file.path).map(|import| import.cell) == Some(cell)).then_some(file.shown)
    }

    /// `scopedImport`: the names of `scope` are defined in the file.
    pub fn import_with(&mut self, scope: Word, path: &[u8]) -> Result<Word, Failed> {
        if self.is_helper() {
            // The names go into the code as words, and only the main thread can keep these in their places: see `keep_all`.
            self.stop();
            return Err(Failed);
        }
        let shape = self.shape_of(scope);
        let names = self.shapes.names(shape).to_vec();
        let extra: Vec<(Sym, Word)> = names.into_iter().zip(self.slots(scope).iter().copied()).collect();
        self.keep_all();
        self.tell_file(path)?;
        let file = self.resolve_import(path)?;
        let f = self.read_source(&file)?;
        self.compiled(f, &extra)
    }

    fn tell_file(&mut self, path: &[u8]) -> Result<(), Failed> {
        self.tell(Level::Talkative, |_| {
            let mut text = b"evaluating file '".to_vec();
            match internal::find(path) {
                Some(file) => text.extend_from_slice(file.shown),
                None => write_path(path, &mut text),
            }
            text.push(b'\'');
            text
        });
        self.go_on()
    }

    /// The cell of an expression that is not in a file. `dir` is the folder for its relative paths.
    pub fn eval_text(&mut self, text: &[u8], dir: &[u8]) -> Word {
        self.eval_named("«string»".as_bytes(), text, dir)
    }

    /// As `eval_text`. `path` is what positions show.
    pub fn eval_named(&mut self, path: &[u8], text: &[u8], dir: &[u8]) -> Word {
        let f = {
            let _lock = self.files.lock();
            self.files.add_text(path, dir, text)
        };
        self.compiled(f, &[]).unwrap_or(ERR)
    }

    fn compiled(&mut self, f: FileId, extra: &[(Sym, Word)]) -> Result<Word, Failed> {
        let body = self.compile(f, extra)?;
        Ok(self.heap.thunk(body, self.heap.root_frame))
    }

    fn compile(&mut self, f: FileId, extra: &[(Sym, Word)]) -> Result<BodyId, Failed> {
        let names: Vec<Sym> = extra.iter().map(|entry| entry.0).collect();
        self.check_file(f, &names)?;
        self.compile_file(f, extra).map_err(|error| self.fail_syntax(f, error))
    }

    #[cold]
    pub(crate) fn fail_syntax(&mut self, file: FileId, error: SyntaxError) -> Failed {
        if must_end() {
            self.stop();
            return Failed;
        }
        let mut msg = error.msg;
        if let Some(byte) = error.other {
            let (line, column) = self.line_col(Pos { file, byte });
            msg = msg.bytes(&[self.files.file(file).shown, format!(":{line}:{column}").as_bytes()].concat());
        }
        let class = if msg.as_bytes().starts_with(b"undefined variable") { Class::Undefined } else { Class::Syntax };
        self.failed(class, msg);
        if error.byte != NONE {
            self.error.set_place(Place::Source(Pos { file, byte: error.byte }));
        }
        Failed
    }

    /// Follows links, and adds `default.nix` to a folder. `resolveExprPath` in N/parser.y.
    pub(crate) fn resolve_import(&mut self, path: &[u8]) -> Result<Vec<u8>, Failed> {
        let mut path = path.to_vec();
        if internal::find(&path).is_some() {
            return Ok(path);
        }
        for _ in 1..MAX_LINKS {
            let kind = self.file_kind(&path, false).or_else(|_| {
                if self.error.current.class.is_of_file() {
                    // Links without an end: Nix names the folder, because it follows the links of the folder first.
                    self.resolved(parent(&path), true)?;
                }
                Err(Failed)
            });
            match kind? {
                Some(FileKind::Link) => {
                    let target = self.read_link(&path)?;
                    path =
                        if target.starts_with(b"/") { canonical_path(&target) } else { joined(parent(&path), &target) };
                }
                Some(FileKind::Dir) => return Ok(joined(&path, b"default.nix")),
                Some(_) => return Ok(path),
                None => {
                    let folder = self.resolved(parent(&path), true)?;
                    return Err(self.fail_no_path(&joined(&folder, base_name(&path))));
                }
            }
        }
        let msg = Msg::new("too many symbolic links encountered while traversing the path '").bytes(&path).text("'");
        Err(self.failed(Class::Io, msg))
    }

    pub(crate) fn read_source(&mut self, path: &[u8]) -> Result<FileId, Failed> {
        let source = self.source_text(path)?;
        Ok(self.add_source(path, source))
    }

    fn source_text(&mut self, path: &[u8]) -> Result<SourceText, Failed> {
        Ok(match self.access(path, true)? {
            Located::Disk(real) => {
                let in_store = spath::split(&self.options.store_dir, &real).is_some();
                self.ask_to_read(&real, MOST_CODE)?;
                match self.read_text(&real, in_store, true) {
                    Ok(text) => text,
                    Err(error) => {
                        // An import has no trace for an error in the links.
                        self.resolved(path, true)?;
                        return Err(self.fail_read("opening", path, error));
                    }
                }
            }
            Located::Text(text) => SourceText::kept(self.own_texts().keep(text)),
            Located::Names(_) | Located::Nothing => return Err(self.fail_absent(path)),
        })
    }

    fn add_source(&mut self, path: &[u8], source: SourceText) -> FileId {
        // The path and the size say too little: another store, or a later build, can have other bytes there.
        let is_hashed = source.is_stored && self.options.check == CheckMode::Cached;
        let stored = if is_hashed { hash_of_text(&source.text) } else { 0 };
        let _lock = self.files.lock();
        self.files.add(path, parent(path), source, stored)
    }

    /// Adds what `read_plain` gave.
    fn add_plain(&mut self, path: &[u8], source: SourceText) -> FileId {
        let known = Known { text: source.text.bytes(), executable: source.executable };
        // Another read of a map would bring its pages back.
        let is_known = source.is_stored && source.map.is_none();
        let f = self.add_source(path, source);
        if is_known {
            let _lock = self.files.lock();
            let path = self.files.file(f).path;
            self.files.known.insert(path, known);
        }
        f
    }

    /// Each thread has an area of its own for the texts, so the others do not wait for the disk.
    fn own_texts(&mut self) -> &mut Texts {
        match &mut self.texts {
            Some(texts) => texts,
            None => &mut self.files.texts,
        }
    }

    fn read_text(&mut self, path: &[u8], stays: bool, follow: bool) -> IoResult<SourceText> {
        self.own_texts().read(path, stays, follow)
    }

    #[cold]
    pub(crate) fn fail_no_path(&mut self, path: &[u8]) -> Failed {
        if native::host::is_there()
            && let Err(error) = native::host::read_all(path)
            && let Some(number) = native::host::number_of(&error)
        {
            return self.fail_host_file(number);
        }
        self.failed(Class::Io, Msg::new("path '").path(path).text("' does not exist"))
    }

    #[cold]
    pub(crate) fn fail_io(&mut self, doing: &str, path: &[u8], error: std::io::Error) -> Failed {
        if let Some(number) = native::host::number_of(&error) {
            return self.fail_host_file(number);
        }
        if error.kind() == ErrorKind::UnexpectedEof {
            return self.failed(Class::Io, Msg::new("unexpected end-of-file reading from \"").bytes(path).text("\""));
        }
        let is_refused = doing == STATUS && error.kind() == ErrorKind::PermissionDenied;
        let folder = is_refused.then(|| self.resolved(parent(path), true).ok()).flatten();
        let real = folder.as_ref().map(|folder| joined(folder, base_name(path)));
        let (doing, path) = match (&folder, &real) {
            // Nix opens the folder first.
            (Some(folder), _) if cfg!(target_os = "macos") => ("opening directory", &folder[..]),
            (_, Some(real)) => (doing, &real[..]),
            _ if is_refused && cfg!(target_os = "macos") => ("opening directory", parent(path)),
            _ => (doing, path),
        };
        let quote = if doing == STATUS { "\"" } else { "'" };
        let msg = Msg::new(doing).text(" ").text(quote).bytes(path).text(quote).text(": ");
        self.failed(Class::Io, msg.shown(sys::reason(&error)))
    }

    /// The path of `<name>`. `search` is a value that is a list of sets with `prefix` and `path`.
    pub fn find_file(&mut self, search: Word, name: &[u8]) -> Word {
        if native::host::is_there() {
            return self.find_file_of_host(search, name).unwrap_or(ERR);
        }
        self.search_entries(search).and_then(|entries| self.find_file_in(&entries, name)).unwrap_or(ERR)
    }

    pub(crate) fn search_entries(&mut self, search: Word) -> Result<Vec<SearchEntry>, Failed> {
        (0..self.length(search)).map(|i| self.search_entry(self.heap.item(search, i))).collect()
    }

    pub(crate) fn find_file_in(&mut self, entries: &[SearchEntry], name: &[u8]) -> Result<Word, Failed> {
        for (prefix, path) in entries {
            if let Some(rest) = rest_after(prefix, name)
                && let Some(found) = self.search_in(path, rest)?
            {
                return Ok(self.heap.path(&found));
            }
        }
        if let Some(rest) = name.strip_prefix(b"nix/") {
            return Ok(self.heap.path(&internal::path_in_tree(&joined(b"/", rest))));
        }
        let msg = if self.options.pure {
            Msg::new("cannot look up '<").bytes(name).text(">' in pure evaluation mode (use '--impure' to override)")
        } else {
            let end = "' was not found in the Nix search path (add it using $NIX_PATH or -I)";
            Msg::new("file '").bytes(name).text(end)
        };
        Err(self.failed(Class::Throw, msg))
    }

    fn search_entry(&mut self, entry: Word) -> Result<SearchEntry, Failed> {
        let entry = self.set_for(entry, "while evaluating an element of the list passed to builtins.findFile")?;
        let why = "while evaluating the `prefix` attribute of an element of the list passed to builtins.findFile";
        let prefix = match self.get(entry, sym::PREFIX) {
            Some(prefix) => self.need(Vm::need_plain_text, prefix, why)?,
            None => Vec::new(),
        };
        let path = self.attr_for(entry, sym::PATH, "in an element of the __nixPath")?;
        let (mut text, mut contexts) = (Vec::new(), Union::default());
        let why = "while evaluating the `path` attribute of an element of the list passed to builtins.findFile";
        self.coerce_for(path, Coerce::PLAIN, why, &mut text, &mut contexts)?;
        let context = self.ctxs.union(&contexts);
        match self.realise(text.clone(), context)? {
            Ok(text) => Ok((prefix, text)),
            Err(missing) => {
                let msg = Msg::new("cannot find '").bytes(&text).text("', since path '").bytes(base_name(&missing));
                Err(self.failed(Class::Eval, msg.text("' is not valid")))
            }
        }
    }

    /// The path of `rest` in an entry without links, if it exists.
    fn search_in(&mut self, entry: &[u8], rest: &[u8]) -> Result<Option<Vec<u8>>, Failed> {
        if !self.entry_exists(entry)? {
            return Ok(None);
        }
        let path = joined(&absolute(entry), rest);
        let known = {
            let _lock = self.files.lock();
            self.files.searched.get(&path).cloned()
        };
        if let Some(found) = known {
            return Ok(found);
        }
        let real = self.resolved(&path, true)?;
        let found = self.file_kind(&real, false)?.map(|_| real);
        let _lock = self.files.lock();
        self.files.searched.insert(path, found.clone());
        Ok(found)
    }

    fn entry_exists(&mut self, entry: &[u8]) -> Result<bool, Failed> {
        let known = {
            let _lock = self.files.lock();
            self.files.entries.get(entry).copied()
        };
        if let Some(exists) = known {
            return Ok(exists);
        }
        let shown = String::from_utf8_lossy(entry);
        if is_url(entry) {
            self.warn(&format!("Nix search path entry '{shown}' cannot be downloaded, ignoring"));
        }
        let real = self.resolved(&absolute(entry), true)?;
        let exists = self.file_kind(&real, false)?.is_some();
        if !exists {
            self.warn(&format!("Nix search path entry '{shown}' does not exist, ignoring"));
        }
        self.go_on()?;
        let _lock = self.files.lock();
        self.files.entries.insert(entry.to_vec(), exists);
        Ok(exists)
    }

    pub(crate) fn known_copy(&self, path: &[u8]) -> Option<(Sym, CtxId)> {
        let _lock = self.files.lock();
        self.files.copied.get(path).copied()
    }

    /// The store path of a copy, and its context.
    pub fn copy_to_store(&mut self, path: &[u8]) -> Result<(Sym, CtxId), Failed> {
        if let Some(copied) = self.known_copy(path) {
            self.use_object(copied.0);
            return Ok(copied);
        }
        if path.ends_with(b".drv") {
            return Err(
                self.failed(Class::Eval, Msg::new("file names are not allowed to end in '").shown(".drv").text("'"))
            );
        }
        let name = store_name(path);
        let added = self.add_tree(path, &Adding { name, method: Method::Nar, filter: NONE, references: 0, link: true });
        let item = added.map_err(|_| {
            // `toJSON` copies a path in the same way.
            let path_again = self.heap.path(path);
            self.fail_add_by_host(path, "toJSON", &[path_again])
        })?;
        let item = item.expect("a link is fine, too");
        let context = self.ctxs.one(Elem { item, tag: tag::PATH });
        let _lock = self.files.lock();
        self.files.copied.insert(path.to_vec(), (item, context));
        Ok((item, context))
    }
}

/// The prefix and the path of an entry of `builtins.nixPath`.
pub(crate) type SearchEntry = (Vec<u8>, Vec<u8>);

/// A path from the folder of the process.
pub(crate) fn absolute(path: &[u8]) -> Vec<u8> {
    let here = if path.starts_with(b"/") { Vec::new() } else { sys::current_dir().unwrap_or_default() };
    joined(&here, path)
}

/// The name of a store path for a copy of a file.
pub fn store_name(path: &[u8]) -> &[u8] {
    if plain_path(path) == b"/" { b"source" } else { base_name(path) }
}

/// `isPseudoUrl` of Nix
fn is_url(entry: &[u8]) -> bool {
    let schemes: [&[u8]; 7] = [b"http", b"https", b"file", b"channel", b"git", b"s3", b"ssh"];
    let after = |scheme: &[u8]| entry.strip_prefix(scheme).is_some_and(|rest| rest.starts_with(b"://"));
    entry.starts_with(b"channel:") || schemes.into_iter().any(after)
}

/// What is left of `name` after a prefix of the search path.
fn rest_after<'n>(prefix: &[u8], name: &'n [u8]) -> Option<&'n [u8]> {
    let rest = name.strip_prefix(prefix)?;
    if prefix.is_empty() || rest.is_empty() { Some(rest) } else { rest.strip_prefix(b"/") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes() {
        let rest = |prefix: &str, name: &'static str| rest_after(prefix.as_bytes(), name.as_bytes());
        assert_eq!(rest("nixpkgs", "nixpkgs"), Some(&b""[..]));
        assert_eq!(rest("nixpkgs", "nixpkgs/lib"), Some(&b"lib"[..]));
        assert_eq!(rest("nixpkgs", "nixpkgs2"), None);
        assert_eq!(rest("", "a/b"), Some(&b"a/b"[..]));
    }

    /// Its values stay in the code, and a helper cannot keep them in their places.
    #[test]
    fn a_helper_gives_scoped_import_back() {
        let threads = crate::testing::many(2);
        let (_lock, vm) = crate::testing::vm_with(crate::vm::Options { threads, ..Default::default() });
        let mut helper = vm.for_helper(1).expect("a helper");
        assert!(helper.import_with(EMPTY_SET, b"/none.nix").is_err() && helper.par.stopped);
    }

    #[test]
    fn each_byte_of_a_text_counts() {
        let text: Vec<u8> = (1..=100).collect();
        let mut hashes: Vec<u64> = (0..=text.len()).map(|end| hash_of_text(&text[..end])).collect();
        hashes.extend((1..70).map(|size| hash_of_text(&vec![0; size])));
        for (at, bit) in (0..text.len()).flat_map(|at| [(at, 1), (at, 128)]) {
            let mut other = text.clone();
            other[at] ^= bit;
            hashes.push(hash_of_text(&other));
        }
        let count = hashes.len();
        hashes.sort_unstable();
        hashes.dedup();
        assert_eq!(hashes.len(), count);
    }

    #[test]
    fn a_file_keeps_its_code() {
        let folder = std::env::temp_dir().join(format!("nixeval-files-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("a folder");
        let path = folder.join("file.nix");
        let options = crate::vm::Options { check: CheckMode::Import, ..Default::default() };
        let (_lock, mut vm) = crate::testing::vm_with(options);
        let mut value_of = |text: &str| {
            std::fs::write(&path, text).expect("a file");
            vm.forget_files();
            let cell = vm.import(path.as_os_str().as_encoded_bytes());
            let value = vm.forced(cell).unwrap_or(ERR);
            let line = vm.heap.as_int(value).expect("a number");
            (line, vm.files.len(), vm.code.bodies.len(), vm.files.text_bytes())
        };
        let text = "(builtins.unsafeGetAttrPos \"a\" { a = [ (x: x) ]; }).line";
        let first = value_of(text);
        let moved = value_of(&format!("\n\n{text}"));
        assert_eq!((first.0, moved.0), (1, 3));
        for i in 0..100 {
            let (text, line) = if i % 2 == 0 { (text.to_string(), 1) } else { (format!("\n\n{text}"), 3) };
            assert_eq!(value_of(&text), (line, moved.1, moved.2, moved.3));
        }
        // A warning comes again for each import, so this file is new each time.
        let old = "let or = 1; f = x: x; in builtins.length [ f or ]";
        assert!(value_of(old).1 < value_of(old).1);
        std::fs::remove_dir_all(folder).expect("the folder goes away");
    }

    #[test]
    fn parts_of_paths() {
        assert_eq!((parent(b"/a/b"), base_name(b"/a/b")), (&b"/a"[..], &b"b"[..]));
        assert_eq!((parent(b"/a"), base_name(b"/a")), (&b"/"[..], &b"a"[..]));
        assert_eq!(joined(b"/a/b", b"../c"), b"/a/c");
    }
}
