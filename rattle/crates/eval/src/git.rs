//! Commits of Git repositories that are on this computer. The program `git` reads them, as Nix needs it for a fetch.
//!
//! The source in Nix is git.cc in libfetchers. A tree is written to a folder of the user's cache at its first use.
//!
//! Each use of a tree renews the time of its folder, at most once a day. When a new tree is written, those that nobody used for
//! two weeks go away, and files that an ended process left there, too.

use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::ffi::OsStr;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{Error, Result, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use native::program::{Environment, run};

use crate::files::joined;
use crate::hash::{Algo, hash, write_nix32};
use crate::sys;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const UNUSED: Duration = Duration::from_secs(14 * DAY.as_secs());

pub struct Repository {
    /// `--git-dir=…`
    place: Vec<u8>,
    /// Where the files are that belong to it.
    folder: Option<Vec<u8>>,
    /// The folder for trees and for the files of one call.
    cache: Vec<u8>,
    /// A random number for the names of files. Two containers can have the same cache, and the same number of a process.
    number: u64,
}

/// The state of the folder that belongs to a repository. `WorkdirInfo` in git-utils.hh.
pub struct WorkTree {
    pub head: Option<String>,
    /// Some tracked file is not as in the head.
    pub is_dirty: bool,
    pub has_submodules: bool,
    /// The files that are tracked and exist, and the folders above them. Each path starts with a slash.
    pub files: HashSet<Vec<u8>>,
}

/// A line of `git ls-tree`.
struct Entry {
    mode: Vec<u8>,
    id: Vec<u8>,
    path: Vec<u8>,
}

impl Entry {
    /// The lines `MODE TYPE ID\tPATH` of `ls-tree`, or `MODE ID STAGE\tPATH` of `ls-files`.
    fn list(text: &[u8]) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for line in text.split(|&c| c == 0).filter(|line| !line.is_empty()) {
            let (head, path) = line.split_at(line.iter().position(|&c| c == b'\t').ok_or(wrong("ls-tree"))?);
            let words: Vec<&[u8]> = head.split(|&c| c == b' ').collect();
            let &[mode, middle, last] = &words[..] else { return Err(wrong("ls-tree")) };
            let id = if middle.len() > last.len() { middle } else { last };
            entries.push(Entry { mode: mode.to_vec(), id: id.to_vec(), path: path[1..].to_vec() });
        }
        Ok(entries)
    }
}

fn path_of(path: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(path))
}

fn wrong(what: &str) -> Error {
    Error::other(format!("git {what}"))
}

/// `$NAME`, or a folder in the home of the user.
fn user_folder(name: &[u8], in_home: &[u8]) -> Vec<u8> {
    match sys::env(name).filter(|folder| !folder.is_empty()) {
        Some(folder) => folder,
        None => joined(&sys::env(b"HOME").unwrap_or_default(), in_home),
    }
}

/// Where Nix has its copy of the repository at an URL. `getCachePath` in git.cc.
pub fn nix_copy(url: &str, is_shallow: bool) -> Vec<u8> {
    let cache = match sys::env(b"NIX_CACHE_HOME") {
        Some(folder) => folder,
        None => joined(&user_folder(b"XDG_CACHE_HOME", b".cache"), b"nix"),
    };
    let mut name = Vec::new();
    write_nix32(hash(Algo::Sha256, url.as_bytes()).as_bytes(), &mut name);
    if is_shallow {
        name.extend_from_slice(b"-shallow");
    }
    joined(&joined(&cache, b"gitv3"), &name)
}

/// The cache of this program.
pub fn own_folder() -> Vec<u8> {
    joined(&user_folder(b"XDG_CACHE_HOME", b".cache"), b"nixeval")
}

pub fn own_cache() -> Vec<u8> {
    joined(&own_folder(), b"git")
}

impl Repository {
    pub fn new(git_folder: &[u8], cache: Vec<u8>) -> Repository {
        let number = RandomState::new().build_hasher().finish();
        Repository { place: [b"--git-dir=", git_folder].concat(), folder: None, cache, number }
    }

