//! Source files: import, search path, copies to the store.

use std::collections::HashMap;
use std::io::Result as IoResult;

use crate::ctx::{Elem, tag};
use crate::error::{Class, Failed, Msg, Place};
use crate::ops::Coerce;
use crate::parse::{SyntaxError, canonical_path};
use crate::pos::Pos;
use crate::sym;
use crate::sys::{self, FileKind, Texts};
use crate::vm::Vm;
use crate::word::*;

#[derive(Clone, Copy)]
pub struct File {
    pub path: &'static [u8],
    /// The folder for relative paths in the text.
    pub dir: &'static [u8],
    pub text: &'static [u8],
}

/// `<nix/…>` leads to files in the program.
const INTERNAL_DIR: &[u8] = b"/__corepkgs__/";
const INTERNAL_FILES: &[(&[u8], &str)] = &[(b"fetchurl.nix", include_str!("nix/fetchurl.nix"))];
/// The limit of Nix for a chain of links.
const MAX_LINKS: usize = 1024;

/// The fields of `Vm` for this module.
pub struct Files {
    texts: Texts,
    files: Vec<File>,
    /// The result cell for each path that was imported, before and after the links are resolved.
    imported: HashMap<Vec<u8>, Word>,
    /// The results of the search, by the path that was tried.
    searched: HashMap<Vec<u8>, Option<Vec<u8>>>,
    copied: HashMap<Vec<u8>, (Sym, CtxId)>,
}

impl Files {
    pub fn new() -> IoResult<Files> {
        Ok(Files {
            texts: Texts::new()?,
            files: Vec::new(),
            imported: HashMap::new(),
            searched: HashMap::new(),
            copied: HashMap::new(),
        })
    }

    #[inline(always)]
    pub fn file(&self, f: FileId) -> File {
        self.files[f as usize]
    }

    pub fn text(&self, f: FileId) -> &'static [u8] {
        self.file(f).text
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub(crate) fn add(&mut self, path: &[u8], dir: &[u8], text: &'static [u8]) -> FileId {
        let (path, dir) = (self.texts.keep(path), self.texts.keep(dir));
        self.files.push(File { path, dir, text });
        self.files.len() as FileId - 1
    }
}

/// The folder of a path.
pub fn parent(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&c| c == b'/') {
        None | Some(0) => b"/",
        Some(end) => &path[..end],
    }
}

/// The text after the last slash.
pub fn base_name(path: &[u8]) -> &[u8] {
    &path[path.iter().rposition(|&c| c == b'/').map_or(0, |slash| slash + 1)..]
}

pub fn joined(dir: &[u8], name: &[u8]) -> Vec<u8> {
    canonical_path(&[dir, b"/", name].concat())
}

/// `x` for the path of `<nix/x>`, which is a file in the program.
pub fn internal_name(path: &[u8]) -> Option<&[u8]> {
    if path.len() + 1 == INTERNAL_DIR.len() && INTERNAL_DIR.starts_with(path) {
        return Some(b"");
    }
    path.strip_prefix(INTERNAL_DIR)
}

impl Vm {
    /// The result cell of a file. It is the same one for each import of the file.
    pub fn import(&mut self, path: &[u8]) -> Word {
        if let Some(&cell) = self.files.imported.get(path) {
            return cell;
        }
        self.import_new(path).unwrap_or(ERR)
    }

    #[inline(never)]
    fn import_new(&mut self, path: &[u8]) -> Result<Word, Failed> {
        let file = self.resolve_import(path)?;
        let cell = match self.files.imported.get(&file) {
            Some(&cell) => cell,
            None => {
                let f = self.read_source(&file)?;
                let cell = self.compiled(f, &[])?;
                self.files.imported.insert(file, cell);
                cell
            }
        };
        self.files.imported.insert(path.to_vec(), cell);
        Ok(cell)
    }

