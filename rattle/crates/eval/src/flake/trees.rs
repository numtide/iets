//! Source trees: those of flakes, and those of the functions that fetch. The sources in Nix are fetchTree.cc and path.cc.
//!
//! There is no network, so a tree that is not a local folder must be a store object already.

use super::Answer;
use super::commits::Tree;
use super::input::flag_attr;
use super::lock::Values;
use super::reference::{Attr, Attrs, Refused, check_url, parse, text_attr, to_text};
use crate::added::{Kept, is_kept};
use crate::builtins::internal_builtin;
use crate::ctx::{Elem, tag};
use crate::error::{Class, Failed, Msg, Place};
use crate::files::{base_name, joined};
use crate::hash::{Algo, Digest, Format};
use crate::nar::nar_hash;
use crate::parse::canonical_path;
use crate::spath::{self, Method, NameError, check_name};
use crate::sym;
use crate::sys;
use crate::vm::Vm;
use crate::word::*;

pub(super) fn sri(digest: &Digest) -> Attr {
    Attr::Text(digest.text(Format::Sri))
}

/// `%Y%m%d%H%M%S`, in UTC. The date is `civil_from_days` in Howard Hinnant's "chrono-Compatible Low-Level Date Algorithms".
pub(super) fn date_text(seconds: u64) -> String {
    let (days, time) = (seconds / 86400 + 719468, seconds % 86400);
    let (era, day_of_era) = (days / 146097, days % 146097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // The year starts in March.
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    let year = era * 400 + year_of_era + (month <= 2) as u64;
    format!("{year:04}{month:02}{day:02}{:02}{:02}{:02}", time / 3600, time / 60 % 60, time % 60)
}

/// Whether Nix can get the same tree again without a hash. `isLocked` of each kind of input.
pub(super) fn is_locked(input: &Attrs) -> bool {
    match text_attr(input, "type") {
        Some("path" | "tarball" | "file") => text_attr(input, "narHash").is_some(),
        Some("indirect") | None => false,
        Some(_) => text_attr(input, "rev").is_some(),
    }
}

/// Folders with more objects, each with the name that it has in the store. A colon separates them. Nix need not write a
/// source tree to its store, so the store can lack one that a flake uses.
const SOURCES: &[u8] = b"NIXEVAL_SOURCES";

/// Where the bytes of a store object are.
fn find_object(path: &[u8]) -> Option<Vec<u8>> {
    let folders = sys::env(SOURCES).unwrap_or_default();
    let more = folders.split(|&c| c == b':').filter(|folder| !folder.is_empty());
    let mut places = std::iter::once(path.to_vec()).chain(more.map(|folder| joined(folder, base_name(path))));
    places.find(|place| sys::lstat(place).is_ok())
}

pub(super) fn shown(input: &Attrs) -> String {
    to_text(input.clone()).unwrap_or_default()
}

/// The names of a source tree, in the order in which `emitTreeAttrs` makes them.
const TREE_NAMES: [&str; 9] = [
    "narHash",
    "submodules",
    "rev",
    "shortRev",
    "revCount",
    "dirtyRev",
    "dirtyShortRev",
    "lastModified",
    "lastModifiedDate",
];

/// The attributes that Nix gets from the source and not from the reference.
fn unknown_attributes(input: &Attrs) -> &'static [&'static str] {
    match text_attr(input, "type") {
        Some("tarball") => &["lastModified", "lastModifiedDate"],
        Some("github" | "gitlab" | "sourcehut" | "git") => &["rev", "shortRev", "lastModified", "lastModifiedDate"],
        _ => &[],
    }
}

/// The text after the last slash that has some after it. `baseNameOf` of libutil, not of the language
fn name_of_url(url: &[u8]) -> &[u8] {
    let end = url.iter().rposition(|&c| c != b'/').map_or(0, |last| last + 1);
    base_name(&url[..end])
}

impl Vm {
    /// The tree of a folder or of a Git repository.
    pub(super) fn source_tree(&mut self, input: &Attrs) -> Tree {
        let is_git = text_attr(input, "type") == Some("git");
        let tree = if is_git { self.git_tree(input) } else { self.local_tree(input) };
        tree.inspect_err(|_| self.trace(format!("while fetching the input '{}'", shown(input)), None))
    }

