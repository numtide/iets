//! git. The tree is what git.cc:getAccessorFromWorkdir copies: the index
//! entries that still exist, no `.git`, no submodules. Each command that reads
//! the working tree is a `Cmd` observation. The date and the count follow from
//! the revision, which is one, so they are none (git.cc:getLastModified and
//! getRevCount keep them by revision). The tree of a revision follows from
//! it too; the name of a branch or a tag is a `Cmd` observation of the refs.

use crate::sys::fs::{canonicalize, ctime_ns, file_id, is_executable, mtime_ns, write_all_at};
use crate::sys::{self, OsStrExt};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{iter, str, thread};

use super::{Commit, Entry, Scm, Snapshot, read_spool};
use crate::fetch::{git as clone, spool};
use crate::git;
use crate::trace::{Kind, Obs, Query, Trace, run_query};

const NULL_REV: &str = "0000000000000000000000000000000000000000";

pub struct Git;

fn no_git(e: io::Error) -> String {
    format!("iets: cannot run git: {e}")
}

/// `git ARGS` in `root`, which is no observation: its exit status and its
/// stdout.
fn run(root: &Path, args: &[&str]) -> Result<(i32, Vec<u8>), String> {
    git::output(git::plumbing(root).args(args)).map_err(no_git)
}

/// A traced query and its exit status.
fn ask(trace: &Trace, root: &Path, q: Query) -> Result<(i32, Vec<u8>), String> {
    trace.query(root, q).map_err(no_git)
}

/// A traced query that has to succeed.
fn query(trace: &Trace, root: &Path, q: Query) -> Result<Vec<u8>, String> {
    succeeded(root, &q.argv()[1..], ask(trace, root, q)?)
}

/// `git ARGS` in `root`, which has to succeed.
fn output(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    succeeded(root, args, run(root, args)?)
}

fn succeeded(root: &Path, args: &[&str], out: (i32, Vec<u8>)) -> Result<Vec<u8>, String> {
    let (status, out) = out;
    if status != 0 {
        return Err(format!(
            "iets: `git {}` failed in '{}' (exit {status})",
            args.join(" "),
            root.display()
        ));
    }
    Ok(out)
}

/// The path that git prints as a line. A space can be its last character.
fn printed_path(out: &[u8]) -> &[u8] {
    out.strip_suffix(b"\n").unwrap_or(out)
}

/// A number that follows from a revision. The revision is an observation,
/// so this command is none.
fn of_rev(root: &Path, args: &[&str]) -> Result<u64, String> {
    let out = output(root, args)?;
    Ok(String::from_utf8_lossy(&out).trim().parse().unwrap_or(0))
}

/// `git ARGS` in `root` with `stdin` as its input; the exit status and the
/// output. No observation.
fn piped<T>(
    root: &Path,
    args: &[&str],
    stdin: Vec<u8>,
    read: impl FnOnce(ChildStdout) -> io::Result<T>,
) -> Result<(i32, T), String> {
    let fail = |e: io::Error| {
        format!(
            "iets: `git {}` failed in '{}': {e}",
            args[0],
            root.display()
        )
    };
    let mut child = git::plumbing(root)
        .args(args)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(fail)?;
    let mut input = child.stdin.take().expect("piped");
    let writer = thread::spawn(move || input.write_all(&stdin));
    let out = read(child.stdout.take().expect("piped"));
    let status = child.wait();
    let _ = writer.join();
    Ok((
        status.map_err(fail)?.code().unwrap_or(-1),
        out.map_err(fail)?,
    ))
}

/// A file that changes an answer and that git tracks nowhere: its bytes, or
/// its absence, become an observation.
fn observe(trace: &Trace, p: &Path) -> Option<Vec<u8>> {
    let path = p.as_os_str().as_bytes();
    let bytes = (|| {
        let file = sys::fs::open_nonblocking(p).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        trace.read_open_file(p, &file, &meta).ok()
    })();
    if bytes.is_none() {
        trace.stat_now(path, true);
    }
    bytes
}

/// The attribute files that libgit2 reads beside the `.gitattributes` of
/// the tree, as Nix opens a repository: `$GIT_DIR/info/attributes` and the
/// file `core.attributesFile` names. libgit2 has no default for the second,
/// where git reads `$XDG_CONFIG_HOME/git/attributes`, so the `-c` this
/// gives makes git read the same files. Both files, and the setting, are
/// observed.
fn attr_files(trace: &Trace, root: &Path) -> Result<String, String> {
    let info = output(root, &["rev-parse", "--git-path", "info/attributes"])?;
    let info = String::from_utf8_lossy(&info).trim_end().to_string();
    observe(trace, &root.join(info));
    let (status, global) = ask(trace, root, Query::GitAttributesFile)?;
    let global = String::from_utf8_lossy(printed_path(&global)).to_string();
    if status != 0 || global.is_empty() {
        return Ok("core.attributesFile=/dev/null".into());
    }
    observe(trace, &root.join(&global));
    Ok(format!("core.attributesFile={global}"))
}

/// Paths with a given attribute value, relative to the repository root.
/// `source` is `--cached` for the index or `--source=REV` for a revision.
pub(crate) fn attribute_paths(
    trace: &Trace,
    root: &Path,
    source: &str,
    attr: (&str, &[u8]),
    paths: impl Iterator<Item = impl AsRef<[u8]>>,
) -> Result<Option<HashSet<Vec<u8>>>, String> {
    let config = attr_files(trace, root)?;
    let mut stdin = Vec::new();
    for p in paths {
        stdin.extend_from_slice(p.as_ref());
        stdin.push(0);
    }
    let args = ["-c", &config, "check-attr", source, "-z", "--stdin", attr.0];
    let (status, out) = piped(root, &args, stdin, |mut pipe| {
        let mut out = Vec::new();
        pipe.read_to_end(&mut out)?;
        Ok(out)
    })?;
    if status != 0 {
        return Ok(None);
    }
    let fields: Vec<&[u8]> = out.split(|&b| b == 0).collect();
    Ok(Some(
        fields
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|[_, _, info]| *info == attr.1)
            .map(|[path, _, _]| path.to_vec())
            .collect(),
    ))
}