    /// `scopedImport`: the names of `scope` are defined in the file.
    pub fn import_with(&mut self, scope: Word, path: &[u8]) -> Result<Word, Failed> {
        let shape = self.shape_of(scope);
        let names = self.shapes.names(shape).to_vec();
        let extra: Vec<(Sym, Word)> = names.into_iter().zip(self.slots(scope).iter().copied()).collect();
        let file = self.resolve_import(path)?;
        let f = self.read_source(&file)?;
        self.compiled(f, &extra)
    }

    /// The cell of an expression that is not in a file. `dir` is the folder for its relative paths.
    pub fn eval_text(&mut self, text: &[u8], dir: &[u8]) -> Word {
        self.eval_named("«string»".as_bytes(), text, dir)
    }

    /// As `eval_text`. `path` is what positions show.
    pub fn eval_named(&mut self, path: &[u8], text: &[u8], dir: &[u8]) -> Word {
        let text = self.files.texts.keep(text);
        let f = self.files.add(path, dir, text);
        self.compiled(f, &[]).unwrap_or(ERR)
    }

    fn compiled(&mut self, f: FileId, extra: &[(Sym, Word)]) -> Result<Word, Failed> {
        let names: Vec<Sym> = extra.iter().map(|entry| entry.0).collect();
        self.check_file(f, &names)?;
        match self.compile_file(f, extra) {
            Ok(body) => Ok(self.heap.thunk(body, self.heap.root_frame)),
            Err(error) => Err(self.fail_syntax(f, error)),
        }
    }

    #[cold]
    pub(crate) fn fail_syntax(&mut self, file: FileId, error: SyntaxError) -> Failed {
        let mut msg = error.msg;
        if let Some(byte) = error.other {
            let (line, column) = self.line_col(Pos { file, byte });
            msg = msg.bytes(self.files.file(file).path).text(&format!(":{line}:{column}"));
        }
        let class = if msg.as_bytes().starts_with(b"undefined variable") { Class::Undefined } else { Class::Syntax };
        self.failed(class, msg);
        self.error.set_place(Place::Source(Pos { file, byte: error.byte }));
        Failed
    }

    /// Follows links, and adds `default.nix` to a folder. `resolveExprPath` in N/parser.y.
    fn resolve_import(&mut self, path: &[u8]) -> Result<Vec<u8>, Failed> {
        let mut path = path.to_vec();
        if path.starts_with(INTERNAL_DIR) {
            return Ok(path);
        }
        for _ in 0..MAX_LINKS {
            match sys::lstat(&path) {
                Ok(FileKind::Link) => match sys::read_link(&path) {
                    Ok(target) if target.starts_with(b"/") => path = canonical_path(&target),
                    Ok(target) => path = joined(parent(&path), &target),
                    Err(error) => return Err(self.fail_io("reading symbolic link", &path, error)),
                },
                Ok(FileKind::Dir) => return Ok(joined(&path, b"default.nix")),
                Ok(_) => return Ok(path),
                Err(_) => return Err(self.fail_no_path(&path)),
            }
        }
        let msg = Msg::new("too many symbolic links encountered while traversing the path '").bytes(&path).text("'");
        Err(self.failed(Class::Io, msg))
    }