    /// The repository `.git` in a folder.
    pub fn of_folder(folder: &[u8], cache: Vec<u8>) -> Repository {
        Repository { folder: Some(folder.to_vec()), ..Repository::new(&joined(folder, b".git"), cache) }
    }

    /// A name that no other process uses.
    fn own_file(&self, name: &str) -> Vec<u8> {
        joined(&self.cache, format!(".{}.{name}", self.number).as_bytes())
    }

    /// What `git` writes. `input` is the text for it.
    fn ask(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        self.ask_with(&[], args, input)
    }

    /// As `ask`, with these settings of `git`. A repository can name programs in its own settings, and Nix runs none of them.
    fn ask_with(&self, settings: &[(Vec<u8>, &str)], args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        let (list, output) = (self.own_file("in"), self.own_file("out"));
        fs::create_dir_all(path_of(&self.cache))?;
        fs::write(path_of(&list), input)?;
        let options = [&b"--no-replace-objects"[..], b"--no-optional-locks", b"-c", b"core.fsmonitor=false"];
        let mut words = vec![&b"git"[..]];
        words.extend(options);
        if let Some(folder) = &self.folder {
            words.extend([&b"-C"[..], folder]);
        }
        words.push(&self.place);
        words.extend(args.iter().map(|arg| arg.as_bytes()));
        let mut variables = settings_as_variables(settings);
        // Otherwise, `git` starts the program for the transport if an object is missing.
        variables.push(b"GIT_NO_LAZY_FETCH=1".to_vec());
        let variables: Vec<&[u8]> = variables.iter().map(Vec::as_slice).collect();
        // Nix does not read these variables. `git` sets some of them for its hooks, such as the path of the index.
        let environment = Environment { hidden: b"GIT_", extra: &variables };
        let status = run(&words, environment, Some(&list), &output);
        let text = sys::read_file(&output);
        for file in [list, output] {
            let _ = fs::remove_file(path_of(&file));
        }
        if status? == 0 { text } else { Err(wrong(args[0])) }
    }

    /// Settings that turn off the filters for the content of files.
    fn no_filters(&self) -> Vec<(Vec<u8>, &'static str)> {
        // It is an error if there are none.
        let keys = self.ask(&["config", "--name-only", "-z", "--get-regexp", "^filter[.]"], b"").unwrap_or_default();
        let filter_of = |key: &[u8]| Some(key[..key.iter().rposition(|&c| c == b'.')?].to_vec());
        let filters: HashSet<Vec<u8>> = keys.split(|&c| c == 0).filter_map(filter_of).collect();
        let settings = [(&b".clean"[..], ""), (b".process", ""), (b".required", "false")];
        let of_filter = |filter: &Vec<u8>| settings.map(|(name, value)| ([&filter[..], name].concat(), value));
        filters.iter().flat_map(of_filter).collect()
    }

    fn number(&self, args: &[&str]) -> Result<u64> {
        let text = self.ask(args, b"")?;
        String::from_utf8_lossy(&text).trim().parse().map_err(|_| wrong(args[0]))
    }

    pub fn has(&self, revision: &str) -> bool {
        self.ask(&["cat-file", "-e", &format!("{revision}^{{commit}}")], b"").is_ok()
    }

    /// The time of a commit, in seconds since 1970.
    pub fn time_of(&self, revision: &str) -> Result<u64> {
        self.number(&["log", "-1", "--no-show-signature", "--format=%ct", revision])
    }

    /// How many commits a commit has before it, with itself.
    pub fn count_of(&self, revision: &str) -> Result<u64> {
        self.number(&["rev-list", "--count", revision])
    }

    /// The commit that a name stands for.
    pub fn resolve(&self, name: &str) -> Option<String> {
        let commit = self.ask(&["rev-parse", "--quiet", "--verify", &format!("{name}^{{commit}}")], b"").ok()?;
        Some(String::from_utf8_lossy(&commit).trim().to_string())
    }