    /// The source tree that is a local folder: its store path, and its locked reference.
    fn local_tree(&mut self, reference: &Attrs) -> Tree {
        let path = canonical_path(text_attr(reference, "path").unwrap_or("/").as_bytes());
        let is_source = spath::is_store_path(&self.options.store_dir, &path)
            && spath::name_part(&self.options.store_dir, &path) == b"source";
        if let Err(error) = sys::lstat(&path) {
            let msg = Msg::new("opening file \"").bytes(&path).text("\": ").text(&sys::reason(&error));
            return Err(self.failed(Class::Io, msg));
        }
        let mut input = reference.clone();
        let (store_path, newest) = self.hashed_tree(path, None, &mut input)?;
        let newest = if is_source { 0 } else { newest.max(0) as u64 };
        input.entry("lastModified".into()).or_insert(Attr::Int(newest));
        Ok((store_path, input))
    }

    /// The store path of a folder that is an input, and the time of its last change.
    pub(super) fn hashed_tree(
        &mut self,
        folder: Vec<u8>,
        kept: Kept,
        input: &mut Attrs,
    ) -> Result<(Vec<u8>, i64), Failed> {
        let mut buffer = Vec::new();
        let tree = nar_hash(Algo::Sha256, &folder, &mut buffer, &mut |file, _| Ok(is_kept(&kept, file)));
        let tree = tree.map_err(|error| self.fail_nar(error))?;
        Ok((self.known_tree(folder, kept, &tree.digest, input)?, tree.newest))
    }

    /// The store path of a folder that is an input. `digest` is the hash of its files.
    pub(super) fn known_tree(
        &mut self,
        folder: Vec<u8>,
        kept: Kept,
        digest: &Digest,
        input: &mut Attrs,
    ) -> Result<Vec<u8>, Failed> {
        self.check_nar_hash(input, digest)?;
        input.insert("narHash".into(), sri(digest));
        let name = text_attr(input, "name").unwrap_or("source");
        let store_path = self.fixed_path(name.as_bytes(), Method::Nar, digest, 0)?;
        self.mount(&store_path, folder, kept);
        Ok(store_path)
    }

    fn check_nar_hash(&mut self, reference: &Attrs, found: &Digest) -> Result<(), Failed> {
        let Some(expected) = self.nar_hash_of(reference)? else { return Ok(()) };
        if expected == *found {
            return Ok(());
        }
        let shown = to_text(reference.clone()).unwrap_or_default();
        let (expected, found) = (expected.text(Format::Sri), found.text(Format::Sri));
        let msg = format!("NAR hash mismatch in input '{shown}', expected '{expected}' but got '{found}'");
        Err(self.failed(Class::Eval, msg))
    }

    pub(super) fn nar_hash_of(&mut self, input: &Attrs) -> Result<Option<Digest>, Failed> {
        match text_attr(input, "narHash") {
            None => Ok(None),
            Some(hash) => self.parse_nar_hash(hash.as_bytes()).map(Some),
        }
    }

    /// The attributes of an input that is an argument.
    pub(super) fn input_of(&mut self, set: Word, function: &str) -> Result<Attrs, Failed> {
        let values = if function == "fetchGit" { Values::ForGit } else { Values::Paths };
        match self.attrs_of(set, values)? {
            Ok(input) => Ok(input),
            Err(name) => Err(self.bad_input_attribute(set, &name, function)),
        }
    }

    #[cold]
    fn bad_input_attribute(&mut self, set: Word, name: &str, function: &str) -> Failed {
        let name = self.syms.intern(name.as_bytes());
        let shown = self.quoted_name(name);
        let value = self.get(set, name).unwrap_or(NULL);
        let value = self.force(value);
        if let Some(number) = self.heap.as_int(value) {
            let msg = Msg::new(&format!("negative value given for '{function}' argument '")).bytes(&shown);
            return self.failed(Class::Eval, msg.text(&format!("': {number}")));
        }
        let msg = Msg::new("argument '").bytes(&shown).text(&format!("' to '{function}' is "));
        self.failed(
            Class::Type,
            msg.bytes(&self.type_text(value)).text(" while a string, Boolean or integer is expected"),
        )
    }

