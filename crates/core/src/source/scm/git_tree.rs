//! On-demand reader for a pinned Git revision's tree, backed by a bounded pool
//! of persistent `git cat-file --batch` processes started via [`crate::git`].
//!
//! Because a commit revision is immutable, reads record no trace observations.
//! Only parsed tree objects are cached (in canonical NAR byte order, bounded by
//! `MAX_CACHED_TREES`); blob contents stream straight to the caller or
//! [`TreeSink`].

use std::ffi::OsStr;
use std::fmt::{self, Debug, Formatter};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::git;
use crate::store::hash::{base16_decode, base16_encode_into_bytes};
use crate::store::nar::{FileType, PathFilter, TreeSink};
use crate::syntax::symbol::FxHashMap;
use crate::sys::{OsStrExt, errno};

const MAX_IDLE_PROCS: usize = 4;
const MAX_CACHED_TREES: usize = 16_384;
/// Maximum contiguous blob OIDs queued in one `write_all` during `visit`.
/// At most `32 * 65 = 2080` bytes (SHA-256 + newline), safely below kernel
/// pipe capacity on every Unix so writing to an empty stdin cannot deadlock.
const MAX_PIPELINE: usize = 32;
const MAX_SYMLINK_HOPS: u32 = 1024;
const MAX_TREE_BYTES: u64 = 64 << 20;
const MAX_COMMIT_BYTES: u64 = 16 << 20;
const MAX_SYMLINK_BYTES: u64 = 1 << 20;

/// A raw SHA-1 (20-byte) or SHA-256 (32-byte) Git object ID.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Oid {
    len: u8,
    bytes: [u8; 32],
}

impl Oid {
    fn from_slice(raw: &[u8]) -> Option<Oid> {
        if raw.len() != 20 && raw.len() != 32 {
            return None;
        }
        let mut bytes = [0u8; 32];
        bytes[..raw.len()].copy_from_slice(raw);
        Some(Oid {
            len: raw.len() as u8,
            bytes,
        })
    }

    fn from_hex(hex: &[u8]) -> Option<Oid> {
        if hex.len() != 40 && hex.len() != 64 {
            return None;
        }
        let raw = base16_decode(str::from_utf8(hex).ok()?).ok()?;
        Oid::from_slice(&raw)
    }

    fn len(self) -> usize {
        usize::from(self.len)
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len()]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    File {
        exec: bool,
    },
    Symlink,
    Tree,
    /// A `160000` submodule gitlink, exposed as an empty directory.
    Gitlink,
}

impl EntryKind {
    fn file_type(self) -> FileType {
        match self {
            EntryKind::File { .. } => FileType::Regular,
            EntryKind::Symlink => FileType::Symlink,
            EntryKind::Tree | EntryKind::Gitlink => FileType::Directory,
        }
    }
}

struct TreeEntry {
    name: Box<[u8]>,
    kind: EntryKind,
    oid: Oid,
}

#[derive(Clone, Copy)]
struct Node {
    kind: EntryKind,
    oid: Oid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObjKind {
    Commit,
    Tree,
    Blob,
}

impl ObjKind {
    fn parse(raw: &[u8]) -> Option<ObjKind> {
        match raw {
            b"commit" => Some(ObjKind::Commit),
            b"tree" => Some(ObjKind::Tree),
            b"blob" => Some(ObjKind::Blob),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            ObjKind::Commit => "commit",
            ObjKind::Tree => "tree",
            ObjKind::Blob => "blob",
        }
    }
}

struct CatFile {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    req_buf: Vec<u8>,
    hdr_buf: Vec<u8>,
}

impl CatFile {
    fn spawn(repo: &Path) -> io::Result<CatFile> {
        let mut child = git::plumbing(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::with_capacity(64 << 10, child.stdout.take().expect("piped stdout"));
        Ok(CatFile {
            child,
            stdin: Some(stdin),
            stdout,
            req_buf: Vec::with_capacity(65),
            hdr_buf: Vec::with_capacity(96),
        })
    }

    fn send_req_buf(&mut self) -> io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::other("git cat-file stdin closed"))?;
        // ChildStdin is unbuffered, so one write_all sends the full line(s)
        // in a single syscall without needing flush.
        stdin.write_all(&self.req_buf)
    }