/// The entries of `paths` that `export-ignore` drops, after the
/// `.gitattributes` in the index (git-utils.cc:GitExportIgnoreSourceAccessor
/// on a working tree). The index is what `ls-files` observes, so this query
/// is none.
fn export_ignored(
    trace: &Trace,
    root: &Path,
    paths: &HashSet<PathBuf>,
) -> Result<HashSet<PathBuf>, String> {
    let rel = paths
        .iter()
        .filter_map(|p| p.strip_prefix(root).ok())
        .map(|p| p.as_os_str().as_bytes());
    let dropped = attribute_paths(trace, root, "--cached", ("export-ignore", b"set"), rel)?
        .ok_or_else(|| format!("iets: `git check-attr` failed in '{}'", root.display()))?;
    Ok(dropped
        .iter()
        .map(|p| root.join(OsStr::from_bytes(p)))
        .collect())
}

/// The directories that hold `path`, `""` for the root first.
fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    let ends = path.iter().enumerate().filter(|(_, b)| **b == b'/');
    iter::once(&path[..0]).chain(ends.map(|(i, _)| &path[..i]))
}

fn attributes_in(dir: &[u8]) -> Vec<u8> {
    match dir {
        [] => b".gitattributes".to_vec(),
        d => [d, b"/.gitattributes"].concat(),
    }
}