    /// The source tree of a node in the lock file. `prim_fetchFinalTree`
    pub(crate) fn fetch_final_tree(&mut self, cell: Word) -> Answer {
        let input = self.need_set(cell)?;
        let input = self.input_of(input, "fetchTree")?;
        self.check_is_locked(&input, "fetchTree")?;
        let path = self.stored_tree(&input)?;
        let mut entries = self.tree_entries(path, &input);
        Ok(self.tree_set(&mut entries))
    }

    pub(super) fn check_is_locked(&mut self, input: &Attrs, function: &str) -> Result<(), Failed> {
        if !self.options.pure || is_locked(input) {
            return Ok(());
        }
        let shown = shown(input);
        if text_attr(input, "narHash").is_none() {
            let msg = format!("in pure evaluation mode, '{function}' doesn't fetch unlocked input '{shown}'");
            return Err(self.failed(Class::Eval, msg));
        }
        self.warn(&format!(
            "Input '{shown}' is unlocked (e.g. lacks a Git revision) but is checked by NAR hash. This is not reproducible \
             and will break after garbage collection or when shared."
        ));
        Ok(())
    }

    /// The store path of an input that is known by its hash.
    fn stored_tree(&mut self, input: &Attrs) -> Result<Sym, Failed> {
        let Some(digest) = self.nar_hash_of(input)? else {
            if text_attr(input, "type") == Some("tarball") {
                self.check_local_archive(&shown(input))?;
            }
            return Err(self.unsupported(&format!("a download, of the input '{}'", shown(input))));
        };
        let name = text_attr(input, "name").unwrap_or("source");
        let path = self.fixed_path(name.as_bytes(), Method::Nar, &digest, 0)?;
        if !self.is_mounted(&path) {
            match find_object(&path) {
                Some(place) => self.mount(&path, place, None),
                None if text_attr(input, "type") == Some("git") => drop(self.source_tree(input)?),
                None => return Err(self.fail_download(&shown(input), &path)),
            }
        }
        Ok(self.syms.intern(&path))
    }

    /// The checks of `downloadTarball_` in tarball.cc for a file.
    pub(super) fn check_local_archive(&mut self, url: &str) -> Result<(), Failed> {
        let Some(path) = url.strip_prefix("file:") else { return Ok(()) };
        let path = path.strip_prefix("//").unwrap_or(path);
        let msg = if !path.starts_with('/') {
            format!("tarball '{url}' must use an absolute path. The 'file' scheme does not support relative paths.")
        } else if sys::stat(path.as_bytes()).is_err() {
            format!("tarball \"{path}\" does not exist.")
        } else {
            return Ok(());
        };
        let failed = self.failed(Class::Eval, msg);
        self.trace(format!("while fetching the input '{url}'"), None);
        Err(failed)
    }

    #[cold]
    fn fail_download(&mut self, what: &str, path: &[u8]) -> Failed {
        let msg = Msg::new("not supported yet: a download, of '").text(what).text("' to '").bytes(path).text("'");
        self.failed(Class::Unsupported, msg)
    }

    /// `builtins.fetchTree`
    pub(crate) fn fetch_tree(&mut self, cell: Word) -> Answer {
        let value = self.forced(cell)?;
        let input = if self.is_set(value) { self.tree_argument(value)? } else { self.tree_url(value)? };
        self.check_is_locked(&input, "fetchTree")?;
        if text_attr(&input, "type") == Some("path") {
            if !text_attr(&input, "path").is_some_and(|path| path.starts_with('/')) {
                let shown = shown(&input);
                let failed =
                    self.failed(Class::Eval, format!("cannot fetch input '{shown}' because it uses a relative path"));
                self.trace(format!("while fetching the input '{shown}'"), None);
                return Err(failed);
            }
            let (path, input) = self.source_tree(&input)?;
            let path = self.syms.intern(&path);
            let mut entries = self.tree_entries(path, &input);
            return Ok(self.tree_set(&mut entries));
        }
        let is_git = text_attr(&input, "type") == Some("git");
        if is_git && text_attr(&input, "narHash").is_none() {
            let (path, input) = self.source_tree(&input)?;
            let path = self.syms.intern(&path);
            let mut entries = self.tree_entries(path, &input);
            self.add_count(&input, &mut entries);
            return Ok(self.tree_set(&mut entries));
        }
        let path = self.stored_tree(&input)?;
        let mut entries = self.tree_entries(path, &input);
        if is_git {
            self.add_count(&input, &mut entries);
        }
        let fail = internal_builtin("unknownTreeAttribute");
        for name in unknown_attributes(&input) {
            let name_sym = self.syms.intern(name.as_bytes());
            if !entries.iter().any(|entry| entry.0 == name_sym) {
                let what = self.heap.string(format!("the '{name}' of the input '{}'", shown(&input)).as_bytes(), 0);
                entries.push((name_sym, self.heap.app(fail, &[what])));
            }
        }
        Ok(self.tree_set(&mut entries))
    }