    fn read_source(&mut self, path: &[u8]) -> Result<FileId, Failed> {
        if let Some(name) = path.strip_prefix(INTERNAL_DIR) {
            let text = INTERNAL_FILES.iter().find(|file| file.0 == name).map(|file| file.1);
            let Some(text) = text else { return Err(self.fail_no_path(path)) };
            let text = self.files.texts.keep(text.as_bytes());
            return Ok(self.files.add(path, b"/__corepkgs__", text));
        }
        match self.files.texts.read(path) {
            Ok(text) => Ok(self.files.add(path, parent(path), text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(self.fail_no_path(path)),
            Err(error) => Err(self.fail_io("reading file", path, error)),
        }
    }

    #[cold]
    pub(crate) fn fail_no_path(&mut self, path: &[u8]) -> Failed {
        self.failed(Class::Io, Msg::new("path '").bytes(path).text("' does not exist"))
    }

    #[cold]
    pub(crate) fn fail_io(&mut self, doing: &str, path: &[u8], error: std::io::Error) -> Failed {
        self.failed(Class::Io, Msg::new(doing).text(" '").bytes(path).text(&format!("': {error}")))
    }

    /// The path of `<name>`. `search` is a value that is a list of sets with `prefix` and `path`.
    pub fn find_file(&mut self, search: Word, name: &[u8]) -> Word {
        self.find_file_in(search, name).unwrap_or(ERR)
    }

    fn find_file_in(&mut self, search: Word, name: &[u8]) -> Result<Word, Failed> {
        let mut entries = Vec::with_capacity(self.length(search));
        for i in 0..self.length(search) {
            entries.push(self.search_entry(self.heap.item(search, i))?);
        }
        for (prefix, path) in &entries {
            if let Some(rest) = rest_after(prefix, name)
                && let Some(found) = self.search_in(path, rest)
            {
                return Ok(self.heap.path(&found));
            }
        }
        if let Some(rest) = name.strip_prefix(b"nix/") {
            return Ok(self.heap.path(&[INTERNAL_DIR, rest].concat()));
        }
        let msg = if self.options.pure {
            Msg::new("cannot look up '<").bytes(name).text(">' in pure evaluation mode (use '--impure' to override)")
        } else {
            let end = "' was not found in the Nix search path (add it using $NIX_PATH or -I)";
            Msg::new("file '").bytes(name).text(end)
        };
        Err(self.failed(Class::Throw, msg))
    }

    /// The prefix and the path of an entry.
    fn search_entry(&mut self, entry: Word) -> Result<(Vec<u8>, Vec<u8>), Failed> {
        let entry = self.need_set(entry)?;
        let prefix = match self.get(entry, sym::PREFIX) {
            Some(prefix) => self.need_plain_text(prefix)?,
            None => Vec::new(),
        };
        let path = self.need_attr(entry, sym::PATH)?;
        let (mut text, mut context) = (Vec::new(), 0);
        self.coerce(path, Coerce::PLAIN, &mut text, &mut context)?;
        Ok((prefix, text))
    }

    /// The real path of `rest` in an entry, if it exists.
    ///
    /// STAND-IN (team F): an entry that is an URL does not exist, and there is no warning for a wrong entry.
    fn search_in(&mut self, entry: &[u8], rest: &[u8]) -> Option<Vec<u8>> {
        let path = if rest.is_empty() { canonical_path(entry) } else { joined(entry, rest) };
        if let Some(found) = self.files.searched.get(&path) {
            return found.clone();
        }
        let found = sys::real_path(&path).ok();
        self.files.searched.insert(path, found.clone());
        found
    }

    /// The store path of a copy, and its context.
    ///
    /// STAND-IN (team F): the path itself, and not a store path.
    pub fn copy_to_store(&mut self, path: &[u8]) -> Result<(Sym, CtxId), Failed> {
        if let Some(&copied) = self.files.copied.get(path) {
            return Ok(copied);
        }
        let item = self.syms.intern(path);
        let context = self.ctxs.one(Elem { item, tag: tag::PATH });
        self.files.copied.insert(path.to_vec(), (item, context));
        Ok((item, context))
    }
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

    #[test]
    fn internal_paths() {
        assert_eq!(internal_name(b"/__corepkgs__/a/b"), Some(&b"a/b"[..]));
        assert_eq!(internal_name(b"/__corepkgs__"), Some(&b""[..]));
        assert_eq!(internal_name(b"/__corepkgs"), None);
        assert_eq!(internal_name(b"/"), None);
    }

    #[test]
    fn parts_of_paths() {
        assert_eq!((parent(b"/a/b"), base_name(b"/a/b")), (&b"/a"[..], &b"b"[..]));
        assert_eq!((parent(b"/a"), base_name(b"/a")), (&b"/"[..], &b"a"[..]));
        assert_eq!(joined(b"/a/b", b"../c"), b"/a/c");
    }
}
