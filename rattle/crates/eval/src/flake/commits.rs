//! Source trees that are commits of a Git repository.

use std::rc::Rc;

use super::Answer;
use super::reference::{Attr, Attrs, fixed_git_url, path_of_url, text_attr};
use super::trees::shown;
use crate::error::{Class, Failed};
use crate::files::joined;
use crate::git::{Repository, nix_copy, own_cache};
use crate::hash::Algo;
use crate::sym;
use crate::sys;
use crate::vm::Vm;
use crate::word::*;

const KNOWN: [&str; 15] = [
    "type",
    "url",
    "rev",
    "ref",
    "name",
    "submodules",
    "shallow",
    "allRefs",
    "exportIgnore",
    "narHash",
    "lastModified",
    "revCount",
    "lfs",
    "verifyCommit",
    "dir",
];

fn has_flag(input: &Attrs, name: &str) -> bool {
    input.get(name) == Some(&Attr::Flag(true))
}

/// The repositories that can have a commit. The last one of them is there only for a commit that the first one lacks.
fn places(input: &Attrs) -> Vec<Repository> {
    let url = text_attr(input, "url").unwrap_or("");
    if let Some(folder) = local_folder(input) {
        return vec![Repository::of_folder(&folder, own_cache())];
    }
    let is_shallow = has_flag(input, "shallow");
    [is_shallow, !is_shallow].map(|is_shallow| Repository::new(&nix_copy(url, is_shallow), own_cache())).into()
}

/// The folder on this computer that has the repository `.git`.
fn local_folder(input: &Attrs) -> Option<Vec<u8>> {
    let folder = path_of_url(text_attr(input, "url")?)?.into_bytes();
    sys::lstat(&joined(&folder, b".git")).is_ok().then_some(folder)
}

/// A store path and a locked input.
pub(super) type Tree = Result<(Vec<u8>, Attrs), Failed>;

/// Whether a folder has a repository or is one.
fn is_repository(folder: &[u8]) -> bool {
    [&b".git"[..], b"HEAD"].iter().any(|name| sys::lstat(&joined(folder, name)).is_ok())
}

impl Vm {
    /// A local repository must be there.
    pub(crate) fn need_folder(&mut self, input: &Attrs) -> Result<(), Failed> {
        match text_attr(input, "url").and_then(path_of_url) {
            Some(path) if sys::lstat(path.as_bytes()).is_err() => {
                Err(self.failed(Class::Eval, format!("Git repository \"{path}\" does not exist.")))
            }
            _ => Ok(()),
        }
    }

    /// The store path of a Git repository and its locked input.
    pub(super) fn git_tree(&mut self, input: &Attrs) -> Tree {
        let is_unknown = |entry: &(&String, &Attr)| !KNOWN.contains(&&**entry.0);
        let unknown = input.iter().find(is_unknown).map(|entry| entry.0.clone());
        let unknown =
            unknown.or(["lfs", "verifyCommit"].map(String::from).into_iter().find(|name| has_flag(input, name)));
        if let Some(name) = unknown {
            return Err(self.unsupported(&format!("'{name}' for a Git repository")));
        }
        self.need_folder(input)?;
        if let Some(url) = text_attr(input, "url")
            && let Some(path) = path_of_url(url)
            && !is_repository(path.as_bytes())
        {
            return Err(self.failed(Class::Eval, format!("Failed to fetch git repository '{url}'")));
        }
        let (Some(folder), None) = (local_folder(input), text_attr(input, "rev")) else {
            return self.commit_tree(input);
        };
        let repository = Repository::of_folder(&folder, own_cache());
        let Some(name) = text_attr(input, "ref") else { return self.work_tree(folder, &repository, input) };
        let Some(revision) = repository.resolve(name) else {
            let msg = format!("resolving Git reference '{name}': revspec '{name}' not found (libgit2 error code = 4)");
            return Err(self.failed(Class::Eval, msg));
        };
        let mut input = input.clone();
        input.insert("rev".into(), Attr::Text(revision));
        self.commit_tree(&input)
    }

    /// The files of a folder that its repository knows. `getAccessorFromWorkdir`
    fn work_tree(&mut self, folder: Vec<u8>, repository: &Repository, input: &Attrs) -> Tree {
        let shown = String::from_utf8_lossy(&folder).into_owned();
        let state = repository.work_tree(has_flag(input, "exportIgnore"));
        let time = |head: &Option<String>| head.as_ref().map_or(Ok(0), |head| repository.time_of(head));
        let (state, time) = match state.and_then(|state| time(&state.head).map(|time| (state, time))) {
            Ok(found) => found,
            Err(error) => {
                return Err(self.failed(Class::Io, format!("cannot read the Git repository '{shown}': {error}")));
            }
        };
        if state.has_submodules && has_flag(input, "submodules") {
            return Err(self.unsupported(&format!("the submodules of '{shown}'")));
        }
        let mut input = input.clone();
        if state.is_dirty {
            self.warn(&format!("Git tree '{shown}' is dirty"));
        }
        match state.head {
            Some(head) if state.is_dirty => {
                input.insert("dirtyShortRev".into(), Attr::Text(format!("{}-dirty", &head[..7])));
                input.insert("dirtyRev".into(), Attr::Text(head + "-dirty"));
            }
            Some(head) => drop(input.insert("rev".into(), Attr::Text(head))),
            None if state.is_dirty => {}
            None => {
                input.insert("rev".into(), Attr::Text("0".repeat(40)));
                input.insert("revCount".into(), Attr::Int(0));
            }
        }
        input.insert("lastModified".into(), Attr::Int(time));
        let (store_path, _) = self.hashed_tree(folder, Some(Rc::new(state.files)), &mut input)?;
        Ok((store_path, input))
    }

