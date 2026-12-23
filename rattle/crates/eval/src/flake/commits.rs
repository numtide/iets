//! Source trees that are commits of a Git repository.

use super::Answer;
use super::reference::{Attr, Attrs, fixed_git_url, text_attr};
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

/// The folders that can have the repository. The last one of them is there only for a commit that the first one lacks.
fn places(input: &Attrs) -> Vec<Vec<u8>> {
    let url = text_attr(input, "url").unwrap_or("");
    let path = url.strip_prefix("file://").map(str::as_bytes);
    if let Some(path) = path.filter(|path| sys::lstat(&joined(path, b".git")).is_ok()) {
        return vec![joined(path, b".git")];
    }
    let is_shallow = has_flag(input, "shallow");
    vec![nix_copy(url, is_shallow), nix_copy(url, !is_shallow)]
}

impl Vm {
    /// The store path of a commit and its locked input.
    pub(super) fn commit_tree(&mut self, input: &Attrs) -> Result<(Vec<u8>, Attrs), Failed> {
        let is_unknown = |entry: &(&String, &Attr)| !KNOWN.contains(&&**entry.0);
        let unknown = input.iter().find(is_unknown).map(|entry| entry.0.clone());
        let unknown =
            unknown.or(["lfs", "verifyCommit"].map(String::from).into_iter().find(|name| has_flag(input, name)));
        if let Some(name) = unknown {
            return Err(self.unsupported(&format!("'{name}' for a Git repository")));
        }
        let Some(revision) = text_attr(input, "rev") else {
            return Err(self.unsupported(&format!("the input '{}', because it has no 'rev'", shown(input))));
        };
        let repositories = places(input).into_iter().map(|folder| Repository::new(&folder, own_cache()));
        let Some(repository) = repositories.into_iter().find(|repository| repository.has(revision)) else {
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
        let (store_path, _) = self.hashed_tree(folder, &mut input)?;
        Ok((store_path, input))
    }

    /// Adds `revCount` as a thunk, because it reads all commits. Nix does the same.
    pub(super) fn add_count(&mut self, input: &Attrs, entries: &mut Vec<(Sym, Word)>) {
        let name = self.syms.intern(b"revCount");
        if has_flag(input, "shallow") || entries.iter().any(|entry| entry.0 == name) {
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
        let mut repositories = places(&input).into_iter().map(|folder| Repository::new(&folder, own_cache()));
        let found = repositories.find(|repository| repository.has(&revision));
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
        let (path, input) = self.commit_tree(&input)?;
        let path = self.syms.intern(&path);
        let mut entries = self.tree_entries(path, &input);
        self.add_count(&input, &mut entries);
        let count = self.syms.intern(b"revCount");
        // `emptyRevFallback` of Nix, for a shallow repository.
        if !entries.iter().any(|entry| entry.0 == count) {
            entries.push((count, self.heap.int(0)));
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