    fn request_oid(&mut self, oid: Oid) -> io::Result<Option<(Option<ObjKind>, u64)>> {
        self.req_buf.clear();
        base16_encode_into_bytes(&mut self.req_buf, oid.as_bytes());
        self.req_buf.push(b'\n');
        self.send_req_buf()?;
        self.read_header()
    }

    fn send_oids(&mut self, entries: &[&TreeEntry]) -> io::Result<()> {
        self.req_buf.clear();
        for entry in entries {
            base16_encode_into_bytes(&mut self.req_buf, entry.oid.as_bytes());
            self.req_buf.push(b'\n');
        }
        self.send_req_buf()
    }

    /// Sends `spec` and reads the response header. Returns `Ok(None)` when git
    /// reports the object as `missing`.
    fn request(&mut self, spec: &[u8]) -> io::Result<Option<(Option<ObjKind>, u64)>> {
        self.req_buf.clear();
        self.req_buf.extend_from_slice(spec);
        self.req_buf.push(b'\n');
        self.send_req_buf()?;
        self.read_header()
    }

    fn read_header(&mut self) -> io::Result<Option<(Option<ObjKind>, u64)>> {
        self.hdr_buf.clear();
        if self.stdout.read_until(b'\n', &mut self.hdr_buf)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "git cat-file exited unexpectedly",
            ));
        }
        let line = self.hdr_buf.strip_suffix(b"\n").ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "truncated cat-file header")
        })?;
        if line.ends_with(b" missing") {
            return Ok(None);
        }
        let mut parts = line.split(|&b| b == b' ');
        let (Some(_oid), Some(kind), Some(size), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed cat-file header",
            ));
        };
        let size = str::from_utf8(size)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid cat-file size"))?;
        Ok(Some((ObjKind::parse(kind), size)))
    }

    fn read_trailing_newline(&mut self) -> io::Result<()> {
        let mut nl = [0u8; 1];
        self.stdout.read_exact(&mut nl)?;
        if nl[0] != b'\n' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing trailing newline in cat-file frame",
            ));
        }
        Ok(())
    }

    fn read_body(&mut self, size: u64, limit: u64) -> io::Result<Vec<u8>> {
        if size > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("git object size {size} exceeds limit {limit}"),
            ));
        }
        let len = usize::try_from(size)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "git object too large"))?;
        let mut buf = Vec::with_capacity(len.min(64 << 10));
        (&mut self.stdout).take(size).read_to_end(&mut buf)?;
        if buf.len() != len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated git object body",
            ));
        }
        self.read_trailing_newline()?;
        Ok(buf)
    }
}

impl Drop for CatFile {
    fn drop(&mut self) {
        drop(self.stdin.take());
        // Kill before waiting so an aborted mid-blob read cannot block Drop.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct CatFilePool {
    repo: PathBuf,
    idle: Mutex<Vec<CatFile>>,
}

impl CatFilePool {
    fn new(repo: PathBuf) -> CatFilePool {
        CatFilePool {
            repo,
            idle: Mutex::new(Vec::new()),
        }
    }

    fn lease(&self) -> io::Result<Lease<'_>> {
        let existing = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        let proc = match existing {
            Some(p) => p,
            None => CatFile::spawn(&self.repo)?,
        };
        Ok(Lease {
            pool: self,
            proc: Some(proc),
            healthy: false,
        })
    }
}

/// Returns its `CatFile` to the pool only after a full frame has been drained,
/// so errors and panics never reuse a desynchronized pipe.
struct Lease<'a> {
    pool: &'a CatFilePool,
    proc: Option<CatFile>,
    healthy: bool,
}