    /// `leave_out` is as for `tree`.
    pub fn work_tree(&self, leave_out: bool) -> Result<WorkTree> {
        let changes =
            ["status", "--porcelain", "-z", "--untracked-files=no", "--ignore-submodules=all", "--no-renames"];
        let changes = self.ask_with(&self.no_filters(), &changes, b"")?;
        let changes = || changes.split(|&c| c == 0).filter(|line| line.len() > 3);
        let is_deleted = |line: &&[u8]| line[..2].contains(&b'D');
        let deleted: HashSet<&[u8]> = changes().filter(is_deleted).map(|line| &line[3..]).collect();
        let index = self.ask(&["ls-files", "-z", "--stage"], b"")?;
        let index = Entry::list(&index)?;
        let mut files = HashSet::new();
        for entry in index.iter().filter(|entry| !deleted.contains(&entry.path[..])) {
            let ends = entry.path.iter().enumerate().filter(|&(_, &c)| c == b'/').map(|(at, _)| at);
            for end in ends.chain([entry.path.len()]) {
                if !files.contains(&entry.path[..end]) {
                    files.insert(entry.path[..end].to_vec());
                }
            }
        }
        if leave_out {
            let paths: Vec<&[u8]> = files.iter().map(|path| &path[..]).collect();
            let hidden = self.hidden("--cached", &paths)?;
            files.retain(|path| !is_below(&hidden, path));
        }
        Ok(WorkTree {
            head: self.resolve("HEAD"),
            is_dirty: changes().next().is_some(),
            has_submodules: index.iter().any(|entry| entry.mode == b"160000"),
            files: files.iter().map(|path| [b"/", &path[..]].concat()).collect(),
        })
    }

    pub fn is_shallow(&self) -> bool {
        self.ask(&["rev-parse", "--is-shallow-repository"], b"").is_ok_and(|answer| answer.starts_with(b"true"))
    }

    pub fn has_file(&self, revision: &str, file: &str) -> bool {
        self.ask(&["cat-file", "-e", &format!("{revision}:{file}")], b"").is_ok()
    }

    fn entries(&self, revision: &str) -> Result<Vec<Entry>> {
        let text = self.ask(&["ls-tree", "-r", "-t", "-z", "--full-tree", revision], b"")?;
        Entry::list(&text)
    }

    /// The folder with the files of a commit. With `leave_out`, it has no file with the attribute `export-ignore`.
    pub fn tree(&self, revision: &str, leave_out: bool) -> Result<Vec<u8>> {
        let name = if leave_out { format!("{revision}-exported") } else { revision.to_string() };
        let folder = joined(&self.cache, name.as_bytes());
        if renew(path_of(&folder)) {
            return Ok(folder);
        }
        let new = self.own_file("tree");
        let written = self.write_tree(revision, leave_out, path_of(&new));
        let written = written.and_then(|()| fs::rename(path_of(&new), path_of(&folder)));
        if let Err(error) = written {
            let _ = fs::remove_dir_all(path_of(&new));
            // Another process can be the first one.
            sys::lstat(&folder).map_err(|_| error)?;
        }
        self.clean();
        Ok(folder)
    }

    /// Removes old files from the cache. An error here changes no result.
    fn clean(&self) {
        let Ok(files) = fs::read_dir(path_of(&self.cache)) else { return };
        for file in files.flatten() {
            if let Some(limit) = time_to_keep(file.file_name().as_bytes()) {
                self.remove_old(&file.path(), limit);
            }
        }
    }

    fn remove_old(&self, file: &Path, limit: Duration) {
        let new = self.own_file("old");
        let new = path_of(&new);
        if !is_older(file, limit) || fs::rename(file, new).is_err() {
            return;
        }
        // Another process can have renewed the tree before the rename.
        let _ = if !is_older(new, limit) {
            fs::rename(new, file)
        } else if new.is_dir() {
            fs::remove_dir_all(new)
        } else {
            fs::remove_file(new)
        };
    }