/// git-utils.cc:GitExportIgnoreSourceAccessor at a revision asks libgit2
/// with `GIT_ATTR_CHECK_INCLUDE_COMMIT`, which reads the `.gitattributes`
/// of the working tree and of the index as well as the commit's. `git
/// check-attr --source` reads the commit's alone, so it answers the same
/// only when the other two hold the commit's files. The working tree's are
/// observed, and the index through `ls-files`.
fn same_attributes(
    trace: &Trace,
    root: &Path,
    dirs: &HashSet<Vec<u8>>,
    oids: &HashMap<Vec<u8>, Vec<u8>>,
    blobs: &HashMap<Vec<u8>, Vec<u8>>,
) -> Result<bool, String> {
    let ls = query(trace, root, Query::GitLsFiles)?;
    for entry in ls.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let path = &entry[tab + 1..];
        let dir = path.strip_suffix(b".gitattributes");
        let dir = dir.and_then(|d| match d {
            [] => Some(&d[..0]),
            d => d.strip_suffix(b"/"),
        });
        if dir.is_some_and(|d| dirs.contains(d)) {
            let oid = entry[..tab].split(|&b| b == b' ').nth(2);
            if oid != oids.get(path).map(Vec::as_slice) {
                return Ok(false);
            }
        }
    }
    for dir in dirs {
        let rel = attributes_in(dir);
        let on_disk = observe(trace, &root.join(OsStr::from_bytes(&rel)));
        if on_disk.as_ref() != blobs.get(&rel) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn is_bare(root: &Path) -> bool {
    !root.join(".git").exists() && root.join("HEAD").is_file()
}

/// Reads `count` batch frames, passing each blob's size and bounded reader to
/// `visit`. Returns `false` on a missing object or an incomplete frame.
fn read_blobs(
    out: &mut impl BufRead,
    count: usize,
    mut visit: impl FnMut(u64, &mut dyn BufRead) -> io::Result<()>,
) -> io::Result<bool> {
    let mut header = Vec::new();
    for _ in 0..count {
        header.clear();
        out.read_until(b'\n', &mut header)?;
        let Some(size) = header
            .strip_suffix(b"\n")
            .and_then(|h| h.rsplit(|&b| b == b' ').next())
            .and_then(|s| str::from_utf8(s).ok()?.parse::<u64>().ok())
        else {
            return Ok(false);
        };
        let mut body = out.by_ref().take(size);
        visit(size, &mut body)?;
        if body.limit() != 0 || out.by_ref().bytes().next().transpose()? != Some(b'\n') {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A linked work tree has a `.git` file that names its git directory.
fn git_dir(root: &Path) -> Option<PathBuf> {
    let dot = root.join(".git");
    if dot.is_dir() {
        return Some(dot);
    }
    let text = fs::read_to_string(&dot).ok()?;
    let name = text.strip_prefix("gitdir: ")?;
    // what setup.c:read_gitfile_gently cuts off
    Some(root.join(name.trim_end_matches(['\n', '\r'])))
}

/// Whether the Git directory of the submodule at `sub` is below that of the
/// repository at `root`. `git submodule` puts it there, and git writes no
/// entry of a tree there.
pub(crate) fn is_absorbed(trace: &Trace, root: &Path, sub: &Path) -> bool {
    observe(trace, &sub.join(".git"));
    let real = |d: Option<PathBuf>| canonicalize(&d?).ok();
    match (real(git_dir(sub)), real(common_dir(root))) {
        (Some(sub), Some(own)) => sub.starts_with(own),
        _ => false,
    }
}

/// The tag, the mode, the stage and the path of each entry in the answer to
/// `Query::GitLsFiles`.
fn listed(ls: &[u8]) -> impl Iterator<Item = [&[u8]; 4]> {
    ls.split(|&b| b == 0).filter_map(|entry| {
        let tab = entry.iter().position(|&b| b == b'\t')?;
        let mut fields = entry[..tab].split(|&b| b == b' ');
        let [tag, mode, _, stage] = [(); 4].map(|()| fields.next().unwrap_or(b""));
        Some([tag, mode, stage, &entry[tab + 1..]])
    })
}

/// The gitlinks in the answer to `Query::GitLsFiles`.
pub(crate) fn gitlinks(root: &Path, ls: &[u8]) -> Vec<PathBuf> {
    listed(ls)
        .filter(|[_, mode, stage, _]| *mode == b"160000" && *stage == b"0")
        .map(|[.., path]| root.join(OsStr::from_bytes(path)))
        .collect()
}

/// The answer to `Query::GitStatus`: what git prints, or nothing when libgit2
/// calls each file in it unmodified. git compares whole seconds, so it reads a
/// file of the second in which the index was written, and the content of a
/// file with a filter driver is never its blob: a new checkout would be dirty.
/// This is what the trace holds, so a cached dirty tree ends with a checkout.
/// `links` are all gitlinks of the index.
pub(crate) fn status(root: &Path, args: &[&str], links: &[PathBuf]) -> io::Result<(i32, Vec<u8>)> {
    // git opens the repository of each, also with `--ignore-submodules=all`,
    // and fails when it cannot parse the config there
    let links: Vec<&PathBuf> = (links.iter())
        .filter(|l| fs::symlink_metadata(l.join(".git")).is_ok())
        .collect();
    let on = |mut c: Command, magic: &str| {
        c.arg("--");
        for path in &links {
            let mut spec = OsString::from(format!(":({magic}top,literal)"));
            spec.push(path.strip_prefix(root).unwrap_or(path));
            c.arg(spec);
        }
        // each changes what the magic means
        c.env_remove("GIT_LITERAL_PATHSPECS");
        c.env_remove("GIT_ICASE_PATHSPECS");
        git::output(&mut c)
    };
    let mut c = git::status(root)?;
    c.args(args);
    let (code, mut out) = on(c, "exclude,")?;
    if code == 0 && !links.is_empty() {
        // HEAD can have files where the index has the gitlink
        let mut c = git::plumbing(root);
        c.args(["diff", "--cached", "--name-status", "-z", "--no-renames"]);
        c.arg("--ignore-submodules=all");
        let (code, staged) = on(c, "")?;
        if code != 0 {
            return Ok((code, staged));
        }
        let staged: Vec<&[u8]> = staged.split(|&b| b == 0).collect();
        for [change, path] in staged.as_chunks::<2>().0 {
            out.extend([change, &b"  "[..], path, &b"\0"[..]].concat());
        }
    }
    let entries = out.split(|&b| b == 0).filter(|e| !e.is_empty());
    let modified: Option<Vec<&[u8]>> = entries.map(|e| e.strip_prefix(b" M ")).collect();
    if modified.is_some_and(|m| !m.is_empty() && same_stat(root, &m).unwrap_or(false)) {
        out.clear();
    }
    Ok((code, out))
}

/// Whether each of `paths` is the file that the index saw, to the nanosecond.
/// libgit2 (diff_generate.c:maybe_modified) then calls it unmodified.
fn same_stat(root: &Path, paths: &[&[u8]]) -> Result<bool, String> {
    let index = git_dir(root).map(|d| d.join("index"));
    let Some(written) = index.and_then(|i| Some(mtime_ns(&fs::metadata(i).ok()?))) else {
        return Ok(false);
    };
    let mut seen = HashMap::new();
    for path in paths {
        let file = root.join(OsStr::from_bytes(path));
        let Ok(m) = fs::symlink_metadata(&file) else {
            return Ok(false);
        };
        let mtime = mtime_ns(&m);
        if mtime >= written || mtime / 1_000_000_000 != written / 1_000_000_000 {
            return Ok(false);
        }
        let (_, ino) = file_id(&file, &m);
        let mode = if is_executable(&m) {
            "100755"
        } else {
            "100644"
        };
        let stat = [
            ctime_ns(&file, &m),
            mtime,
            ino as u32 as i64,
            m.len() as u32 as i64,
        ];
        seen.insert(*path, (mode, stat));
    }
    // `core.worktree` can name another tree, which `git status` then compares
    let top = output(root, &["rev-parse", "--show-toplevel"])?;
    let top = Path::new(OsStr::from_bytes(printed_path(&top)));
    if !canonicalize(root).is_ok_and(|r| r == top) {
        return Ok(false);
    }
    // git sets `core.fileMode` to false where every file looks executable
    let settings = r"^core\.(trustctime|filemode)$";
    let (_, set) = run(root, &["config", "--type=bool", "--get-regexp", settings])?;
    let set = String::from_utf8_lossy(&set);
    let off = |key: &str| {
        let last = set.lines().rfind(|l| l.starts_with(key));
        last.is_some_and(|l| l.ends_with(" false"))
    };
    let (any_ctime, any_mode) = (off("core.trustctime"), off("core.filemode"));
    let same = |entry: &[u8], index: [i64; 4], mode: &str, stat: [i64; 4]| {
        entry.starts_with(if any_mode { b"100" } else { mode.as_bytes() })
            && index[1..] == stat[1..]
            && (any_ctime || index[0] == stat[0])
    };
    let ls = output(root, &["ls-files", "-z", "--cached", "--stage", "--debug"])?;
    let mut rest = &ls[..];
    while let Some(nul) = rest.iter().position(|&b| b == 0) {
        let entry = &rest[..nul];
        rest = &rest[nul + 1..];
        let end = rest.iter().enumerate().filter(|(_, b)| **b == b'\n').nth(4);
        let Some((end, _)) = end else {
            return Ok(false);
        };
        let debug = &rest[..end];
        rest = &rest[end + 1..];
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            return Ok(false);
        };
        if let Some((mode, stat)) = seen.remove(&entry[tab + 1..])
            && !index_stat(debug).is_some_and(|index| same(entry, index, mode, stat))
        {
            return Ok(false);
        }
    }
    Ok(seen.is_empty())
}

/// The ctime and the mtime in nanoseconds, the inode and the size, from the
/// lines that `ls-files --debug` prints for an entry.
fn index_stat(debug: &[u8]) -> Option<[i64; 4]> {
    let number = |d: &[u8]| str::from_utf8(d).ok()?.parse::<i64>().ok();
    let n: Vec<i64> = debug
        .split(|b| !b.is_ascii_digit())
        .filter_map(number)
        .collect();
    let [cs, cn, ms, mn, _dev, ino, _uid, _gid, size, ..] = n[..] else {
        return None;
    };
    Some([cs * 1_000_000_000 + cn, ms * 1_000_000_000 + mn, ino, size])
}

/// The directory a linked work tree shares with its main one, which holds
/// `shallow`; its `commondir` file names it.
fn common_dir(root: &Path) -> Option<PathBuf> {
    let dir = git_dir(root)?;
    match fs::read_to_string(dir.join("commondir")) {
        // what setup.c:get_common_dir_noenv cuts off
        Ok(text) => Some(dir.join(text.trim_end_matches(['\n', '\r']))),
        Err(_) => Some(dir),
    }
}

/// Matches Linux's default pipe capacity (`F_GETPIPE_SZ`), so each `fill_buf`
/// drains a full pipe without splitting blobs across an 8 KiB buffer.
const PIPE_BUF: usize = 64 * 1024;

/// Per-worker writer that coalesces blobs smaller than [`spool::CHUNK`] into
/// one `pwrite` and streams larger blobs straight from the pipe buffer.
struct SpoolWriter<'a> {
    spool: &'a File,
    cursor: &'a AtomicU64,
    buf: Vec<u8>,
    pending: Vec<(usize, u64)>,
    spans: Vec<(u64, u64)>,
}

impl SpoolWriter<'_> {
    // Reserve a disjoint byte range so workers pwrite without locking.
    fn reserve(&self, size: u64) -> io::Result<u64> {
        self.cursor
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                cur.checked_add(size)
            })
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "spool offset overflow"))
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let base = self.reserve(self.buf.len() as u64)?;
        write_all_at(self.spool, &self.buf, base)?;
        for (idx, rel) in self.pending.drain(..) {
            self.spans[idx].0 = base + rel;
        }
        self.buf.clear();
        Ok(())
    }

    fn push(&mut self, size: u64, body: &mut dyn BufRead) -> io::Result<()> {
        if size == 0 {
            self.spans.push((0, 0));
            return Ok(());
        }
        if size < spool::CHUNK as u64 {
            if self.buf.len() + size as usize > spool::CHUNK {
                self.flush()?;
            }
            let idx = self.spans.len();
            let rel = self.buf.len() as u64;
            loop {
                let avail = body.fill_buf()?;
                if avail.is_empty() {
                    break;
                }
                let n = avail.len();
                self.buf.extend_from_slice(avail);
                body.consume(n);
            }
            self.spans.push((0, size));
            self.pending.push((idx, rel));
            return Ok(());
        }
        let offset = self.reserve(size)?;
        let mut at = offset;
        loop {
            let avail = body.fill_buf()?;
            if avail.is_empty() {
                break;
            }
            let n = avail.len();
            write_all_at(self.spool, avail, at)?;
            body.consume(n);
            at += n as u64;
        }
        self.spans.push((offset, size));
        Ok(())
    }
}