impl Lease<'_> {
    fn get(&mut self) -> &mut CatFile {
        self.proc.as_mut().expect("lease holds process")
    }

    fn finish(mut self) {
        self.healthy = true;
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let Some(proc) = self.proc.take() else {
            return;
        };
        if self.healthy {
            let mut idle = self
                .pool
                .idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if idle.len() < MAX_IDLE_PROCS {
                idle.push(proc);
            }
        }
    }
}

/// A lazy, immutable view of the tree of commit `rev` in `repo`.
pub struct GitTree {
    repo: PathBuf,
    rev: String,
    root_tree: OnceLock<Oid>,
    trees: Mutex<FxHashMap<Oid, Arc<[TreeEntry]>>>,
    pool: CatFilePool,
}

impl Debug for GitTree {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitTree")
            .field("repo", &self.repo)
            .field("rev", &self.rev)
            .finish_non_exhaustive()
    }
}

impl GitTree {
    /// Opens `rev` in `repo`, returning the tree handle and commit timestamp,
    /// or `Ok(None)` when the repository does not contain `rev`.
    pub fn open(repo: &Path, rev: &str) -> io::Result<Option<(Arc<GitTree>, u64)>> {
        let tree = GitTree::lazy(repo.to_path_buf(), rev.to_string());
        let Some((root_oid, last_modified)) = tree.read_commit()? else {
            return Ok(None);
        };
        let _ = tree.root_tree.set(root_oid);
        Ok(Some((tree, last_modified)))
    }