    fn tree_argument(&mut self, set: Word) -> Result<Attrs, Failed> {
        let Some(kind) = self.get(set, sym::TYPE) else {
            return Err(self.failed(Class::Eval, "argument 'type' is missing in call to 'fetchTree'"));
        };
        let kind = self.need_plain_string(kind);
        self.explain(kind, "while evaluating the `type` argument passed to 'fetchTree'")?;
        let mut input = self.input_of(set, "fetchTree")?;
        if input.contains_key("name") {
            return Err(self.failed(Class::Eval, "argument 'name' isn’t supported in call to 'fetchTree'"));
        }
        self.check_input(&mut input)?;
        if text_attr(&input, "type") == Some("git") {
            input.entry("shallow".into()).or_insert(Attr::Flag(true));
        }
        let shown = self.text_of_input(input.clone())?;
        if flag_attr(&input, "__final").map_err(|why| self.fail_reference(why))? {
            let msg = format!("input '{shown}' is not allowed to use the '__final' attribute");
            return Err(self.failed(Class::Eval, msg));
        }
        Ok(input)
    }

    fn tree_url(&mut self, value: Word) -> Result<Attrs, Failed> {
        let url = self.coerced(value, crate::ops::Coerce::PLAIN);
        let url = self.explain(url, "while evaluating the first argument passed to 'fetchTree'")?;
        if !self.has_feature("flakes") {
            let msg = "passing a string argument to 'fetchTree' requires the 'flakes' experimental feature";
            return Err(self.failed(Class::Eval, msg));
        }
        let url = String::from_utf8_lossy(self.text_of(url)).into_owned();
        match parse(&url, true) {
            Ok(mut reference) if reference.dir.is_empty() && !reference.bare => {
                self.read_input(&mut reference.input)?;
                self.text_of_input(reference.input.clone())?;
                Ok(reference.input)
            }
            Ok(_) => Err(self.unsupported(&format!("the input '{url}'"))),
            Err(Refused::Wrong(msg)) => Err(self.failed(Class::Eval, Msg::new(&msg))),
            Err(Refused::Unsupported(what)) => Err(self.unsupported(&what)),
        }
    }

    pub(crate) fn unknown_tree_attribute(&mut self, cell: Word) -> Answer {
        let what = self.need_plain_text(cell)?;
        Err(self.unsupported(&String::from_utf8_lossy(&what)))
    }