    fn write_tree(&self, revision: &str, leave_out: bool, to: &Path) -> Result<()> {
        let mut entries = self.entries(revision)?;
        if leave_out {
            let paths: Vec<&[u8]> = entries.iter().map(|entry| &entry.path[..]).collect();
            let hidden = self.hidden(&format!("--source={revision}"), &paths)?;
            entries.retain(|entry| !is_below(&hidden, &entry.path));
        }
        let is_file = |entry: &&Entry| !matches!(&entry.mode[..], b"040000" | b"160000");
        let ids: Vec<&[u8]> = entries.iter().filter(is_file).flat_map(|entry| [&entry.id[..], b"\n"]).collect();
        let answer = self.ask(&["cat-file", "--batch"], &ids.concat())?;
        let mut rest = &answer[..];
        fs::create_dir_all(to)?;
        // The names in a tree can be anything. Each step makes a new file, so no path leads through a link of the tree.
        for entry in &entries {
            if entry.path.split(|&c| c == b'/').any(|name| matches!(name, b"" | b"." | b"..")) {
                return Err(Error::other(format!("a file has the name '{}'", String::from_utf8_lossy(&entry.path))));
            }
            let path = to.join(path_of(&entry.path));
            match &entry.mode[..] {
                // Nix shows a submodule as an empty folder.
                b"040000" | b"160000" => fs::create_dir(&path)?,
                b"120000" => std::os::unix::fs::symlink(path_of(next_object(&mut rest)?), &path)?,
                mode => {
                    fs::File::create_new(&path)?.write_all(next_object(&mut rest)?)?;
                    if mode == b"100755" {
                        fs::set_permissions(&path, PermissionsExt::from_mode(0o755))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The paths with the attribute `export-ignore`. `source` says where the files `.gitattributes` are.
    fn hidden(&self, source: &str, paths: &[&[u8]]) -> Result<HashSet<Vec<u8>>> {
        let has_attributes = |path: &&[u8]| path.rsplit(|&c| c == b'/').next() == Some(b".gitattributes");
        if !paths.iter().any(has_attributes) {
            return Ok(HashSet::new());
        }
        let paths: Vec<&[u8]> = paths.iter().flat_map(|&path| [path, b"\0"]).collect();
        let answer = self.ask(&["check-attr", source, "-z", "--stdin", "export-ignore"], &paths.concat())?;
        let words: Vec<&[u8]> = answer.split(|&c| c == 0).collect();
        Ok(words.chunks_exact(3).filter(|answer| answer[2] == b"set").map(|answer| answer[0].to_vec()).collect())
    }
}

/// How long a file of the cache stays after its last use. A file with another name belongs to somebody else.
fn time_to_keep(name: &[u8]) -> Option<Duration> {
    let tree = name.strip_suffix(b"-exported").unwrap_or(name);
    if matches!(tree.len(), 40 | 64) && tree.iter().all(u8::is_ascii_hexdigit) {
        return Some(UNUSED);
    }
    let mut parts = name.strip_prefix(b".")?.split(|&c| c == b'.');
    let is_number = parts.next()?.iter().all(u8::is_ascii_digit);
    (is_number && matches!(parts.next()?, b"in" | b"out" | b"tree" | b"old") && parts.next().is_none()).then_some(DAY)
}

fn is_older(file: &Path, limit: Duration) -> bool {
    let time = fs::symlink_metadata(file).and_then(|about| about.modified());
    time.is_ok_and(|time| time.elapsed().is_ok_and(|age| age > limit))
}

/// Whether the tree exists. It counts as used now.
fn renew(folder: &Path) -> bool {
    if is_older(folder, DAY) {
        let _ = fs::File::open(folder).and_then(|folder| folder.set_modified(SystemTime::now()));
    }
    folder.is_dir()
}

/// Settings of `git` for its environment. `-c` has no way to write a name with an equals sign.
fn settings_as_variables(settings: &[(Vec<u8>, &str)]) -> Vec<Vec<u8>> {
    let mut variables = vec![format!("GIT_CONFIG_COUNT={}", settings.len()).into_bytes()];
    for (i, (name, value)) in settings.iter().enumerate() {
        variables.push([format!("GIT_CONFIG_KEY_{i}=").as_bytes(), name].concat());
        variables.push(format!("GIT_CONFIG_VALUE_{i}={value}").into_bytes());
    }
    variables
}

/// Whether a path or a folder above it is in the set.
fn is_below(set: &HashSet<Vec<u8>>, path: &[u8]) -> bool {
    let ends = path.iter().enumerate().filter(|&(_, &c)| c == b'/').map(|(at, _)| at);
    !set.is_empty() && ends.chain([path.len()]).any(|end| set.contains(&path[..end]))
}

/// The next object in what `git cat-file --batch` writes: a line that ends with the size, the bytes, and a line end.
fn next_object<'a>(rest: &mut &'a [u8]) -> Result<&'a [u8]> {
    let line_end = rest.iter().position(|&c| c == b'\n').ok_or(wrong("cat-file"))?;
    let head = String::from_utf8_lossy(&rest[..line_end]).into_owned();
    let size = head.rsplit(' ').next().and_then(|size| size.parse::<usize>().ok());
    let start = line_end + 1;
    let end = start + size.ok_or(wrong("cat-file"))?;
    let bytes = rest.get(start..end).ok_or(wrong("cat-file"))?;
    *rest = rest.get(end + 1..).unwrap_or_default();
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two versions of a few files, for `git fast-import`.
    const HISTORY: &str = "blob\nmark :1\ndata 4\none\n\nblob\nmark :2\ndata 4\ntwo\n\nblob\nmark :3\ndata 21\n\
        hidden export-ignore\n\nblob\nmark :4\ndata 1\na\n\
        commit refs/heads/main\ncommitter t <t@example.org> 1704164645 +0000\ndata 3\none\nM 100644 :1 a\n\n\
        commit refs/heads/main\ncommitter t <t@example.org> 1704164646 +0000\ndata 3\ntwo\nM 100644 :2 a\n\
        M 100755 :1 x\nM 120000 :4 link\nM 100644 :3 .gitattributes\nM 100644 :1 sub/hidden\nM 100644 :1 sub/shown\n\n";

    /// A new folder with a repository in `source`. It goes away with its value.
    struct Folder(Vec<u8>);

    impl Folder {
        fn new(name: &str) -> Folder {
            let folder = std::env::temp_dir().join(format!("nixeval-{name}-{}", std::process::id()));
            let folder = Folder(folder.as_os_str().as_bytes().to_vec());
            fs::create_dir_all(path_of(&folder.place("source"))).unwrap();
            fs::write(path_of(&folder.place("history")), HISTORY).unwrap();
            folder.git(&[b"init", b"-b", b"main"], None);
            folder.git(&[b"fast-import"], Some(&folder.place("history")));
            folder.git(&[b"reset", b"--hard", b"main"], None);
            folder
        }

        fn place(&self, name: &str) -> Vec<u8> {
            joined(&self.0, name.as_bytes())
        }

        fn git(&self, args: &[&[u8]], input: Option<&[u8]>) {
            let source = self.place("source");
            let args = [&[&b"git"[..], b"-C", &source], args].concat();
            let environment = Environment { hidden: b"GIT_", extra: &[] };
            assert_eq!(run(&args, environment, input, &self.place("output")).unwrap(), 0);
        }

        /// Adds an object to the repository, and gives its number.
        fn object(&self, kind: &[u8], bytes: &[u8]) -> String {
            fs::write(path_of(&self.place("object")), bytes).unwrap();
            let args = [&b"hash-object"[..], b"-w", b"-t", kind, b"--literally", b"--stdin"];
            self.git(&args, Some(&self.place("object")));
            String::from_utf8(sys::read_file(&self.place("output")).unwrap()).unwrap().trim().to_string()
        }

        /// A tree with entries `MODE NAME`, and the numbers of their objects.
        fn tree(&self, entries: &[(&str, &str)]) -> String {
            let digit = |c: u8| (c as char).to_digit(16).unwrap() as u8;
            let bytes = |id: &str| id.as_bytes().chunks(2).map(|c| digit(c[0]) << 4 | digit(c[1])).collect::<Vec<u8>>();
            let entries = entries.iter().flat_map(|(entry, id)| [entry.as_bytes(), b"\0", &bytes(id)].concat());
            self.object(b"tree", &entries.collect::<Vec<u8>>())
        }

        fn commit(&self, tree: &str) -> String {
            let person = "t <t@example.org> 1704164645 +0000";
            self.object(b"commit", format!("tree {tree}\nauthor {person}\ncommitter {person}\n\nx\n").as_bytes())
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(path_of(&self.0));
        }
    }

    fn sorted(tree: WorkTree) -> Vec<String> {
        let mut files: Vec<String> = tree.files.iter().map(|file| String::from_utf8_lossy(file).into_owned()).collect();
        files.sort();
        files
    }

    #[test]
    fn reads_the_state_of_a_folder() {
        let folder = Folder::new("work-tree");
        let repository = Repository::of_folder(&folder.place("source"), folder.place("cache"));
        let all = ["/.gitattributes", "/a", "/link", "/sub", "/sub/hidden", "/sub/shown", "/x"];
        let write = |file: &str| fs::write(path_of(&folder.place("source")).join(file), "new").unwrap();
        write("unknown");
        let tree = repository.work_tree(false).unwrap();
        assert_eq!((tree.head.clone(), tree.is_dirty), (repository.resolve("main"), false));
        assert_eq!(sorted(tree), all);
        let shown: Vec<&str> = all.into_iter().filter(|&file| file != "/sub/hidden").collect();
        assert_eq!(sorted(repository.work_tree(true).unwrap()), shown);

        fs::remove_file(path_of(&folder.place("source/a"))).unwrap();
        write("new");
        folder.git(&[b"add", b"new"], None);
        let tree = repository.work_tree(false).unwrap();
        assert!(tree.is_dirty && !tree.has_submodules);
        assert_eq!(sorted(tree), ["/.gitattributes", "/link", "/new", "/sub", "/sub/hidden", "/sub/shown", "/x"]);
    }

    #[test]
    fn runs_no_program_of_a_repository() {
        let folder = Folder::new("programs");
        let mark = String::from_utf8(folder.place("mark")).unwrap();
        for (name, value) in [
            ("filter.a.process", format!("touch {mark}")),
            ("filter.a.required", "true".to_string()),
            ("filter.b=c.clean", format!("touch {mark}; cat")),
            ("core.fsmonitor", format!("touch {mark}")),
            ("extensions.partialClone", "origin".to_string()),
            ("remote.origin.promisor", "true".to_string()),
            ("remote.origin.url", format!("ext::touch {mark}")),
            ("protocol.ext.allow", "always".to_string()),
        ] {
            folder.git(&[b"config", name.as_bytes(), value.as_bytes()], None);
        }
        fs::write(path_of(&folder.place("source/.git/info/attributes")), "a filter=a\nx filter=b=c\n").unwrap();
        // The status compares the content if the times are other ones.
        for file in ["source/a", "source/x"] {
            let path = folder.place(file);
            fs::copy(path_of(&path), path_of(&folder.place("copy"))).unwrap();
            fs::rename(path_of(&folder.place("copy")), path_of(&path)).unwrap();
        }
        let repository = Repository::of_folder(&folder.place("source"), folder.place("cache"));
        assert!(!repository.work_tree(true).unwrap().is_dirty);
        assert!(!repository.has("0000000000000000000000000000000000000001"));
        assert!(sys::lstat(mark.as_bytes()).is_err());
    }

    #[test]
    fn old_trees_go_away() {
        let folder = Folder::new("old");
        let repository = Repository::new(&folder.place("source/.git"), folder.place("cache"));
        let trees = ["a", "b", "c"].map(|name| {
            let file = folder.object(b"blob", name.as_bytes());
            folder.commit(&folder.tree(&[(&format!("100644 {name}"), &file)]))
        });
        let cache = folder.place("cache");
        let make_older = |name: &str, days: u64| {
            let file = fs::File::open(path_of(&joined(&cache, name.as_bytes()))).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(days * DAY.as_secs())).unwrap();
        };
        let names = || {
            let mut names: Vec<_> = sys::read_dir(&cache).unwrap().into_iter().map(|file| file.0).collect();
            names.sort();
            names.into_iter().map(|name| String::from_utf8(name).unwrap()).collect::<Vec<_>>()
        };
        for tree in &trees[..2] {
            repository.tree(tree, false).unwrap();
        }
        for name in ["other", ".1.other", "0123.tree", ".7.in", ".8.out"] {
            fs::write(path_of(&joined(&cache, name.as_bytes())), "").unwrap();
        }
        fs::create_dir_all(path_of(&joined(&cache, b".9.tree/sub"))).unwrap();
        for name in ["other", ".1.other", "0123.tree", ".7.in", ".9.tree", &trees[0], &trees[1]] {
            make_older(name, 15);
        }
        // This use renews its time.
        repository.tree(&trees[1], false).unwrap();
        assert_eq!(names().len(), 8);
        repository.tree(&trees[2], false).unwrap();
        let mut kept = vec!["other", ".1.other", "0123.tree", ".8.out", &trees[1], &trees[2]];
        kept.sort();
        assert_eq!(names(), kept);
    }

    #[test]
    fn a_tree_makes_no_file_outside_of_its_folder() {
        let folder = Folder::new("names");
        let repository = Repository::new(&folder.place("source/.git"), folder.place("cache"));
        let file = &folder.object(b"blob", b"x")[..];
        let link = &folder.object(b"blob", &folder.0)[..];
        let link_to_file = &folder.object(b"blob", &folder.place("outside"))[..];
        let inner = &folder.tree(&[("100644 outside", file)])[..];
        for tree in [
            folder.tree(&[("40000 ..", inner)]),
            folder.tree(&[("100644 ../outside", file)]),
            folder.tree(&[("120000 a", link), ("40000 a", inner)]),
            folder.tree(&[("120000 a", link_to_file), ("100644 a", file)]),
        ] {
            assert!(repository.tree(&folder.commit(&tree), false).is_err());
        }
        assert!(sys::lstat(&folder.place("outside")).is_err() && sys::lstat(&folder.place("cache/outside")).is_err());
        let good = folder.commit(&folder.tree(&[("40000 .git", inner), ("120000 a", link)]));
        assert_eq!(sys::read_dir(&repository.tree(&good, false).unwrap()).unwrap().len(), 2);
    }

    #[test]
    fn reads_commits() {
        let folder = Folder::new("commits");
        let place = |name: &str| folder.place(name);
        let revision = Repository::new(&place("source/.git"), place("cache")).resolve("main").unwrap();
        let revision = &revision[..];

        let repository = Repository::new(&place("source/.git"), place("cache"));
        assert_eq!(repository.resolve("nope"), None);
        assert!(repository.has(revision) && !repository.has("0000000000000000000000000000000000000000"));
        assert_eq!((repository.count_of(revision).unwrap(), repository.is_shallow()), (2, false));
        assert_eq!(repository.time_of(revision).unwrap(), 1_704_164_646);
        assert!(repository.has_file(revision, "sub/shown") && !repository.has_file(revision, "sub/other"));
        for leave_out in [false, true, true] {
            let tree = repository.tree(revision, leave_out).unwrap();
            assert_eq!(sys::read_file(&joined(&tree, b"a")).unwrap(), b"two\n");
            assert_eq!(sys::read_link(&joined(&tree, b"link")).unwrap(), b"a");
            assert_eq!(sys::lstat(&joined(&tree, b"x")).unwrap(), sys::FileKind::Regular { executable: true });
            assert_eq!(sys::lstat(&joined(&tree, b"sub/shown")).unwrap(), sys::FileKind::Regular { executable: false });
            assert_eq!(sys::lstat(&joined(&tree, b"sub/hidden")).is_err(), leave_out);
        }
        assert_eq!(sys::read_dir(&place("cache")).unwrap().len(), 2);
    }
}