    /// Creates a handle without spawning `git` until the first read.
    pub fn lazy(repo: PathBuf, rev: String) -> Arc<GitTree> {
        Arc::new(GitTree {
            pool: CatFilePool::new(repo.clone()),
            repo,
            rev,
            root_tree: OnceLock::new(),
            trees: Mutex::new(FxHashMap::default()),
        })
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    pub fn rev(&self) -> &str {
        &self.rev
    }

    fn unreadable(&self) -> io::Error {
        io::Error::other(format!(
            "iets: cannot read every object of revision {} in '{}'. \
             If this is a partial clone, `git fetch --refetch --no-filter` gets them",
            self.rev,
            self.repo.display()
        ))
    }

    fn read_commit(&self) -> io::Result<Option<(Oid, u64)>> {
        let spec = format!("{}^{{commit}}", self.rev);
        let mut lease = self.pool.lease()?;
        let Some((kind, size)) = lease.get().request(spec.as_bytes())? else {
            lease.finish();
            return Ok(None);
        };
        if kind != Some(ObjKind::Commit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("revision {} did not peel to a commit", self.rev),
            ));
        }
        let body = lease.get().read_body(size, MAX_COMMIT_BYTES)?;
        lease.finish();
        parse_commit(&body).map(Some)
    }

    fn root_oid(&self) -> io::Result<Oid> {
        if let Some(&oid) = self.root_tree.get() {
            return Ok(oid);
        }
        let (oid, _) = self.read_commit()?.ok_or_else(|| self.unreadable())?;
        let _ = self.root_tree.set(oid);
        Ok(oid)
    }

    fn read_object(&self, oid: Oid, want_kind: ObjKind, limit: u64) -> io::Result<Vec<u8>> {
        let mut lease = self.pool.lease()?;
        let Some((kind, size)) = lease.get().request_oid(oid)? else {
            lease.finish();
            return Err(self.unreadable());
        };
        if kind != Some(want_kind) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "expected git {}, got {}",
                    want_kind.name(),
                    kind.map_or("other", ObjKind::name)
                ),
            ));
        }
        let body = lease.get().read_body(size, limit)?;
        lease.finish();
        Ok(body)
    }

    fn load_tree(&self, oid: Oid) -> io::Result<Arc<[TreeEntry]>> {
        if let Some(cached) = self
            .trees
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&oid)
        {
            return Ok(Arc::clone(cached));
        }
        let raw = self.read_object(oid, ObjKind::Tree, MAX_TREE_BYTES)?;
        let entries: Arc<[TreeEntry]> = parse_tree(&raw, oid.len())?.into();
        let mut cache = self.trees.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= MAX_CACHED_TREES {
            cache.clear();
        }
        cache.insert(oid, Arc::clone(&entries));
        Ok(entries)
    }

    /// Resolves `rel` without following symlinks.
    fn lookup(&self, rel: &[u8]) -> io::Result<Option<Node>> {
        let mut cur = Node {
            kind: EntryKind::Tree,
            oid: self.root_oid()?,
        };
        if rel.is_empty() {
            return Ok(Some(cur));
        }
        for part in rel.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
            if cur.kind != EntryKind::Tree {
                return Ok(None);
            }
            let entries = self.load_tree(cur.oid)?;
            let Ok(idx) = entries.binary_search_by(|e| e.name.as_ref().cmp(part)) else {
                return Ok(None);
            };
            let entry = &entries[idx];
            cur = Node {
                kind: entry.kind,
                oid: entry.oid,
            };
        }
        Ok(Some(cur))
    }

    /// Resolves `rel`, following in-tree relative symlinks when `follow` is set.
    fn resolve(&self, rel: &[u8], follow: bool) -> io::Result<Option<Node>> {
        if !follow {
            return self.lookup(rel);
        }
        let mut todo: Vec<Vec<u8>> = rel
            .split(|&b| b == b'/')
            .filter(|p| !p.is_empty())
            .rev()
            .map(<[u8]>::to_vec)
            .collect();
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut hops = 0u32;
        while let Some(part) = todo.pop() {
            match part.as_slice() {
                b"." => continue,
                b".." => {
                    if parts.pop().is_none() {
                        return Ok(None);
                    }
                    continue;
                }
                _ => parts.push(part),
            }
            let joined = parts.join(&b'/');
            let Some(node) = self.lookup(&joined)? else {
                return Ok(None);
            };
            if node.kind == EntryKind::Symlink {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return Err(io::Error::other("infinite symlink recursion in git tree"));
                }
                let target = self.read_object(node.oid, ObjKind::Blob, MAX_SYMLINK_BYTES)?;
                if target.starts_with(b"/") {
                    return Ok(None);
                }
                parts.pop();
                for c in target.split(|&b| b == b'/').filter(|p| !p.is_empty()).rev() {
                    todo.push(c.to_vec());
                }
            }
        }
        self.lookup(&parts.join(&b'/'))
    }

    /// The symlink target at `rel`, or `Ok(None)` for any other entry.
    pub fn read_link(&self, rel: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let Some(node) = self.lookup(rel)? else {
            return Ok(None);
        };
        if node.kind != EntryKind::Symlink {
            return Ok(None);
        }
        self.read_object(node.oid, ObjKind::Blob, MAX_SYMLINK_BYTES)
            .map(Some)
    }

    /// The file type of `rel`, returning `ENOENT` when absent.
    pub fn stat(&self, rel: &[u8], follow: bool) -> io::Result<FileType> {
        self.resolve(rel, follow)?
            .map(|n| n.kind.file_type())
            .ok_or_else(errno::not_found)
    }

    /// Directory entries of `rel` in canonical NAR order.
    pub fn list(&self, rel: &[u8]) -> io::Result<Vec<(Vec<u8>, FileType)>> {
        let node = self.resolve(rel, true)?.ok_or_else(errno::not_found)?;
        match node.kind {
            EntryKind::Tree => {
                let entries = self.load_tree(node.oid)?;
                Ok(entries
                    .iter()
                    .map(|e| (e.name.to_vec(), e.kind.file_type()))
                    .collect())
            }
            EntryKind::Gitlink => Ok(Vec::new()),
            EntryKind::File { .. } | EntryKind::Symlink => Err(errno::not_a_directory()),
        }
    }

    /// Whole contents of the regular file at `rel`.
    pub fn read(&self, rel: &[u8]) -> io::Result<Vec<u8>> {
        let node = self.resolve(rel, true)?.ok_or_else(errno::not_found)?;
        match node.kind {
            EntryKind::File { .. } => self.read_object(node.oid, ObjKind::Blob, u64::MAX),
            EntryKind::Tree | EntryKind::Gitlink | EntryKind::Symlink => {
                Err(errno::is_a_directory())
            }
        }
    }

    /// Walks `rel` in canonical NAR order without following a symlink at `rel`
    /// itself (callers resolve links beforehand when desired).
    pub fn visit<S: TreeSink>(
        &self,
        rel: &[u8],
        shown: &Path,
        sink: &mut S,
        filter: &mut PathFilter<'_>,
    ) -> io::Result<()> {
        let node = self.lookup(rel)?.ok_or_else(errno::not_found)?;
        self.visit_node(node, shown, sink, filter)
    }

    fn stream_blob<S: TreeSink>(
        proc: &mut CatFile,
        exec: bool,
        size: u64,
        sink: &mut S,
    ) -> io::Result<()> {
        let mut take = (&mut proc.stdout).take(size);
        sink.regular(exec, size, &mut take)?;
        if take.limit() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "sink did not consume full git blob",
            ));
        }
        proc.read_trailing_newline()
    }

    /// Streams a contiguous run of already-filtered `File`/`Symlink` entries
    /// with one pipelined `write_all`. On any error the lease is dropped
    /// without `finish`, killing the process so unread frames are never reused.
    fn flush_blobs<S: TreeSink>(
        &self,
        pending: &mut Vec<&TreeEntry>,
        sink: &mut S,
    ) -> io::Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        let mut lease = self.pool.lease()?;
        lease.get().send_oids(pending)?;
        for entry in pending.drain(..) {
            let Some((kind, size)) = lease.get().read_header()? else {
                return Err(self.unreadable());
            };
            if kind != Some(ObjKind::Blob) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected git blob",
                ));
            }
            sink.entry(&entry.name)?;
            match entry.kind {
                EntryKind::File { exec } => Self::stream_blob(lease.get(), exec, size, sink)?,
                EntryKind::Symlink => {
                    let target = lease.get().read_body(size, MAX_SYMLINK_BYTES)?;
                    sink.symlink(&target)?;
                }
                EntryKind::Tree | EntryKind::Gitlink => unreachable!("only blobs are pipelined"),
            }
            sink.end_entry()?;
        }
        lease.finish();
        Ok(())
    }

    fn visit_node<S: TreeSink>(
        &self,
        node: Node,
        shown: &Path,
        sink: &mut S,
        filter: &mut PathFilter<'_>,
    ) -> io::Result<()> {
        match node.kind {
            EntryKind::File { exec } => {
                let mut lease = self.pool.lease()?;
                let Some((kind, size)) = lease.get().request_oid(node.oid)? else {
                    lease.finish();
                    return Err(self.unreadable());
                };
                if kind != Some(ObjKind::Blob) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected git blob",
                    ));
                }
                Self::stream_blob(lease.get(), exec, size, sink)?;
                lease.finish();
                Ok(())
            }
            EntryKind::Symlink => {
                let target = self.read_object(node.oid, ObjKind::Blob, MAX_SYMLINK_BYTES)?;
                sink.symlink(&target)
            }
            EntryKind::Gitlink => {
                sink.dir()?;
                sink.end_dir()
            }
            EntryKind::Tree => {
                // No lock or CatFile lease is held while `filter` runs, since
                // a Nix filter callback may re-enter this tree or park a fiber.
                let entries = self.load_tree(node.oid)?;
                sink.dir()?;
                let mut pending: Vec<&TreeEntry> = Vec::new();
                for entry in entries.iter() {
                    let child = shown.join(OsStr::from_bytes(&entry.name));
                    if !filter(&child, entry.kind.file_type()) {
                        continue;
                    }
                    if matches!(entry.kind, EntryKind::File { .. } | EntryKind::Symlink) {
                        pending.push(entry);
                        if pending.len() == MAX_PIPELINE {
                            self.flush_blobs(&mut pending, sink)?;
                        }
                        continue;
                    }
                    self.flush_blobs(&mut pending, sink)?;
                    sink.entry(&entry.name)?;
                    let next = Node {
                        kind: entry.kind,
                        oid: entry.oid,
                    };
                    self.visit_node(next, &child, sink, filter)?;
                    sink.end_entry()?;
                }
                self.flush_blobs(&mut pending, sink)?;
                sink.end_dir()
            }
        }
    }
}