    /// `fetchTarball`, and with `Method::Flat` also `builtins.fetchurl`. `fetch` in fetchTree.cc.
    pub(crate) fn fetch_file(&mut self, cell: Word, method: Method) -> Answer {
        let function = if method == Method::Nar { "fetchTarball" } else { "fetchurl" };
        let value = self.forced(cell)?;
        let (mut url, mut digest, mut name) = (None, None, None);
        let is_set = self.is_set(value);
        if is_set {
            self.see_in_order(value, |vm, argument, cell| {
                let known = [&b"url"[..], b"sha256", b"name"];
                let Some(which) = known.iter().position(|&known| known == vm.syms.text(argument)) else {
                    let msg = Msg::new("unsupported argument '").bytes(vm.syms.text(argument));
                    return Err(vm.failed(Class::Eval, msg.text(&format!("' to '{function}'"))));
                };
                let text = vm.need_plain_text(cell);
                let what = ["url we", "sha256 of the content we", "name of the content we"][which];
                let at = Place::Attribute(vm.origin_of(value), argument);
                let text = vm.explain_attribute(text, &format!("while evaluating the {what} should fetch"), at)?;
                match which {
                    0 => url = Some(text),
                    1 => digest = Some(vm.parse_hash_or_empty(&text, Some(Algo::Sha256))?),
                    _ => name = Some(text),
                }
                Ok(())
            })?;
        } else {
            let text = self.need_plain_text(value);
            url = Some(self.explain(text, "while evaluating the url we should fetch")?);
        }
        let Some(mut url) = url else { return Err(self.failed(Class::Eval, "'url' argument required")) };
        if method == Method::Nar
            && let Some(channel) = url.strip_prefix(b"channel:")
        {
            url = [b"https://channels.nixos.org/", channel, b"/nixexprs.tar.xz"].concat();
        }
        let repair = match (is_set, &name) {
            (true, Some(_)) => format!("change the value for the 'name' attribute passed to '{function}',"),
            (true, None) => format!("add a valid 'name' attribute to the argument for '{function}',"),
            _ => format!("pass an attribute set with 'url' and 'name' attributes to '{function}', "),
        };
        let usual_name = if method == Method::Nar { b"source" } else { name_of_url(&url) };
        let name = name.filter(|name| !name.is_empty()).unwrap_or(usual_name.to_vec());
        let shown = String::from_utf8_lossy(&url).into_owned();
        if let Err(NameError(why)) = check_name(&name) {
            let msg =
                Msg::new("invalid store path name when fetching URL '").bytes(&url).text("': ").bytes(why.as_bytes());
            let msg = msg.text(&format!(". Please {repair} so that it can create a valid store path."));
            return Err(self.failed(Class::Eval, msg));
        }
        let Some(digest) = digest else {
            if self.options.pure {
                let msg = format!("in pure evaluation mode, '{function}' requires a 'sha256' argument");
                return Err(self.failed(Class::Eval, msg));
            }
            if method == Method::Nar {
                check_url(&shown).map_err(|why| self.fail_reference(why))?;
                self.check_local_archive(&shown)?;
            }
            return Err(self.unsupported(&format!("a download, of '{shown}'")));
        };
        let path = self.fixed_path(&name, method, &digest, 0)?;
        if !self.is_mounted(&path) {
            let Some(place) = find_object(&path) else {
                if method == Method::Nar {
                    check_url(&shown).map_err(|why| self.fail_reference(why))?;
                }
                return Err(self.fail_download(&shown, &path));
            };
            self.mount(&path, place, None);
        }
        let item = self.syms.intern(&path);
        let context = self.ctxs.one(Elem { item, tag: tag::PATH });
        Ok(self.heap.string(&path, context))
    }

    /// `emitTreeAttrs`. `tree_set` makes the set.
    pub(super) fn tree_entries(&mut self, store_path: Sym, input: &Attrs) -> Vec<(Sym, Word)> {
        let context = self.ctxs.one(Elem { item: store_path, tag: tag::PATH });
        let path = self.syms.text(store_path).to_vec();
        let mut entries = vec![(sym::OUT_PATH, self.heap.string(&path, context))];
        let mut add = |vm: &mut Vm, name: &str, value: Word| entries.push((vm.syms.intern(name.as_bytes()), value));
        if text_attr(input, "type") == Some("git") {
            add(self, "submodules", bool_word(input.get("submodules") == Some(&Attr::Flag(true))));
        }
        let mut texts = Vec::new();
        for name in ["narHash", "rev", "dirtyRev", "dirtyShortRev"] {
            texts.extend(text_attr(input, name).map(|text| (name, text.to_string())));
        }
        if let Some(rev) = text_attr(input, "rev") {
            texts.push(("shortRev", rev.chars().take(7).collect()));
        }
        if let Some(&Attr::Int(seconds)) = input.get("lastModified") {
            texts.push(("lastModifiedDate", date_text(seconds)));
        }
        for (name, text) in texts {
            let text = self.heap.string(text.as_bytes(), 0);
            add(self, name, text);
        }
        for name in ["revCount", "lastModified"] {
            if let Some(&Attr::Int(number)) = input.get(name) {
                let number = self.heap.int(number as i64);
                add(self, name, number);
            }
        }
        entries
    }
    pub(super) fn tree_set(&mut self, entries: &mut [(Sym, Word)]) -> Word {
        for name in TREE_NAMES {
            let name = self.syms.intern(name.as_bytes());
            if entries.iter().any(|entry| entry.0 == name) {
                self.ranks.note(name);
            }
        }
        self.set_of(entries, 0)
    }
}