    /// The files of a commit. `getAccessorFromCommit`
    fn commit_tree(&mut self, input: &Attrs) -> Tree {
        let Some(revision) = text_attr(input, "rev") else {
            return Err(self.unsupported(&format!("the input '{}', because it has no 'rev'", shown(input))));
        };
        let Some(repository) = places(input).into_iter().find(|repository| repository.has(revision)) else {
            return Err(self.unsupported(&format!("a download, of '{}'", shown(input))));
        };
        if has_flag(input, "submodules") && repository.has_file(revision, ".gitmodules") {
            return Err(self.unsupported(&format!("the submodules of '{}'", shown(input))));
        }
        let found = repository.tree(revision, has_flag(input, "exportIgnore"));
        let found = found.and_then(|folder| Ok((folder, repository.time_of(revision)?)));
        let (folder, time) = match found {
            Ok(found) => found,
            Err(error) => {
                let msg = format!("cannot read the commit '{revision}' of '{}': {error}", shown(input));
                return Err(self.failed(Class::Io, msg));
            }
        };
        let mut input = input.clone();
        input.entry("lastModified".into()).or_insert(Attr::Int(time));
        let (store_path, _) = self.hashed_tree(folder, None, &mut input)?;
        Ok((store_path, input))
    }

    /// Adds `revCount` as a thunk, because it reads all commits. Nix does the same.
    pub(super) fn add_count(&mut self, input: &Attrs, entries: &mut Vec<(Sym, Word)>) {
        let name = self.syms.intern(b"revCount");
        let revision = text_attr(input, "rev");
        if has_flag(input, "shallow") || revision.is_none() || entries.iter().any(|entry| entry.0 == name) {
            return;
        }
        let url = self.heap.string(text_attr(input, "url").unwrap_or("").as_bytes(), 0);
        let revision = self.heap.string(text_attr(input, "rev").unwrap_or("").as_bytes(), 0);
        let count = self.internal_builtin("countRevisions");
        entries.push((name, self.heap.app(count, &[url, revision])));
    }

    pub(crate) fn count_revisions(&mut self, url: Word, revision: Word) -> Answer {
        let [url, revision] = [self.need_plain_text(url)?, self.need_plain_text(revision)?];
        let [url, revision] = [url, revision].map(|text| String::from_utf8_lossy(&text).into_owned());
        let input = Attrs::from([("url".to_string(), Attr::Text(url.clone()))]);
        let found = places(&input).into_iter().find(|repository| repository.has(&revision));
        let Some(repository) = found else { return Err(self.unsupported(&format!("a download, of '{url}'"))) };
        if repository.is_shallow() {
            let msg = format!("'{url}' is a shallow Git repository, so 'revCount' is not available");
            return Err(self.failed(Class::Eval, msg));
        }
        match repository.count_of(&revision) {
            Ok(count) => Ok(self.heap.int(count as i64)),
            Err(error) => Err(self.failed(Class::Io, format!("cannot count the commits of '{url}': {error}"))),
        }
    }

    /// `builtins.fetchGit`
    pub(crate) fn fetch_git(&mut self, cell: Word) -> Answer {
        let input = self.git_argument(cell)?;
        self.check_is_locked(&input, "fetchGit")?;
        let (path, input) = self.source_tree(&input)?;
        let path = self.syms.intern(&path);
        let mut entries = self.tree_entries(path, &input);
        self.add_count(&input, &mut entries);
        // `emptyRevFallback` of Nix, for changed files and for a shallow repository.
        let revision = self.heap.string(&[b'0'; 40], 0);
        let short_revision = self.heap.string(&[b'0'; 7], 0);
        let count = self.heap.int(0);
        for (name, value) in [("rev", revision), ("shortRev", short_revision), ("revCount", count)] {
            let name = self.syms.intern(name.as_bytes());
            if !entries.iter().any(|entry| entry.0 == name) {
                entries.push((name, value));
            }
        }
        Ok(self.set_of(&mut entries, 0))
    }

    fn git_argument(&mut self, cell: Word) -> Result<Attrs, Failed> {
        let value = self.forced(cell)?;
        let mut input = if self.is_set(value) {
            if self.get(value, sym::TYPE).is_some() {
                return Err(self.failed(Class::Eval, "unexpected argument 'type'"));
            }
            self.input_of(value, "fetchGit")?
        } else {
            let url = self.coerced(value, crate::ops::Coerce::PLAIN);
            let url = self.explain(url, "while evaluating the first argument passed to 'fetchGit'")?;
            Attrs::from([("url".into(), Attr::Text(String::from_utf8_lossy(self.text_of(url)).into_owned()))])
        };
        input.insert("type".into(), Attr::Text("git".into()));
        self.check_input(&input)?;
        let Some(url) = text_attr(&input, "url") else {
            return Err(self.failed(Class::Eval, "input attribute 'url' is missing"));
        };
        let url = fixed_git_url(url).map_err(|why| self.fail_reference(why))?;
        input.insert("url".into(), Attr::Text(url));
        if let Some(revision) = text_attr(&input, "rev") {
            let revision = self.parse_hash(revision.to_string().as_bytes(), Some(Algo::Sha1))?.base16();
            input.insert("rev".into(), Attr::Text(revision));
        }
        if !has_flag(&input, "submodules") {
            input.entry("exportIgnore".into()).or_insert(Attr::Flag(true));
        }
        Ok(input)
    }
}