/// Streams each blob in `oids` into `spool` using several `git cat-file
/// --batch` processes at once, returning each blob's `(offset, size)` in
/// `oids` order.
fn cat_blobs(root: &Path, oids: &[&[u8]], spool: &File) -> Result<Option<Vec<(u64, u64)>>, String> {
    let jobs = thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let jobs = jobs.min(oids.len() / 256).max(1);
    let per = oids.len().div_ceil(jobs).max(1);
    let cursor = AtomicU64::new(0);
    let read = |chunk: &[&[u8]]| -> Result<Option<Vec<(u64, u64)>>, String> {
        let mut stdin = Vec::new();
        for oid in chunk {
            stdin.extend_from_slice(oid);
            stdin.push(b'\n');
        }
        let (status, spans) = piped(root, &["cat-file", "--batch"], stdin, |pipe| {
            let mut out = BufReader::with_capacity(PIPE_BUF, pipe);
            let mut w = SpoolWriter {
                spool,
                cursor: &cursor,
                buf: Vec::with_capacity(spool::CHUNK),
                pending: Vec::new(),
                spans: Vec::with_capacity(chunk.len()),
            };
            if !read_blobs(&mut out, chunk.len(), |size, body| w.push(size, body))? {
                return Ok(None);
            }
            w.flush()?;
            Ok(Some(w.spans))
        })?;
        Ok(if status == 0 { spans } else { None })
    };
    let parts: Vec<_> = thread::scope(|s| {
        let handles: Vec<_> = oids.chunks(per).map(|c| s.spawn(move || read(c))).collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("cat-file reader"))
            .collect()
    });
    let mut all = Vec::with_capacity(oids.len());
    for part in parts {
        match part? {
            Some(p) => all.extend(p),
            None => return Ok(None),
        }
    }
    Ok(Some(all))
}

/// A submodule at a revision (git-utils.cc:GitRepoImpl::getSubmodules).
pub struct Submodule {
    pub path: Vec<u8>,
    pub url: String,
    pub branch: String,
    pub rev: String,
}