fn parse_commit(body: &[u8]) -> io::Result<(Oid, u64)> {
    let mut tree = None;
    let mut last_modified = 0u64;
    for line in body.split(|&b| b == b'\n') {
        if line.is_empty() {
            break;
        }
        if let Some(hex) = line.strip_prefix(b"tree ") {
            tree = Oid::from_hex(hex);
        } else if let Some(rest) = line.strip_prefix(b"committer ")
            && let Some(ts) = rest.rsplit(|&b| b == b' ').nth(1)
        {
            last_modified = str::from_utf8(ts)
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    let tree = tree.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "git commit missing tree header")
    })?;
    Ok((tree, last_modified))
}

fn parse_tree(mut raw: &[u8], oid_len: usize) -> io::Result<Vec<TreeEntry>> {
    let bad = |msg| io::Error::new(io::ErrorKind::InvalidData, msg);
    let mut entries = Vec::new();
    while !raw.is_empty() {
        let sp = memchr::memchr(b' ', raw).ok_or_else(|| bad("malformed git tree mode"))?;
        let mode = &raw[..sp];
        raw = &raw[sp + 1..];
        let nul = memchr::memchr(0, raw).ok_or_else(|| bad("malformed git tree name"))?;
        let name = &raw[..nul];
        if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
            return Err(bad("invalid git tree entry name"));
        }
        raw = &raw[nul + 1..];
        let (oid_bytes, rest) = raw
            .split_at_checked(oid_len)
            .ok_or_else(|| bad("truncated git tree entry oid"))?;
        raw = rest;
        let kind = match mode {
            b"40000" | b"040000" => EntryKind::Tree,
            b"100644" | b"100664" => EntryKind::File { exec: false },
            b"100755" => EntryKind::File { exec: true },
            b"120000" => EntryKind::Symlink,
            b"160000" => EntryKind::Gitlink,
            _ => return Err(bad("unsupported git tree entry mode")),
        };
        let oid = Oid::from_slice(oid_bytes).ok_or_else(|| bad("invalid git tree oid length"))?;
        entries.push(TreeEntry {
            name: name.into(),
            kind,
            oid,
        });
    }
    // Git sorts trees as if suffixed with '/', placing "foo-bar" before "foo/".
    // NAR requires plain lexical byte order, placing "foo" before "foo-bar".
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use crate::git::tests::run as git;
    #[cfg(unix)]
    use crate::store::hash::{HashAlgo, Hasher};
    #[cfg(unix)]
    use crate::store::nar::{self, TreeWriter};
    #[cfg(unix)]
    use std::fs::{self, Permissions};
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn parse_tree_reorders_dir_before_hyphenated_sibling() {
        let oid = [0x11u8; 20];
        let mut raw = Vec::new();
        // Git order: "foo-bar" (45) < "foo/" (47).
        raw.extend_from_slice(b"100644 foo-bar\0");
        raw.extend_from_slice(&oid);
        raw.extend_from_slice(b"40000 foo\0");
        raw.extend_from_slice(&oid);
        raw.extend_from_slice(b"160000 sub\0");
        raw.extend_from_slice(&oid);
        let entries = parse_tree(&raw, 20).unwrap();
        let names: Vec<&[u8]> = entries.iter().map(|e| e.name.as_ref()).collect();
        assert_eq!(names, [&b"foo"[..], b"foo-bar", b"sub"]);
        assert_eq!(entries[0].kind, EntryKind::Tree);
        assert_eq!(entries[2].kind, EntryKind::Gitlink);
    }

    #[test]
    fn parse_commit_ignores_gpgsig_and_reads_sha256_tree() {
        let hex = "a".repeat(64);
        let body = format!(
            "tree {hex}\nauthor A <a@b> 100 +0000\ncommitter C <c@d> 1700000123 -0500\ngpgsig -----BEGIN-----\n tree 0000\n\nmsg\n"
        );
        let (oid, ts) = parse_commit(body.as_bytes()).unwrap();
        assert_eq!(oid.len(), 32);
        assert_eq!(ts, 1_700_000_123);
    }

    #[cfg(unix)]
    #[test]
    fn git_tree_nar_matches_disk_including_sort_modes_symlinks_and_non_utf8() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        fs::create_dir_all(root.join("foo")).unwrap();
        fs::write(root.join("foo/in.txt"), b"inside\n").unwrap();
        for i in 0..40 {
            fs::write(root.join(format!("foo/f{i:02}.txt")), format!("v{i}\n")).unwrap();
        }
        fs::write(root.join("foo-bar"), b"sibling\n").unwrap();
        let exe = root.join("run.sh");
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&exe, Permissions::from_mode(0o755)).unwrap();
        symlink("foo/in.txt", root.join("link")).unwrap();
        #[cfg(target_os = "linux")]
        fs::write(root.join(OsStr::from_bytes(b"raw-\xff")), b"bytes").unwrap();

        git(&root, &["init", "-q"]);
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "init"]);
        let rev = git(&root, &["rev-parse", "HEAD"]);

        let (tree, ts) = GitTree::open(&root, &rev).unwrap().unwrap();
        assert!(ts > 0);
        assert_eq!(tree.read(b"link").unwrap(), b"inside\n");
        assert_eq!(
            tree.read_link(b"link").unwrap(),
            Some(b"foo/in.txt".to_vec())
        );
        assert_eq!(tree.stat(b"link", false).unwrap(), FileType::Symlink);
        assert_eq!(tree.stat(b"link", true).unwrap(), FileType::Regular);

        let mut h = Hasher::new(HashAlgo::Sha256);
        let mut w = TreeWriter::new(&mut h);
        w.header().unwrap();
        tree.visit(b"", Path::new("/"), &mut w, &mut |_, _| true)
            .unwrap();
        w.flush().unwrap();
        let got = h.finish();

        let (want, _) = nar::nar_hash_filtered(&root, HashAlgo::Sha256, &mut |p, _| {
            p.file_name() != Some(OsStr::new(".git"))
        })
        .unwrap();
        assert_eq!(got, want);

        // Missing revision returns Ok(None).
        let missing = "0123456789012345678901234567890123456789";
        assert!(GitTree::open(&root, missing).unwrap().is_none());

        // Missing blob returns an explicit unreadable-object error.
        let blob_id = git(&root, &["rev-parse", "HEAD:foo-bar"]);
        fs::remove_file(root.join(format!(".git/objects/{}/{}", &blob_id[..2], &blob_id[2..])))
            .unwrap();
        let err = tree.read(b"foo-bar").unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("every object of revision {rev}")),
            "{err}"
        );
        // A failed pipelined visit drops the process instead of leaving unread
        // frames in the pool, so subsequent reads stay synchronized.
        let mut sink_buf = Vec::new();
        let mut w = TreeWriter::new(&mut sink_buf);
        w.header().unwrap();
        assert!(
            tree.visit(b"", Path::new("/"), &mut w, &mut |_, _| true)
                .is_err()
        );
        assert_eq!(tree.read(b"foo/in.txt").unwrap(), b"inside\n");
    }
}
