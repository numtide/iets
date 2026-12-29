//! Source trees that are commits of a Git repository.

use std::sync::Arc;

use super::Answer;
use super::reference::{Attr, Attrs, path_of_url, text_attr};
use super::trees::shown;
use crate::builtins::internal_builtin;
use crate::error::{Class, Failed, Msg};
use crate::files::{absolute, joined};
use crate::git::{Repository, nix_copy, own_cache};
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
    let folder = absolute(path_of_url(text_attr(input, "url")?)?.as_bytes());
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
                let path = if path.starts_with('/') { path.into_bytes() } else { absolute(path.as_bytes()) };
                let msg = Msg::new("Git repository \"").bytes(&path).text("\" does not exist.");
                Err(self.failed(Class::Eval, msg))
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
        let url = text_attr(input, "url").unwrap_or_default();
        let path = path_of_url(url);
        let has_work_tree = |path: &str| sys::lstat(&joined(&absolute(path.as_bytes()), b".git")).is_ok();
        let is_absent = |path: &str| sys::lstat(path.as_bytes()).is_err();
        if path.as_ref().is_some_and(|path| !path.starts_with('/') && (has_work_tree(path) || is_absent(path))) {
            self.warn(&format!(
                "Fetching Git repository '{url}', which uses a path relative to the current directory. This is not \
                 supported and will stop working in a future release. See https://github.com/NixOS/nix/issues/12281 for \
                 details."
            ));
            self.go_on()?;
        }
        self.need_folder(input)?;
        if has_flag(input, "exportIgnore") && has_flag(input, "submodules") {
            return Err(self.failed(Class::Eval, "exportIgnore and submodules are not supported together yet"));
        }
        if path.is_some_and(|path| !is_repository(&absolute(path.as_bytes()))) {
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

    /// The error for a file that the store object of a Git input does not have. `locked` is the input with its commit.
    pub(super) fn need_tracked(
        &mut self,
        input: &Attrs,
        locked: &Attrs,
        object: &[u8],
        name: &str,
    ) -> Result<(), Failed> {
        if text_attr(input, "type") != Some("git") || self.file_kind(&joined(object, name.as_bytes()), false)?.is_some()
        {
            return Ok(());
        }
        let is_work_tree = ["ref", "rev"].iter().all(|&name| text_attr(input, name).is_none());
        let Some(folder) = local_folder(input).filter(|_| is_work_tree) else {
            let mut locked = locked.clone();
            locked.entry("ref".into()).or_insert(Attr::Text("HEAD".into()));
            let msg = format!("path '«{}»/{name}' does not exist", shown(&locked));
            return Err(self.failed(Class::Eval, msg));
        };
        let shown = String::from_utf8_lossy(&folder).into_owned();
        let msg = if sys::lstat(&joined(&folder, name.as_bytes())).is_ok() {
            format!(
                "Path '{name}' in the repository \"{shown}\" is not tracked by Git.\n\nTo make it visible to Nix, run:\n\n\
                 git -C \"{shown}\" add -N \"{name}\""
            )
        } else {
            format!("Path '{name}' does not exist in Git repository \"{shown}\".")
        };
        Err(self.failed(Class::Eval, msg))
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
            self.go_on()?;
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
        let (store_path, _) = self.hashed_tree(folder, Some(Arc::new(state.files)), &mut input)?;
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
        let found = repository.tree(revision).and_then(|tree| {
            let leave_out = has_flag(input, "exportIgnore");
            let kept = if leave_out { repository.exported(revision, &tree)? } else { None };
            Ok((tree, kept, repository.time_of(revision)?))
        });
        let (tree, kept, time) = match found {
            Ok(found) => found,
            Err(error) => {
                let msg = format!("cannot read the commit '{revision}' of '{}': {error}", shown(input));
                return Err(self.failed(Class::Io, msg));
            }
        };
        let mut input = input.clone();
        input.entry("lastModified".into()).or_insert(Attr::Int(time));
        let store_path = match kept {
            None => self.known_tree(tree.folder, None, &tree.digest, &mut input)?,
            kept => self.hashed_tree(tree.folder, kept.map(Arc::new), &mut input)?.0,
        };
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
        let count = internal_builtin("countRevisions");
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
        Ok(self.tree_set(&mut entries))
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
        self.check_input(&mut input)?;
        if let Some(revision) = text_attr(&input, "rev") {
            let revision = self.parse_revision(revision.to_string().as_bytes())?.base16();
            input.insert("rev".into(), Attr::Text(revision));
        }
        if !has_flag(&input, "submodules") {
            input.entry("exportIgnore".into()).or_insert(Attr::Flag(true));
        }
        Ok(input)
    }
}