/// The submodules `.gitmodules` at `rev` names that are gitlinks there.
pub fn submodules_at(root: &Path, rev: &str) -> Result<Vec<Submodule>, String> {
    let blob = format!("{rev}:.gitmodules");
    if run(root, &["rev-parse", "-q", "--verify", &blob])?.0 != 0 {
        return Ok(Vec::new());
    }
    let args = [
        "config",
        "-z",
        // git follows an `include.path` of a blob, but not one of a file
        "--no-includes",
        "--blob",
        &blob,
        "--get-regexp",
        r"^submodule\..*\.(path|url|branch)$",
    ];
    let (_, out) = run(root, &args)?;
    let mut entries: HashMap<Vec<u8>, String> = HashMap::new();
    for entry in out.split(|&b| b == 0) {
        let Some(nl) = entry.iter().position(|&b| b == b'\n') else {
            continue;
        };
        if let Some(key) = entry[..nl].strip_prefix(b"submodule.") {
            let value = String::from_utf8_lossy(&entry[nl + 1..]).into_owned();
            entries.insert(key.to_vec(), value);
        }
    }
    let paths: Vec<(&[u8], &String)> = entries
        .iter()
        .filter_map(|(k, v)| Some((k.strip_suffix(b".path")?, v)))
        .collect();
    let mut args = vec!["ls-tree", "-z", rev, "--"];
    args.extend(paths.iter().map(|(_, p)| p.as_str()));
    let ls = output(root, &args)?;
    let gitlinks: HashMap<&[u8], &[u8]> = ls
        .split(|&b| b == 0)
        .filter_map(|e| {
            let tab = e.iter().position(|&b| b == b'\t')?;
            let mut fields = e[..tab].split(|&b| b == b' ');
            let (mode, _, oid) = (fields.next()?, fields.next()?, fields.next()?);
            (mode == b"160000").then_some((&e[tab + 1..], oid))
        })
        .collect();
    let field = |name: &[u8], f: &[u8]| {
        entries
            .get(&[name, f].concat())
            .cloned()
            .unwrap_or_default()
    };
    let mut found: Vec<Submodule> = paths
        .iter()
        .filter_map(|(name, path)| {
            Some(Submodule {
                rev: String::from_utf8_lossy(gitlinks.get(path.as_bytes())?).into_owned(),
                path: path.as_bytes().to_vec(),
                url: field(name, b".url"),
                branch: field(name, b".branch"),
            })
        })
        .collect();
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// libgit2's git_submodule_resolve_url: a URL starting with `./` or `../` is
/// relative to `base`, the URL of the superproject's `origin`.
pub fn resolve_submodule_url(base: &str, url: &str) -> String {
    if !url.starts_with("./") && !url.starts_with("../") {
        return url.to_string();
    }
    let mut base = base.trim_end_matches('/').to_string();
    let mut rest = url;
    loop {
        if let Some(r) = rest.strip_prefix("./") {
            rest = r;
        } else if let Some(r) = rest.strip_prefix("../") {
            rest = r;
            match base.rfind(['/', ':']) {
                Some(i) if base.as_bytes()[i] == b':' => base.truncate(i + 1),
                Some(i) => base.truncate(i),
                None => base.clear(),
            }
        } else {
            break;
        }
    }
    let sep = if base.ends_with(':') { "" } else { "/" };
    format!("{base}{sep}{rest}")
}

/// The tree of `rev`, as git.cc:getAccessorFromCommit reads a local
/// repository: every blob as it is stored, a submodule as an empty
/// directory, and with `export`, no entry that `export-ignore` drops.
fn tree_at(trace: &Trace, root: &Path, rev: &str, export: bool) -> Result<Option<Commit>, String> {
    let commit = format!("{rev}^{{commit}}");
    if run(root, &["cat-file", "-e", &commit])?.0 != 0 {
        return Ok(None);
    }
    let unreadable = || {
        format!(
            "iets: cannot read every object of revision {rev} in '{}'. \
             If this is a partial clone, `git fetch --refetch --no-filter` gets them",
            root.display()
        )
    };
    let last_modified = of_rev(root, &["log", "-1", "--format=%ct", rev])?;
    let (status, ls) = run(root, &["ls-tree", "-r", "-z", "--full-tree", rev])?;
    if status != 0 {
        return Err(unreadable());
    }
    let mut listed = Vec::new();
    for entry in ls.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            return Ok(None);
        };
        let mut fields = entry[..tab].split(|&b| b == b' ');
        let (Some(mode), Some(_), Some(oid)) = (fields.next(), fields.next(), fields.next()) else {
            return Ok(None);
        };
        listed.push((entry[tab + 1..].to_vec(), mode.to_vec(), oid.to_vec()));
    }
    let mut wanted = Vec::new();
    let mut by_oid: HashMap<&[u8], usize> = HashMap::new();
    let mut indices = Vec::with_capacity(listed.len());
    for (_, mode, oid) in &listed {
        if mode == b"160000" {
            indices.push(None);
            continue;
        }
        let idx = *by_oid.entry(oid.as_slice()).or_insert_with(|| {
            let i = wanted.len();
            wanted.push(oid.as_slice());
            i
        });
        indices.push(Some(idx));
    }
    let spool = spool::scratch().map_err(|e| e.to_string())?;
    let spans = cat_blobs(root, &wanted, &spool)?.ok_or_else(unreadable)?;
    let mut entries = Vec::with_capacity(listed.len());
    let mut oids = HashMap::new();
    let mut blobs = HashMap::new();
    for ((path, mode, oid), idx) in listed.into_iter().zip(indices) {
        let Some(idx) = idx else {
            entries.push((path, Entry::Empty));
            continue;
        };
        let (offset, size) = spans[idx];
        if export && path.ends_with(b".gitattributes") {
            oids.insert(path.clone(), oid);
            blobs.insert(path.clone(), read_spool(&spool, offset, size)?);
        }
        let e = match &mode[..] {
            b"100644" | b"100755" => Entry::File {
                offset,
                size,
                exec: mode == b"100755",
            },
            b"120000" => Entry::Symlink(read_spool(&spool, offset, size)?),
            _ => return Ok(None),
        };
        entries.push((path, e));
    }
    // a bare repository has no working tree or index with more attributes
    if export {
        let dirs: HashSet<Vec<u8>> = entries
            .iter()
            .flat_map(|(p, _)| parents(p))
            .map(<[u8]>::to_vec)
            .collect();
        if !is_bare(root) && !same_attributes(trace, root, &dirs, &oids, &blobs)? {
            return Ok(None);
        }
        let asked = entries.iter().map(|(p, _)| p);
        let asked = asked.chain(dirs.iter().filter(|d| !d.is_empty()));
        let Some(dropped) = attribute_paths(
            trace,
            root,
            &format!("--source={rev}"),
            ("export-ignore", b"set"),
            asked,
        )?
        else {
            return Ok(None);
        };
        let kept = |p: &[u8]| !dropped.contains(p) && !parents(p).any(|d| dropped.contains(d));
        entries.retain(|(p, _)| kept(p));
        // an export keeps a directory whose entries it all drops
        for d in dirs.into_iter().filter(|d| !d.is_empty() && kept(d)) {
            entries.push((d, Entry::Empty));
        }
    }
    Ok(Some(Commit {
        rev: rev.to_string(),
        last_modified,
        entries,
        spool,
    }))
}

/// The answer to `Query::GitHead`, the commit that it names, if any, and the
/// date of the commit.
type Head = ((i32, Vec<u8>), Option<String>, u64);

fn head(root: &Path) -> Result<Head, String> {
    let answer = run_query(root, Query::GitHead).map_err(no_git)?;
    if answer.0 != 0 {
        return Ok((answer, None, 0));
    }
    let head = String::from_utf8_lossy(&answer.1).trim().to_string();
    let date = of_rev(root, &["log", "-1", "--format=%ct", &head])?;
    Ok((answer, Some(head), date))
}

impl Scm for Git {
    fn name(&self) -> &'static str {
        "git"
    }

    fn title(&self) -> &'static str {
        "Git"
    }

    fn root_marker(&self, dir: &Path) -> PathBuf {
        dir.join(".git")
    }

    /// git-utils.cc:getWorkdirInfo: index entries minus deleted ones; dirty
    /// when any tracked file differs from HEAD or the index.
    fn snapshot(&self, trace: &Trace, root: &Path) -> Result<Snapshot, String> {
        // `-v` tags an entry that git checks against the working tree no more
        // (`S` for skip-worktree, lower case for assume-unchanged): `git
        // status` never reports such an entry, while libgit2's status, which
        // getWorkdirInfo reads, still calls it deleted when it is not on disk
        let ls = query(trace, root, Query::GitLsFiles)?;
        let mut files: HashSet<PathBuf> = HashSet::new();
        let mut gitlinks = Vec::new();
        let mut dirty = false;
        for [tag, mode, stage, path] in listed(&ls) {
            let file = root.join(OsStr::from_bytes(path));
            if mode == b"160000" {
                if stage == b"0" {
                    gitlinks.push(file);
                }
                continue;
            }
            if tag != b"H" && trace.stat_now(file.as_os_str().as_bytes(), false) == Kind::Missing {
                dirty = true;
                continue;
            }
            files.insert(file);
        }
        let asked = match gitlinks.is_empty() {
            true => Query::GitStatus,
            false => Query::GitStatusAlone,
        };
        let args = &asked.argv()[1..];
        let (status, head) = thread::scope(|s| {
            let status = s.spawn(|| status(root, args, &gitlinks));
            let head = head(root);
            (status.join().expect("git status"), head)
        });
        let (status, (rev_parse, head, last_modified)) = (status.map_err(no_git)?, head?);
        trace.answer(root, asked, &status);
        trace.answer(root, Query::GitHead, &rev_parse);
        let status = succeeded(root, args, status)?;
        for entry in status.split(|&b| b == 0).filter(|e| e.len() > 3) {
            dirty = true;
            if entry[0] == b'D' || entry[1] == b'D' {
                files.remove(&root.join(OsStr::from_bytes(&entry[3..])));
            }
        }
        let shallow = common_dir(root).is_some_and(|d| {
            let shallow = d.join("shallow");
            trace.stat_now(shallow.as_os_str().as_bytes(), true) != Kind::Missing
        });
        Ok(Snapshot {
            files,
            dirty,
            // git.cc gives a clean tree without a commit the null revision
            rev: head.or_else(|| (!dirty).then(|| NULL_REV.to_string())),
            last_modified,
            countable: !shallow,
            gitlinks,
        })
    }

    fn submodules(&self, trace: &Trace, root: &Path) -> Result<HashSet<PathBuf>, String> {
        if observe(trace, &root.join(".gitmodules")).is_none() {
            return Ok(HashSet::new());
        }
        let args = [
            "config",
            "-z",
            "-f",
            ".gitmodules",
            "--get-regexp",
            r"^submodule\..*\.(path|url)$",
        ];
        // Not traced. `.gitmodules` itself was observed above.
        let (_, out) = run(root, &args)?;
        let mut paths = HashMap::new();
        let mut urls = HashSet::new();
        for entry in out.split(|&b| b == 0) {
            let Some(nl) = entry.iter().position(|&b| b == b'\n') else {
                continue;
            };
            let (key, value) = (&entry[..nl], &entry[nl + 1..]);
            let Some(key) = key.strip_prefix(b"submodule.") else {
                continue;
            };
            if let Some(name) = key.strip_suffix(b".path") {
                paths.insert(name, root.join(OsStr::from_bytes(value)));
            } else if let Some(name) = key.strip_suffix(b".url")
                && !value.is_empty()
            {
                urls.insert(name);
            }
        }
        Ok(paths
            .into_iter()
            .filter(|(name, _)| urls.contains(name))
            .map(|(_, path)| path)
            .collect())
    }

    fn export_ignored(
        &self,
        trace: &Trace,
        root: &Path,
        paths: &HashSet<PathBuf>,
    ) -> Result<HashSet<PathBuf>, String> {
        export_ignored(trace, root, paths)
    }

    /// git-utils.cc:resolveRef, which is `git_revparse_single`: git's own
    /// lookup of a name, peeled to the commit. The refs are observed whole.
    fn resolve(&self, trace: &Trace, root: &Path, name: &str) -> Result<Option<String>, String> {
        ask(trace, root, Query::GitRefs)?;
        let commit = format!("{name}^{{commit}}");
        let args = ["rev-parse", "--verify", "-q", "--end-of-options", &commit];
        let (status, out) = run(root, &args)?;
        let rev = String::from_utf8_lossy(&out).trim().to_string();
        Ok((status == 0 && !rev.is_empty()).then_some(rev))
    }

    fn tree_at(
        &self,
        trace: &Trace,
        root: &Path,
        rev: &str,
        export: bool,
    ) -> Result<Option<Commit>, String> {
        tree_at(trace, root, rev, export)
    }

    fn rev_count(&self, root: &Path, rev: &str) -> Result<u64, String> {
        // git.cc gives the null revision the count 0
        if rev == NULL_REV {
            return Ok(0);
        }
        let shallow = match is_bare(root) {
            true => Some(root.join("shallow")),
            false => common_dir(root).map(|d| d.join("shallow")),
        };
        if !shallow.is_some_and(|s| s.exists()) {
            return of_rev(root, &["rev-list", "--count", rev]);
        }
        if !clone::is_cached(root) {
            return Err(format!(
                "'{}' is a shallow Git repository, so 'revCount' is not available",
                root.display()
            ));
        }
        clone::rev_count(root, rev)
    }

    fn untracked(&self, root: &Path, rel: &OsStr) -> Option<String> {
        let tracked = git::plumbing(root)
            .args(["ls-files", "--error-unmatch", "--"])
            .arg(rel)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        (!tracked.success()).then(|| {
            format!(
                "git -C \"{}\" add \"{}\"",
                root.display(),
                rel.to_string_lossy()
            )
        })
    }

    fn tree_of<'a>(&self, obs: &'a Obs) -> Option<&'a [u8]> {
        match obs {
            Obs::Cmd { dir, query, .. } if query.scm() == self.name() => Some(dir),
            _ => None,
        }
    }

    /// `git ls-files`, `git status` and the `HEAD` queries all change with
    /// the index: a commit, a checkout and `git add` rewrite it.
    fn watch(&self, root: &Path) -> Option<PathBuf> {
        Some(git_dir(root)?.join("index"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flake::parse_flake_ref;
    use crate::source::SourceRef;
    use crate::store::nar::tests::{Tree, tree};
    use crate::sys::internal_string;
    use crate::trace::watch::watched;
    use rstest::rstest;
    use std::process::Command;

    #[cfg(unix)]
    use crate::git::tests::{add_config, commit, program, run as git, sign_head};
    #[cfg(unix)]
    use crate::trace::validate::validate;
    #[cfg(unix)]
    use std::{
        fs::Permissions,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn batch_frames_keep_binary_bytes_and_reject_incomplete_blobs() {
        let collect = |mut input: &[u8], count: usize| {
            let mut blobs = Vec::new();
            let ok = read_blobs(&mut input, count, |_, body| {
                let mut bytes = Vec::new();
                body.read_to_end(&mut bytes)?;
                blobs.push(bytes);
                Ok(())
            })
            .unwrap();
            ok.then_some(blobs)
        };
        assert_eq!(
            collect(b"aa blob 3\n\0\nX\nbb blob 0\n\n", 2),
            Some(vec![b"\0\nX".to_vec(), vec![]])
        );
        for broken in [
            &b"aa missing\n"[..],
            b"aa blob 3\nXY",
            b"aa blob 3\nXYZ",
            b"aa blob 3\nXYZ!",
            b"aa blob 0",
        ] {
            assert_eq!(collect(broken, 1), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn tree_at_spools_large_blobs_and_deduplicates_oids() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let big: Vec<u8> = (0..(spool::CHUNK * 2 + 37))
            .map(|i| (i % 251) as u8)
            .collect();
        // Two blobs under spool::CHUNK whose sum exceeds it force a batch flush.
        let mid1 = vec![b'a'; spool::CHUNK * 3 / 4];
        let mid2 = vec![b'b'; spool::CHUNK * 3 / 4];
        commit(root, &[("empty", "")]);
        fs::write(root.join("big1"), &big).unwrap();
        fs::write(root.join("big2"), &big).unwrap();
        fs::write(root.join("mid1"), &mid1).unwrap();
        fs::write(root.join("mid2"), &mid2).unwrap();
        fs::set_permissions(root.join("big2"), Permissions::from_mode(0o755)).unwrap();
        symlink("big1", root.join("link")).unwrap();
        git(root, &["add", "big1", "big2", "mid1", "mid2", "link"]);
        git(root, &["commit", "-qm", "blobs"]);
        let rev = git(root, &["rev-parse", "HEAD"]);
        let c = tree_at(&Trace::default(), root, &rev, false)
            .unwrap()
            .unwrap();
        let by_path: HashMap<&[u8], &Entry> =
            c.entries.iter().map(|(p, e)| (p.as_slice(), e)).collect();
        let file = |name: &[u8]| match by_path.get(name) {
            Some(Entry::File { offset, size, exec }) => (*offset, *size, *exec),
            _ => panic!("expected file {}", String::from_utf8_lossy(name)),
        };
        let (o1, s1, e1) = file(b"big1");
        let (o2, s2, e2) = file(b"big2");
        assert_eq!((o1, s1, e1, e2), (o2, s2, false, true));
        assert_eq!(read_spool(&c.spool, o1, s1).unwrap(), big);
        let (om1, sm1, _) = file(b"mid1");
        let (om2, sm2, _) = file(b"mid2");
        assert_eq!(read_spool(&c.spool, om1, sm1).unwrap(), mid1);
        assert_eq!(read_spool(&c.spool, om2, sm2).unwrap(), mid2);
        assert_eq!(file(b"empty").1, 0);
        assert!(matches!(by_path.get(&b"link"[..]), Some(Entry::Symlink(t)) if t == b"big1"));
        assert_eq!(
            c.spool.metadata().unwrap().len(),
            (big.len() + mid1.len() + mid2.len() + 4) as u64
        );
    }

    #[cfg(unix)]
    #[rstest]
    #[case::fsmonitor("[core]\nfsmonitor = @P@")]
    #[case::clean("[filter \"x\"]\nclean = @P@")]
    #[case::process("[filter \"x\"]\nprocess = @P@\nrequired = true")]
    #[case::equals_in_the_name("[filter \"y=z\"]\nclean = @P@")]
    #[case::include("[include]\npath = more")]
    #[case::work_tree_config("[extensions]\nworktreeConfig = true")]
    #[case::diff("[diff]\nexternal = @P@")]
    #[case::textconv("[diff \"x\"]\ntextconv = @P@")]
    #[case::signature("[log]\nshowSignature = true\n[gpg]\nprogram = @P@")]
    #[case::openpgp("[log]\nshowSignature = true\n[gpg \"openpgp\"]\nprogram = @P@")]
    #[case::lazy_fetch(
        "[core]\nrepositoryFormatVersion = 1\nsshCommand = @P@\n\
         [extensions]\npartialClone = o\n[remote \"o\"]\nurl = ssh://h.invalid/x\npromisor = true"
    )]
    fn reading_a_repository_runs_no_program_that_it_names(#[case] config: &str) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        fs::create_dir(&root).unwrap();
        commit(
            &root,
            &[
                (".gitattributes", "a filter=x diff=x\nb filter=y=z\n"),
                ("a", "a"),
                ("b", "b"),
            ],
        );
        sign_head(&root, "PGP SIGNATURE");
        let marker = d.path().join("ran");
        let evil = d.path().join("evil");
        program(&evil);
        let named = |text: &str| text.replace("@P@", evil.to_str().unwrap());
        add_config(&root, &named(config));
        for other in ["more", "config.worktree"] {
            let text = named("[filter \"x\"]\nclean = @P@");
            fs::write(root.join(".git").join(other), text).unwrap();
        }
        fs::write(root.join("a"), "A").unwrap();
        fs::write(root.join("b"), "B").unwrap();

        let trace = Trace::default();
        let files = Git.snapshot(&trace, &root).unwrap().files;
        Git.submodules(&trace, &root).unwrap();
        Git.export_ignored(&trace, &root, &files).unwrap();
        let head = Git.resolve(&trace, &root, "HEAD").unwrap().unwrap();
        assert!(Git.tree_at(&trace, &root, &head, true).unwrap().is_some());
        assert_eq!(Git.rev_count(&root, &head), Ok(1));
        assert_eq!(Git.untracked(&root, OsStr::new("a")), None);
        let missing = "0123456789012345678901234567890123456789";
        let absent = Git.tree_at(&trace, &root, missing, false).unwrap();
        assert!(absent.is_none());
        assert!(!marker.exists(), "the program ran");

        for args in [
            &["status"][..],
            &["diff"],
            &["log", "-1"],
            &["cat-file", "-e", missing],
        ] {
            let plain = Command::new("git").arg("-C").arg(&root).args(args).output();
            plain.unwrap();
        }
        assert!(marker.exists(), "the setting has no effect on a plain git");
    }

    /// A repository where the content of `a` is not its blob, because of the
    /// driver.
    #[cfg(unix)]
    fn with_driver(root: &Path) {
        let attributes = "a filter=up\nz filter=slow\n";
        commit(
            root,
            &[(".gitattributes", attributes), ("a", "A\n"), ("z", "z\n")],
        );
        for (key, value) in [
            ("filter.up.clean", "tr a-z A-Z"),
            ("filter.up.smudge", "tr A-Z a-z"),
            ("filter.up.required", "true"),
            // the index is then younger than `a`
            ("filter.slow.smudge", "sleep 0.1; cat"),
        ] {
            git(root, &["config", key, value]);
        }
        checkout(root);
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "a\n");
    }

    #[cfg(unix)]
    fn checkout(root: &Path) {
        fs::remove_file(root.join("a")).unwrap();
        fs::remove_file(root.join("z")).unwrap();
        git(root, &["checkout", "-q", "--", "a", "z"]);
    }

    /// libgit2 goes by the stat of the index, so a new checkout is clean and
    /// a `touch` is not.
    #[cfg(unix)]
    #[rstest]
    #[case::plain("repo")]
    #[case::a_space_at_the_end("repo ")]
    fn a_new_checkout_with_a_filter_driver_is_clean(#[case] name: &str) {
        let d = tempfile::tempdir().unwrap();
        let root = &d.path().join(name);
        fs::create_dir(root).unwrap();
        with_driver(root);
        let look = || {
            let trace = Trace::enabled();
            let dirty = Git.snapshot(&trace, root).unwrap().dirty;
            assert!(trace.is_cacheable());
            (dirty, trace.take())
        };
        let (dirty, mut clean) = look();
        assert!(!dirty, "a new checkout");
        assert!(validate(&mut clean, 1).is_ok());

        fs::write(root.join("a"), "a\n").unwrap();
        assert!(validate(&mut clean, 1).is_err(), "it was written again");
        let (dirty, mut written) = look();
        assert!(dirty, "the same content, written again");
        assert!(validate(&mut written, 1).is_ok());

        checkout(root);
        assert!(validate(&mut written, 1).is_err(), "it is clean again");
        assert!(!look().0, "a second checkout");
    }

    /// What the config takes out of the stat does not count for libgit2.
    #[cfg(unix)]
    #[rstest]
    #[case(&[], 0o600, true)]
    #[case(&["core.trustctime"], 0o600, false)]
    #[case(&["core.trustctime"], 0o700, true)]
    #[case(&["core.trustctime", "core.fileMode"], 0o700, false)]
    fn a_stat_counts_as_far_as_git_trusts_it(
        #[case] off: &[&str],
        #[case] mode: u32,
        #[case] dirty: bool,
    ) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        with_driver(root);
        for key in off {
            git(root, &["config", key, "false"]);
        }
        fs::set_permissions(root.join("a"), Permissions::from_mode(mode)).unwrap();
        let seen = Git.snapshot(&Trace::default(), root).unwrap().dirty;
        assert_eq!(seen, dirty);
    }

    /// Without its objects, git cannot give a revision that it knows.
    #[cfg(unix)]
    #[rstest]
    #[case::blob("HEAD:a")]
    #[case::tree("HEAD^{tree}")]
    fn a_missing_object_is_not_a_missing_revision(#[case] object: &str) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let rev = commit(root, &[("a", "a")]);
        let id = git(root, &["rev-parse", object]);
        let file = format!(".git/objects/{}/{}", &id[..2], &id[2..]);
        fs::remove_file(root.join(file)).unwrap();
        let e = tree_at(&Trace::default(), root, &rev, false).err().unwrap();
        assert!(
            e.contains(&format!("every object of revision {rev}")),
            "{e}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_commit_keeps_its_own_tree() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let one = commit(root, &[("a", "one")]);
        fs::write(root.join("b"), "two").unwrap();
        git(root, &["add", "b"]);
        git(root, &["commit", "-qm", "two"]);
        let two = git(root, &["rev-parse", "HEAD"]);
        git(root, &["replace", &two, &one]);
        let commit = tree_at(&Trace::default(), root, &two, false)
            .unwrap()
            .unwrap();
        assert_eq!(commit.entries.len(), 2);
        assert!(!Git.snapshot(&Trace::default(), root).unwrap().dirty);
    }

    /// git cuts off the line end, and no space before it.
    #[cfg(unix)]
    #[test]
    fn a_path_can_end_with_a_space() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        commit(root, &[("a", "a")]);
        git(root, &["config", "core.attributesFile", "/attributes "]);
        let attributes = attr_files(&Trace::default(), root).unwrap();
        assert_eq!(attributes, "core.attributesFile=/attributes ");
        fs::write(root.join(".git/commondir"), "/common \r\n").unwrap();
        assert_eq!(common_dir(root).unwrap(), Path::new("/common "));
    }

    #[test]
    fn a_linked_work_tree_of_a_shallow_clone_is_shallow() {
        let d = tempfile::tempdir().unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status();
            assert!(ok.unwrap().success(), "git {args:?}");
        };
        let (src, clone, wt) = (
            d.path().join("src"),
            d.path().join("clone"),
            d.path().join("wt"),
        );
        fs::create_dir(&src).unwrap();
        git(&src, &["init", "-q"]);
        for n in ["a", "b"] {
            fs::write(src.join(n), n).unwrap();
            git(&src, &["add", n]);
            git(&src, &["commit", "-qm", n]);
        }
        let url = format!("file://{}", src.display());
        git(d.path(), &["clone", "-q", "--depth", "1", &url, "clone"]);
        git(&clone, &["worktree", "add", "-q", wt.to_str().unwrap()]);

        let trace = Trace::enabled();
        let snap = Git.snapshot(&trace, &wt).unwrap();
        assert!(!snap.countable, "a shallow work tree counts its revisions");
        let dot = wt.join(".git");
        let bad: Vec<_> = watched(&trace.take(), &[])
            .into_iter()
            .map(|w| w.path)
            .filter(|p| Path::new(p).starts_with(&dot))
            .collect();
        assert!(bad.is_empty(), "watches below the .git file: {bad:?}");
    }

    #[rstest]
    #[case("https://h/o/r.git", "../x.git", "https://h/o/x.git")]
    #[case("https://h/o/r.git/", "./x", "https://h/o/r.git/x")]
    #[case("git@h:o/r", "../x", "git@h:o/x")]
    #[case("git@h:r", "../x", "git@h:x")]
    #[case("file:///srv/r.git", "../x.git", "file:///srv/x.git")]
    #[case("https://h/o/r", "https://other/x", "https://other/x")]
    fn a_relative_submodule_url_follows_origin(
        #[case] base: &str,
        #[case] url: &str,
        #[case] want: &str,
    ) {
        assert_eq!(super::resolve_submodule_url(base, url), want);
    }

    #[rstest]
    fn a_directory_in_a_repository_is_found(#[from(tree)] d: Tree) {
        fs::write(d.join("sub/flake.nix"), b"{ outputs = _: {}; }").unwrap();
        fs::create_dir_all(d.join(".git")).unwrap();
        let r = parse_flake_ref(&format!("{}/sub#x", internal_string(&d)), b"/", None).unwrap();
        let url = format!("git+file://{}?dir=sub", internal_string(&d));
        assert_eq!(crate::api::flake::url(&r), url);
        let r = parse_flake_ref(&format!("path:{}/sub", internal_string(&d)), b"/", None).unwrap();
        assert_eq!(r.source, SourceRef::Path(d.join("sub")));
    }
}
