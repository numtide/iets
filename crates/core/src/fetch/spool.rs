//! The NAR of a downloaded archive, without unpacking it.
//!
//! A tar is in archive order; a NAR needs every directory's entries sorted by
//! name and nested inside it. `fetch::unpack` gets there by writing a tree and
//! walking it, which costs a second copy of every byte on disk. This module
//! spools the decompressed archive into one file as it arrives, reads it once to
//! record where each member's bytes are, and then writes the NAR out of that
//! index, driving `nar::TreeWriter` from it and reading the bytes back by
//! offset. Peak memory is the index plus one copy buffer; nothing holds a
//! member whole. The framing is not this module's: one writer serves the
//! archive, a directory on disk and a string.
//!
//! The rules are `fetch::unpack`'s, which are tarfile.cc's and
//! git-utils.cc:GitFileSystemObjectSinkImpl's. `spool_matches_the_tree` in the
//! tests holds the two *walks* — the index and the unpacked tree — to the same
//! NAR bytes.
//!
//! The same index also answers evaluation. `crate::treestore` keeps it, with
//! every file named by the id of its bytes in the input store's packs instead
//! of by an offset in the spool, and every read of a fetched flake input,
//! `import` included, comes back out of those packs instead of out of
//! `/nix/store` (docs/reference/flakes.md).

use rawzip::time::ZipDateTimeKind;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::mem;

use crate::sys::OsStrExt;
use crate::sys::fs as sysfs;
use crate::sys::vm::FileMap;
use std::path::Path;
use std::sync::Arc;
use std::{result, str};

use crate::error::{Error, Result};
use crate::store::hash::{Hash, HashAlgo, Hasher};
use crate::store::nar::{FileType, NAR_MAX_DEPTH, PathFilter, TreeWriter};
use crate::treestore::pack::{Id, Packs};

use super::unpack;

/// One directory's entries, in the byte order a NAR wants them. A sorted vector,
/// not a map: a full nixpkgs holds 38 000 directories of two or three entries
/// each, and a `BTreeMap` pays for eleven of them per directory it has.
pub type Dir = Vec<(Vec<u8>, Node)>;

/// A member path split into its components.
type Parts = Vec<Vec<u8>>;

/// Bytes moved per `pread` when a member is copied out of the spool.
const CHUNK: usize = 128 * 1024;

#[derive(Debug)]
pub enum Node {
    Dir(Dir),
    File { at: Blob, exec: bool },
    Symlink(Vec<u8>),
}

/// Where a file's bytes are: in the spooled archive, in the side file that
/// holds the expanded GNU sparse members, or, once the tree is stored, in the
/// input store's packs under the id of the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Blob {
    Spool {
        offset: u64,
        size: u64,
        sparse: bool,
    },
    Object {
        id: Id,
        size: u64,
    },
}

impl Blob {
    pub fn size(&self) -> u64 {
        match self {
            Blob::Spool { size, .. } | Blob::Object { size, .. } => *size,
        }
    }
}

impl Node {
    pub fn file_type(&self) -> FileType {
        match self {
            Node::Dir(_) => FileType::Directory,
            Node::File { .. } => FileType::Regular,
            Node::Symlink(_) => FileType::Symlink,
        }
    }

    /// What a hard link to this member becomes: the target's blob and mode
    /// (git-utils.cc:1348-1364). A directory has none.
    fn copy(&self) -> Option<Node> {
        match self {
            Node::Dir(_) => None,
            Node::File { at, exec } => Some(Node::File {
                at: *at,
                exec: *exec,
            }),
            Node::Symlink(t) => Some(Node::Symlink(t.clone())),
        }
    }
}

/// An index of members, and where their bytes are.
#[derive(Debug)]
pub struct Tree {
    src: Source,
    root: Node,
}

#[derive(Debug)]
enum Source {
    /// `map` is the spool mapped once it is written whole: the index and
    /// every pass over the members read it, where a `pread` each cost as
    /// much as hashing the member (`FileMap`).
    Spool {
        spool: File,
        sparse: Option<File>,
        map: Option<FileMap>,
    },
    Packs(Arc<Packs>),
}

/// What the index reads the archive through: the mapping, or the file when
/// it could not be mapped.
enum Reader<'a> {
    Map(io::Cursor<&'a [u8]>),
    File(&'a File),
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Reader::Map(c) => c.read(buf),
            Reader::File(f) => f.read(buf),
        }
    }
}

impl Seek for Reader<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            Reader::Map(c) => c.seek(to),
            Reader::File(f) => f.seek(to),
        }
    }
}

/// Version byte of the serialized index. A file that starts with anything else
/// is not read; the entry holding it is wiped (`crate::treestore`).
pub const INDEX_VERSION: u8 = 3;

/// Bytes of the checksum the index ends with.
const SUM: usize = 8;

/// The index's own checksum. It catches a changed byte before anything reads
/// what the index says, so no reader ever has to trust the file's shape.
fn checksum(body: &[u8]) -> [u8; SUM] {
    let h = blake3::hash(body);
    h.as_bytes()[..SUM].try_into().expect("eight bytes")
}

fn bad(why: String) -> Error {
    Error::Store(why)
}

fn show(parts: &[Vec<u8>]) -> String {
    parts
        .iter()
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// An unnamed file in TMPDIR: the bytes live exactly as long as the handle,
/// and no name exists for another user to plant.
pub fn scratch() -> Result<File> {
    // WASI has no temporary directory, and std panics when asked for one
    if cfg!(target_os = "wasi") {
        return Err(Error::io(
            "cannot create a scratch file",
            io::ErrorKind::Unsupported.into(),
        ));
    }
    tempfile::tempfile().map_err(|e| Error::io("cannot create a scratch file", e))
}

/// An unnamed file, so nothing can truncate it under `Tree::index`'s map.
pub struct Spool(File);

impl Spool {
    pub fn scratch() -> Result<Spool> {
        scratch().map(Spool)
    }

    pub fn create_in(dir: &Path) -> io::Result<Spool> {
        tempfile::tempfile_in(dir).map(Spool)
    }
}

impl Write for Spool {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn parts_of(rel: &Path) -> Parts {
    rel.components()
        .map(|c| c.as_os_str().as_bytes().to_vec())
        .collect()
}

fn find(d: &Dir, name: &[u8]) -> result::Result<usize, usize> {
    d.binary_search_by(|(k, _)| k.as_slice().cmp(name))
}

/// A directory while the archive is indexed: a member may come in any
/// order, so its entries are a map until [`Draft::finish`].
enum Draft {
    Dir(BTreeMap<Vec<u8>, Draft>),
    Leaf(Node),
}

type DraftDir = BTreeMap<Vec<u8>, Draft>;

impl Draft {
    fn finish(d: DraftDir) -> Dir {
        d.into_iter()
            .map(|(name, n)| {
                let n = match n {
                    Draft::Dir(d) => Node::Dir(Draft::finish(d)),
                    Draft::Leaf(n) => n,
                };
                (name, n)
            })
            .collect()
    }
}

/// The last copy of a member wins (git-utils.cc:1213), except that a directory
/// listed again keeps what is already under it. `replace` is false for a hard
/// link, which carries no `id` and so never takes a name a member claimed.
fn put(d: &mut DraftDir, name: &[u8], node: Draft, replace: bool) {
    match d.get_mut(name) {
        Some(old) => {
            if replace && !(matches!(node, Draft::Dir(_)) && matches!(old, Draft::Dir(_))) {
                *old = node;
            }
        }
        None => {
            d.insert(name.to_vec(), node);
        }
    }
}

/// Puts `node` at `parts`, with the missing parents created. A parent that is
/// not a directory is replaced, a symlink included, as `make_parents` replaces
/// it (git-utils.cc:addNode emplaces a directory at every parent name).
fn insert(at: &mut DraftDir, parts: &[Vec<u8>], node: Draft, replace: bool) {
    let (name, rest) = parts.split_first().expect("a non-empty member path");
    if rest.is_empty() {
        put(at, name, node, replace);
        return;
    }
    let child = at
        .entry(name.clone())
        .or_insert_with(|| Draft::Dir(DraftDir::new()));
    if !matches!(child, Draft::Dir(_)) {
        *child = Draft::Dir(DraftDir::new());
    }
    let Draft::Dir(d) = child else {
        unreachable!("a directory")
    };
    insert(d, rest, node, replace)
}

fn lookup<'a>(root: &'a DraftDir, parts: &[Vec<u8>]) -> Option<&'a Draft> {
    let (last, parents) = parts.split_last()?;
    let mut at = root;
    for p in parents {
        match at.get(p) {
            Some(Draft::Dir(d)) => at = d,
            _ => return None,
        }
    }
    at.get(last)
}

impl Tree {
    /// Indexes the decompressed tar in `spool`, which is read from the start and
    /// kept for `dump`. `max_size` is `fetch-max-size`: the spool and everything
    /// a sparse member expands to must fit in it together.
    pub fn index(spool: Spool, max_size: u64) -> Result<Tree> {
        Tree::index_with_date(spool, max_size, false).map(|(tree, _)| tree)
    }

    /// [`Tree::index`], plus the newest member mtime: Nix's `lastModified`
    /// for an archive (tarfile.cc).
    pub fn index_dated(spool: Spool, max_size: u64) -> Result<(Tree, u64)> {
        Tree::index_with_date(spool, max_size, true)
    }

    fn index_with_date(spool: Spool, max_size: u64, date_zip: bool) -> Result<(Tree, u64)> {
        let Spool(spool) = spool;
        if is_zip(&spool) {
            return Tree::index_zip(spool, max_size, date_zip);
        }
        let mut newest = 0u64;
        let mut root = DraftDir::new();
        let mut links: BTreeMap<Parts, Parts> = Default::default();
        let mut sparse: Option<File> = None;
        let mut sparse_at = 0u64;
        let spool_len = spool
            .metadata()
            .map_err(|e| Error::io("cannot read the spooled tarball", e))?
            .len();
        let mut room = max_size.saturating_sub(spool_len);
        // SAFETY: see `Spool`.
        let map = unsafe { FileMap::new(&spool, spool_len) };
        {
            let src = match &map {
                Some(m) => Reader::Map(io::Cursor::new(m.bytes())),
                None => {
                    let mut f = &spool;
                    f.rewind()
                        .map_err(|e| Error::io("cannot read the spooled tarball", e))?;
                    Reader::File(f)
                }
            };
            let mut archive = tar::Archive::new(src);
            let entries = archive
                .entries_with_seek()
                .map_err(|e| Error::io("cannot read the tarball", e))?;
            for entry in entries {
                let mut entry = entry.map_err(|e| Error::io("cannot read the tarball", e))?;
                let kind = entry.header().entry_type();
                // libarchive reads the pax global header as archive metadata,
                // not as a member; GitHub's tarballs start with one.
                if kind.is_pax_global_extensions() {
                    continue;
                }
                let pax = pax_sparse(&mut entry)?;
                let mtime = match pax_mtime(&mut entry)? {
                    Some(t) => t,
                    None => entry.header().mtime().unwrap_or(0),
                };
                newest = newest.max(mtime);
                let name = member_name(pax.as_ref(), &entry)?;
                let parts = parts_of(&unpack::member_path(&name));
                if parts.is_empty() {
                    continue;
                }
                if parts.len() > NAR_MAX_DEPTH {
                    return Err(bad(format!(
                        "tarball member '{}' is nested deeper than {NAR_MAX_DEPTH} directories",
                        name.display()
                    )));
                }
                if kind.is_character_special() || kind.is_block_special() || kind.is_fifo() {
                    return Err(bad(format!(
                        "file '{}' in tarball has unsupported file type {kind:?}",
                        name.display()
                    )));
                }
                if kind.is_dir() {
                    insert(&mut root, &parts, Draft::Dir(DraftDir::new()), true);
                } else if kind.is_symlink() {
                    let target = link_target(&mut entry, &parts, "symlink")?;
                    insert(&mut root, &parts, Draft::Leaf(Node::Symlink(target)), true);
                } else if kind.is_hard_link() {
                    let target = link_target(&mut entry, &parts, "link")?;
                    let target = unpack::member_path(Path::new(OsStr::from_bytes(&target)));
                    links.insert(parts, parts_of(&target));
                } else {
                    // libarchive gives every other type flag AE_IFREG (tarfile.cc:224)
                    let exec = entry.header().mode().unwrap_or(0o644) & 0o100 != 0;
                    // A sparse member's holes are not in the archive, so it is
                    // the one member whose bytes must be written out to be
                    // indexed, and the one whose size the spool does not bound.
                    let expanded = match &pax {
                        Some(s) => Some(s.size),
                        None if kind.is_gnu_sparse() => Some(entry.size()),
                        None => None,
                    };
                    let at = match expanded {
                        None => Blob::Spool {
                            offset: entry.raw_file_position(),
                            size: entry.size(),
                            sparse: false,
                        },
                        Some(size) => {
                            room = room.checked_sub(size).ok_or_else(|| {
                                bad(format!(
                                    "the tarball expands to over the fetch-max-size of {max_size} bytes"
                                ))
                            })?;
                            let side = match &mut sparse {
                                Some(f) => f,
                                None => sparse.insert(scratch()?),
                            };
                            expand(&mut entry, pax, side, sparse_at).map_err(|e| {
                                Error::io(
                                    format!("cannot read '{}' from the tarball", show(&parts)),
                                    e,
                                )
                            })?;
                            let at = Blob::Spool {
                                offset: sparse_at,
                                size,
                                sparse: true,
                            };
                            sparse_at += size;
                            at
                        }
                    };
                    insert(
                        &mut root,
                        &parts,
                        Draft::Leaf(Node::File { at, exec }),
                        true,
                    );
                }
            }
        }
        // git-utils.cc:1352: the links are resolved last, in the order of their
        // own names, and each one only takes a name no member claimed. So a
        // link may name a link whose own name sorts before it.
        for (parts, target) in links {
            let copy = match lookup(&root, &target) {
                Some(Draft::Leaf(node)) => node.copy().expect("a leaf"),
                Some(Draft::Dir(_)) => {
                    return Err(bad(format!(
                        "tarball member '{}' is a hard link to the directory '{}'",
                        show(&parts),
                        show(&target)
                    )));
                }
                None => {
                    return Err(bad(format!(
                        "tarball member '{}' is a hard link to '{}', which the archive does not hold",
                        show(&parts),
                        show(&target)
                    )));
                }
            };
            if lookup(&root, &parts).is_some() {
                continue;
            }
            // each alias is read and hashed again, or holds its own copy of
            // a symlink target, so it costs that size
            let cost = match &copy {
                Node::File { at, .. } => at.size(),
                Node::Symlink(t) => t.len() as u64,
                Node::Dir(_) => 0,
            };
            room = room.checked_sub(cost).ok_or_else(|| {
                bad(format!(
                    "the tarball expands to over the fetch-max-size of {max_size} bytes"
                ))
            })?;
            insert(&mut root, &parts, Draft::Leaf(copy), false);
        }
        let tree = Tree {
            src: Source::Spool { spool, sparse, map },
            root: Node::Dir(dereference(Draft::finish(root))),
        };
        Ok((tree, newest))
    }

    /// [`Tree::index`] for a zip, read through its central directory. Modes
    /// and file types follow libarchive (archive_read_support_format_zip.c).
    /// A stored member is read in place. A deflated one is inflated into the
    /// side file that also holds expanded sparse tar members.
    fn index_zip(spool: File, max_size: u64, dated: bool) -> Result<(Tree, u64)> {
        let zip_err = |e: rawzip::Error| bad(format!("cannot read the zip archive: {e}"));
        let io_err = |e: io::Error| Error::io("cannot read the spooled archive", e);
        let spool_len = spool.metadata().map_err(io_err)?.len();
        let mut room = max_size.saturating_sub(spool_len);
        let mut buf = vec![0u8; rawzip::RECOMMENDED_BUFFER_SIZE];
        let archive = rawzip::ZipArchive::from_file(spool.try_clone().map_err(io_err)?, &mut buf)
            .map_err(zip_err)?;
        let mut root = DraftDir::new();
        let mut side: Option<File> = None;
        let mut side_at = 0u64;
        let mut in_place = 0u64;
        // libarchive keys its entries by their local header: only the first
        // name of a member counts, and members come in the order of the file
        let mut members = BTreeMap::new();
        let mut entries = archive.entries(&mut buf);
        let mut seen = 0u64;
        while let Some(e) = entries.next_entry().map_err(zip_err)? {
            seen += 1;
            members.entry(e.local_header_offset()).or_insert((
                e.version_made_by().as_u16() >> 8,
                e.external_attributes(),
                e.compressed_size_hint(),
                e.wayfinder(),
                dated.then(|| e.last_modified()),
            ));
        }
        if seen != archive.entries_hint() {
            return Err(bad(format!(
                "the zip archive names {} members but holds {seen}",
                archive.entries_hint()
            )));
        }
        let mut newest = 0;
        if dated {
            // Local name and extra-field lengths are two independent u16s.
            buf.resize(2 * usize::from(u16::MAX), 0);
        }
        for (offset, (system, attrs, packed, wayfinder, central_time)) in members {
            if let Some(central) = central_time {
                let local = archive.get_entry(wayfinder).map_err(zip_err)?;
                let header = local.local_header(&mut buf).map_err(zip_err)?;
                // A DOS timestamp has two-second precision. libarchive preserves
                // the central extended timestamp when the local header omits it.
                let mtime = match (header.last_modified(), central) {
                    (ZipDateTimeKind::Local(_), precise @ ZipDateTimeKind::Utc(_)) => precise,
                    (local, _) => local,
                };
                newest = newest.max(zip_mtime(mtime));
            }
            let (mut name, local_system, method) = zip_local(&spool, offset).map_err(io_err)?;
            // Some Windows archivers separate with a backslash. libarchive
            // tells by the system byte of the local header.
            if local_system == 0 && !name.contains(&b'/') {
                for b in &mut name {
                    if *b == b'\\' {
                        *b = b'/';
                    }
                }
            }
            let mut mode = match system {
                3 => attrs >> 16,
                0 => {
                    let m = if attrs & 0x10 != 0 {
                        S_IFDIR | 0o775
                    } else {
                        S_IFREG | 0o664
                    };
                    if attrs & 0x01 != 0 { m & 0o555 } else { m }
                }
                _ => 0,
            };
            if mode == 0 {
                mode |= 0o664;
            }
            if name.ends_with(b"/") {
                mode = (mode & !S_IFMT) | S_IFDIR | 0o111;
            } else if mode & S_IFMT == 0 {
                mode |= S_IFREG;
            }
            let shown = String::from_utf8_lossy(&name).into_owned();
            let parts = parts_of(&unpack::member_path(Path::new(OsStr::from_bytes(&name))));
            if parts.is_empty() {
                continue;
            }
            if parts.len() > NAR_MAX_DEPTH {
                return Err(bad(format!(
                    "zip member '{shown}' is nested deeper than {NAR_MAX_DEPTH} directories"
                )));
            }
            let read_err =
                |e: io::Error| Error::io(format!("cannot read '{shown}' from the zip archive"), e);
            match mode & S_IFMT {
                S_IFDIR => insert(&mut root, &parts, Draft::Dir(DraftDir::new()), true),
                S_IFLNK => {
                    if packed > 64 * 1024 {
                        return Err(bad(format!(
                            "zip symlink '{shown}' has an oversized target"
                        )));
                    }
                    let local = archive.get_entry(wayfinder).map_err(zip_err)?;
                    let mut target = Vec::new();
                    inflating(&local, method, &shown)?
                        .take(64 * 1024 + 1)
                        .read_to_end(&mut target)
                        .map_err(read_err)?;
                    if target.len() > 64 * 1024 {
                        return Err(bad(format!(
                            "zip symlink '{shown}' has an oversized target"
                        )));
                    }
                    room = room.checked_sub(target.len() as u64).ok_or_else(|| {
                        bad(format!(
                            "the zip archive expands to over the fetch-max-size of {max_size} bytes"
                        ))
                    })?;
                    insert(&mut root, &parts, Draft::Leaf(Node::Symlink(target)), true);
                }
                S_IFCHR | S_IFBLK | S_IFSOCK => {
                    return Err(bad(format!(
                        "file '{shown}' in zip archive has unsupported file type {:o}",
                        mode & S_IFMT
                    )));
                }
                // libarchive reads a fifo as a regular file
                _ => {
                    let exec = mode & 0o100 != 0;
                    let local = archive.get_entry(wayfinder).map_err(zip_err)?;
                    let (start, end) = local.compressed_data_range();
                    let at = if method == rawzip::CompressionMethod::STORE {
                        // members that share bytes would outgrow the limit
                        in_place += end - start;
                        if in_place > spool_len {
                            return Err(bad("the zip archive has overlapping members".into()));
                        }
                        // read in place later, so its size and CRC are checked now
                        let mut stored = inflating(&local, method, &shown)?;
                        io::copy(&mut stored, &mut io::sink()).map_err(read_err)?;
                        Blob::Spool {
                            offset: start,
                            size: end - start,
                            sparse: false,
                        }
                    } else {
                        let mut from = inflating(&local, method, &shown)?;
                        let to = match &mut side {
                            Some(f) => f,
                            None => side.insert(scratch()?),
                        };
                        let size = copy_within(&mut from, to, side_at, room).map_err(read_err)?;
                        let size = size.ok_or_else(|| {
                            bad(format!(
                                "the zip archive expands to over the fetch-max-size of {max_size} bytes"
                            ))
                        })?;
                        room -= size;
                        let at = Blob::Spool {
                            offset: side_at,
                            size,
                            sparse: true,
                        };
                        side_at += size;
                        at
                    };
                    insert(
                        &mut root,
                        &parts,
                        Draft::Leaf(Node::File { at, exec }),
                        true,
                    );
                }
            }
        }
        // SAFETY: see `Spool`.
        let map = unsafe { FileMap::new(&spool, spool_len) };
        Ok((
            Tree {
                src: Source::Spool {
                    spool,
                    sparse: side,
                    map,
                },
                root: Node::Dir(dereference(Draft::finish(root))),
            },
            newest,
        ))
    }

    /// The spool as one regular file, not executable: what `builtins.fetchurl`
    /// downloads (tarball.cc:downloadFile).
    pub fn file(spool: Spool) -> Result<Tree> {
        let Spool(spool) = spool;
        let size = spool
            .metadata()
            .map_err(|e| Error::io("cannot read the spooled download", e))?
            .len();
        Ok(Tree {
            src: Source::Spool {
                spool,
                sparse: None,
                map: None,
            },
            root: Node::File {
                at: Blob::Spool {
                    offset: 0,
                    size,
                    sparse: false,
                },
                exec: false,
            },
        })
    }

    /// The `algo` hash of the bytes of a tree that is one regular file, which
    /// is what names it as a flat fixed output. `None` for any other tree.
    pub fn file_hash(&self, algo: HashAlgo) -> io::Result<Option<Hash>> {
        let Node::File { at, .. } = &self.root else {
            return Ok(None);
        };
        let mut h = Hasher::new(algo);
        io::copy(&mut self.blob(at)?, &mut h)?;
        Ok(Some(h.finish()))
    }

    /// A tree whose files' bytes are in `spool` where `root` says.
    pub fn spooled(spool: File, root: Node) -> Tree {
        Tree {
            src: Source::Spool {
                spool,
                sparse: None,
                map: None,
            },
            root,
        }
    }

    pub fn stored(root: Node, packs: Arc<Packs>) -> Tree {
        Tree {
            src: Source::Packs(packs),
            root,
        }
    }

    /// Every file's blob, once: a hard link shares its target's.
    pub fn files(&self) -> Vec<Blob> {
        fn walk(n: &Node, seen: &mut HashSet<Blob>, out: &mut Vec<Blob>) {
            match n {
                Node::File { at, .. } => {
                    if seen.insert(*at) {
                        out.push(*at);
                    }
                }
                Node::Dir(d) => d.iter().for_each(|(_, c)| walk(c, seen, out)),
                Node::Symlink(_) => {}
            }
        }
        let mut out = Vec::new();
        walk(&self.root, &mut Default::default(), &mut out);
        out
    }

    /// The same tree with every file named by the id of its bytes, which `ids`
    /// holds for every blob [`Tree::files`] gave.
    pub fn with_ids(&self, ids: &HashMap<Blob, Id>) -> Node {
        fn walk(n: &Node, ids: &HashMap<Blob, Id>) -> Node {
            match n {
                Node::File { at, exec } => Node::File {
                    at: Blob::Object {
                        id: ids[at],
                        size: at.size(),
                    },
                    exec: *exec,
                },
                Node::Symlink(t) => Node::Symlink(t.clone()),
                Node::Dir(d) => Node::Dir(
                    d.iter()
                        .map(|(name, c)| (name.clone(), walk(c, ids)))
                        .collect(),
                ),
            }
        }
        walk(&self.root, ids)
    }

    /// A spool member's bytes in the mapping, when the spool is mapped.
    fn mapped(&self, offset: u64, size: u64, sparse: bool) -> Option<&[u8]> {
        let Source::Spool { map: Some(m), .. } = &self.src else {
            return None;
        };
        if sparse {
            return None;
        }
        let b = m.bytes();
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        b.get(start..end)
    }

    /// A spool member's file: no seek, so two threads may read one tree at
    /// once.
    fn spool_source(&self, sparse: bool) -> &File {
        match &self.src {
            Source::Spool {
                sparse: Some(f), ..
            } if sparse => f,
            Source::Spool { spool, .. } => spool,
            Source::Packs(_) => unreachable!("a spool blob in a stored tree"),
        }
    }

    fn object(&self, id: &Id, size: u64) -> io::Result<Vec<u8>> {
        let Source::Packs(packs) = &self.src else {
            unreachable!("an object blob in a spool")
        };
        let bytes = packs.read(id)?;
        if bytes.len() as u64 != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "an object in the input store is not the size its index says",
            ));
        }
        Ok(bytes)
    }

    /// A member's bytes as a reader, for the NAR writer to pull through its
    /// own buffer. A spool member is read a chunk at a time; an object is one
    /// payload, so it is read whole.
    pub fn blob(&self, at: &Blob) -> io::Result<Box<dyn Read + '_>> {
        Ok(match *at {
            Blob::Spool {
                offset,
                size,
                sparse,
            } => match self.mapped(offset, size, sparse) {
                Some(b) => Box::new(b),
                None => Box::new(Bytes {
                    src: self.spool_source(sparse),
                    offset,
                    left: size,
                }),
            },
            Blob::Object { id, size } => Box::new(io::Cursor::new(self.object(&id, size)?)),
        })
    }

    /// The member at the resolved components `at`, without following a symlink.
    fn at(&self, at: &[Vec<u8>]) -> Option<&Node> {
        let mut n = &self.root;
        for name in at {
            let Node::Dir(d) = n else { return None };
            n = find(d, name).ok().map(|i| &d[i].1)?;
        }
        Some(n)
    }

    /// The member at `rel` (`b""` is the tree itself), with symlinks followed
    /// the way the kernel follows them for a path under `/nix/store`;
    /// `follow_last` is false for an `lstat`. A target that leaves the tree is
    /// not resolved: the spool holds no bytes for it.
    pub fn resolve(&self, rel: &[u8], follow_last: bool) -> Option<&Node> {
        let split = |p: &[u8]| -> Vec<Vec<u8>> {
            p.split(|&b| b == b'/')
                .filter(|c| !c.is_empty() && c != b".")
                .map(<[u8]>::to_vec)
                .collect()
        };
        let mut todo = split(rel);
        todo.reverse();
        let mut at: Vec<Vec<u8>> = Vec::new();
        let mut hops = 0;
        while let Some(c) = todo.pop() {
            if c == b".." {
                at.pop()?;
                continue;
            }
            at.push(c);
            if let Some(Node::Symlink(target)) = self.at(&at) {
                if todo.is_empty() && !follow_last {
                    break;
                }
                hops += 1;
                if hops > 32 || target.starts_with(b"/") {
                    return None;
                }
                at.pop();
                let mut parts = split(target);
                parts.reverse();
                todo.extend(parts);
            }
        }
        self.at(&at)
    }

    /// A regular member's whole contents, in one `pread` into one buffer: no
    /// `open`, no copy through a staging buffer, so a read of a member costs
    /// less than a read of the same file under `/nix/store`.
    pub fn read(&self, at: &Blob) -> io::Result<Vec<u8>> {
        let (offset, size, sparse) = match *at {
            Blob::Spool {
                offset,
                size,
                sparse,
            } => (offset, size, sparse),
            Blob::Object { id, size } => return self.object(&id, size),
        };
        if let Some(b) = self.mapped(offset, size, sparse) {
            return Ok(b.to_vec());
        }
        let mut out = vec![0u8; size as usize];
        sysfs::read_exact_at(self.spool_source(sparse), &mut out, offset)
            .map_err(|_| io::Error::other("the spooled tarball is truncated"))?;
        Ok(out)
    }

    /// The NAR of the whole tree. No filter runs, so the walk builds no
    /// `shown` paths.
    pub fn dump(&self, sink: &mut dyn Write) -> io::Result<()> {
        self.write(&self.root, None, sink, &mut |_, _| true)
    }

    /// Writes one regular file's NAR and hashes the payload as the writer reads it.
    pub(crate) fn dump_file(&self, sink: &mut dyn Write, algo: HashAlgo) -> io::Result<Hash> {
        let Node::File { at, exec } = &self.root else {
            return Err(io::Error::other("a flat fixed output is one regular file"));
        };
        let mut file = HashingReader {
            src: self.blob(at)?,
            hash: Hasher::new(algo),
        };
        let mut w = TreeWriter::new(sink);
        w.header()?;
        w.regular(*exec, at.size(), &mut file)?;
        w.flush()?;
        Ok(file.hash.finish())
    }

    /// The NAR of `node`, with `filter` asked about every entry below it under
    /// the path Nix would show (`shown`), as `nar::dump_path` asks.
    pub fn dump_filtered(
        &self,
        node: &Node,
        shown: &Path,
        sink: &mut dyn Write,
        filter: &mut PathFilter<'_>,
    ) -> io::Result<()> {
        self.write(node, Some(shown), sink, filter)
    }

    fn write(
        &self,
        node: &Node,
        shown: Option<&Path>,
        sink: &mut dyn Write,
        filter: &mut PathFilter<'_>,
    ) -> io::Result<()> {
        let mut w = TreeWriter::new(sink);
        w.header()?;
        self.node(node, shown, &mut w, filter, 0)?;
        w.flush()
    }

    /// One node into the writer, in NAR order. The index already holds every
    /// directory's entries sorted by name, so this walk only follows them.
    fn node(
        &self,
        n: &Node,
        shown: Option<&Path>,
        w: &mut TreeWriter<'_>,
        filter: &mut PathFilter<'_>,
        depth: usize,
    ) -> io::Result<()> {
        if depth >= NAR_MAX_DEPTH {
            return Err(io::Error::other(format!(
                "the tarball exceeds the maximum NAR directory depth of {NAR_MAX_DEPTH}"
            )));
        }
        match n {
            Node::File { at, exec } => w.regular(*exec, at.size(), &mut self.blob(at)?),
            Node::Symlink(target) => w.symlink(target),
            Node::Dir(d) => {
                w.dir()?;
                for (name, child) in d {
                    let below = match shown {
                        None => None,
                        Some(p) => {
                            let at = p.join(OsStr::from_bytes(name));
                            if !filter(&at, child.file_type()) {
                                continue;
                            }
                            Some(at)
                        }
                    };
                    w.entry(name)?;
                    self.node(child, below.as_deref(), w, filter, depth + 1)?;
                    w.end_entry()?;
                }
                w.end_dir()
            }
        }
    }
}

/// Serializes a stored index: the NAR hash and size the fetch verified against
/// the lock, so no reader ever hashes the tree again, then the tree with every
/// file named by its object id. Ends with its own checksum.
pub fn encode_index(root: &Node, nar: (&Hash, u64)) -> Vec<u8> {
    let mut e = Vec::with_capacity(1 << 16);
    e.push(INDEX_VERSION);
    put_bytes(&mut e, nar.0.algo.name().as_bytes());
    put_bytes(&mut e, nar.0.bytes());
    put_u64(&mut e, nar.1);
    put_node(&mut e, root);
    e.extend_from_slice(&checksum(&e));
    e
}

/// The tree, NAR hash and NAR size a stored index holds. `None` on anything
/// unexpected, so the caller wipes the entry rather than repairing it.
pub fn decode_index(bytes: &[u8]) -> Option<(Node, Hash, u64)> {
    let body = bytes.len().checked_sub(SUM)?;
    if checksum(&bytes[..body]) != bytes[body..] {
        return None;
    }
    let mut d = Idx {
        b: &bytes[..body],
        i: 0,
    };
    if d.u8()? != INDEX_VERSION {
        return None;
    }
    let algo = HashAlgo::parse(str::from_utf8(&d.bytes()?).ok()?)?;
    let nar_hash = Hash::from_bytes(algo, &d.bytes()?).ok()?;
    let nar_size = d.u64()?;
    let root = get_node(&mut d, 0)?;
    (d.i == body).then_some((root, nar_hash, nar_size))
}

pub fn object_ids(n: &Node, out: &mut impl Extend<Id>) {
    match n {
        Node::File {
            at: Blob::Object { id, .. },
            ..
        } => out.extend([*id]),
        Node::Dir(d) => d.iter().for_each(|(_, c)| object_ids(c, out)),
        Node::File { .. } | Node::Symlink(_) => {}
    }
}

fn put_u64(e: &mut Vec<u8>, mut n: u64) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            e.push(b);
            return;
        }
        e.push(b | 0x80);
    }
}

fn put_bytes(e: &mut Vec<u8>, b: &[u8]) {
    put_u64(e, b.len() as u64);
    e.extend_from_slice(b);
}

fn put_node(e: &mut Vec<u8>, n: &Node) {
    match n {
        Node::Dir(d) => {
            e.push(0);
            put_u64(e, d.len() as u64);
            for (name, child) in d {
                put_bytes(e, name);
                put_node(e, child);
            }
        }
        Node::File { at, exec } => {
            let Blob::Object { id, size } = at else {
                unreachable!("an index is stored once its files are objects")
            };
            e.push(1);
            e.push(u8::from(*exec));
            e.extend_from_slice(id);
            put_u64(e, *size);
        }
        Node::Symlink(t) => {
            e.push(2);
            put_bytes(e, t);
        }
    }
}

struct Idx<'a> {
    b: &'a [u8],
    i: usize,
}

impl Idx<'_> {
    fn u8(&mut self) -> Option<u8> {
        let b = *self.b.get(self.i)?;
        self.i += 1;
        Some(b)
    }

    fn u64(&mut self) -> Option<u64> {
        let mut n = 0u64;
        let mut shift = 0;
        loop {
            let b = self.u8()?;
            if shift == 63 && b > 1 {
                return None;
            }
            n |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(n);
            }
            shift += 7;
        }
    }

    fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = usize::try_from(self.u64()?).ok()?;
        let s = self.b.get(self.i..self.i.checked_add(n)?)?;
        self.i += n;
        Some(s.to_vec())
    }
}

fn get_node(d: &mut Idx<'_>, depth: usize) -> Option<Node> {
    if depth > NAR_MAX_DEPTH {
        return None;
    }
    Some(match d.u8()? {
        0 => {
            let n = usize::try_from(d.u64()?).ok()?;
            if n > d.b.len().saturating_sub(d.i) {
                return None;
            }
            let mut dir = Dir::with_capacity(n);
            for _ in 0..n {
                let name = d.bytes()?;
                dir.push((name, get_node(d, depth + 1)?));
            }
            if dir.windows(2).any(|w| w[0].0 >= w[1].0) {
                return None;
            }
            Node::Dir(dir)
        }
        1 => {
            let flags = d.u8()?;
            if flags > 1 {
                return None;
            }
            let id: Id = d.b.get(d.i..d.i + 32)?.try_into().ok()?;
            d.i += 32;
            Node::File {
                at: Blob::Object { id, size: d.u64()? },
                exec: flags == 1,
            }
        }
        2 => Node::Symlink(d.bytes()?),
        _ => return None,
    })
}

/// What the `GNU.sparse.*` pax records of a member say: the name the member
/// really has, the size it expands to, and its data blocks. `map` is `None` for
/// format 1.0, which holds the map at the head of the member's data instead.
pub(super) struct Sparse {
    name: Option<Vec<u8>>,
    size: u64,
    map: Option<Vec<(u64, u64)>>,
}

fn number(v: &[u8]) -> Option<u64> {
    str::from_utf8(v).ok()?.parse().ok()
}

/// The whole seconds of a member's pax `mtime` record, which libarchive
/// takes over the header's.
fn pax_mtime(entry: &mut tar::Entry<'_, impl Read>) -> Result<Option<u64>> {
    let ext = entry
        .pax_extensions()
        .map_err(|e| Error::io("cannot read the pax records of a tarball member", e))?;
    let mut mtime = None;
    for rec in ext.into_iter().flatten() {
        let rec = rec.map_err(|e| Error::io("cannot read a pax record", e))?;
        if rec.key_bytes() == b"mtime" {
            let secs = rec.value_bytes().split(|&b| b == b'.').next();
            mtime = secs.and_then(number);
        }
    }
    Ok(mtime)
}

/// The name the pax sparse records give the member, else the header's.
pub(super) fn member_name<'a>(
    pax: Option<&'a Sparse>,
    entry: &'a tar::Entry<'_, impl Read>,
) -> Result<Cow<'a, Path>> {
    match pax.and_then(|s| s.name.as_deref()) {
        Some(n) => Ok(Cow::Borrowed(Path::new(OsStr::from_bytes(n)))),
        None => entry
            .path()
            .map_err(|e| Error::io("cannot read a tarball member name", e)),
    }
}

/// The three GNU pax sparse formats (GNU tar, `Sparse Formats`): 0.0 repeats
/// `offset`/`numbytes`, 0.1 holds one `map`, and 1.0 (`major` 1) puts the map in
/// the data. Without these records the member is an ordinary file.
pub(super) fn pax_sparse(entry: &mut tar::Entry<'_, impl Read>) -> Result<Option<Sparse>> {
    let ext = entry
        .pax_extensions()
        .map_err(|e| Error::io("cannot read the pax records of a tarball member", e))?;
    let Some(ext) = ext else { return Ok(None) };
    let (mut name, mut size, mut real, mut major) = (None, None, None, 0);
    let (mut map, mut blocks, mut offset) = (None, Vec::new(), None);
    for rec in ext {
        let rec = rec.map_err(|e| Error::io("cannot read a pax record", e))?;
        let v = rec.value_bytes();
        match rec.key_bytes() {
            b"GNU.sparse.name" => name = Some(v.to_vec()),
            b"GNU.sparse.size" => size = number(v),
            b"GNU.sparse.realsize" => real = number(v),
            b"GNU.sparse.major" => major = number(v).unwrap_or(0),
            b"GNU.sparse.offset" => offset = number(v),
            b"GNU.sparse.numbytes" => match (offset.take(), number(v)) {
                (Some(o), Some(n)) => blocks.push((o, n)),
                _ => return Err(bad("a tarball member has a bad sparse map".into())),
            },
            b"GNU.sparse.map" => {
                let mut it = v.split(|&b| b == b',').map(number);
                let mut got = Vec::new();
                while let Some(o) = it.next() {
                    match (o, it.next().flatten()) {
                        (Some(o), Some(n)) => got.push((o, n)),
                        _ => return Err(bad("a tarball member has a bad sparse map".into())),
                    }
                }
                map = Some(got);
            }
            _ => {}
        }
    }
    if major >= 1 {
        let Some(size) = real else {
            return Err(bad("a sparse tarball member has no 'realsize'".into()));
        };
        return Ok(Some(Sparse {
            name,
            size,
            map: None,
        }));
    }
    let map = match map {
        Some(m) => m,
        None if !blocks.is_empty() => blocks,
        None => return Ok(None),
    };
    let Some(size) = size else {
        return Err(bad("a sparse tarball member has no 'size'".into()));
    };
    Ok(Some(Sparse {
        name,
        size,
        map: Some(map),
    }))
}

/// A sparse member written out whole at `base` in the side file: its data
/// blocks where they belong, and holes for the rest.
pub(super) fn expand(
    entry: &mut tar::Entry<'_, impl Read>,
    pax: Option<Sparse>,
    side: &File,
    base: u64,
) -> io::Result<()> {
    let Some(pax) = pax else {
        // an old-style GNU sparse member: the tar reader expands it itself
        let mut side = side;
        side.seek(SeekFrom::Start(base))?;
        io::copy(entry, &mut side)?;
        return Ok(());
    };
    let size = pax.size;
    let map = match pax.map {
        Some(m) => m,
        None => read_map(entry)?,
    };
    let mut buf = vec![0u8; CHUNK];
    let mut end = 0u64;
    for (at, len) in map {
        if at < end || at.checked_add(len).is_none_or(|e| e > size) {
            return Err(io::Error::other("a sparse map that does not fit the file"));
        }
        end = at + len;
        let mut left = len;
        let mut to = base + at;
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            entry.read_exact(&mut buf[..n])?;
            sysfs::write_all_at(side, &buf[..n], to)?;
            to += n as u64;
            left -= n as u64;
        }
    }
    side.set_len(base + size)
}

const S_IFMT: u32 = 0o170000;
const S_IFSOCK: u32 = 0o140000;
const S_IFLNK: u32 = 0o120000;
const S_IFREG: u32 = 0o100000;
const S_IFBLK: u32 = 0o060000;
const S_IFDIR: u32 = 0o040000;
const S_IFCHR: u32 = 0o020000;

/// Whether the spool holds a zip: libarchive bids on the first local header,
/// or on the end record of an archive with no member.
fn is_zip(spool: &File) -> bool {
    let mut magic = [0u8; 4];
    sysfs::read_exact_at(spool, &mut magic, 0).is_ok()
        && matches!(&magic, b"PK\x03\x04" | b"PK\x05\x06")
}

/// A zip member's bytes as stored, inflated when it is deflated, with the
/// size and CRC the central directory claims checked at the end.
fn inflating<'a, R: rawzip::ReaderAt>(
    local: &rawzip::ZipEntry<'a, R>,
    method: rawzip::CompressionMethod,
    shown: &str,
) -> Result<Box<dyn Read + 'a>> {
    match method {
        rawzip::CompressionMethod::STORE => Ok(Box::new(local.verifying_reader(local.reader()))),
        rawzip::CompressionMethod::DEFLATE => Ok(Box::new(
            local.verifying_reader(flate2::read::DeflateDecoder::new(local.reader())),
        )),
        m => Err(bad(format!(
            "zip member '{shown}' uses compression method {}, which iets does not read",
            m.as_u16()
        ))),
    }
}

/// Copies `from` into `to` at `base` and answers the size, or `None` once it
/// passes `room`.
fn copy_within(from: &mut dyn Read, to: &File, base: u64, room: u64) -> io::Result<Option<u64>> {
    let mut buf = vec![0u8; CHUNK];
    let mut size = 0u64;
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            return Ok(Some(size));
        }
        size += n as u64;
        if size > room {
            return Ok(None);
        }
        sysfs::write_all_at(to, &buf[..n], base + size - n as u64)?;
    }
}

/// The name, the system byte and the compression method of the local header
/// at `offset`. libarchive takes them from there, not from the central
/// directory, and prefers the name of an Info-ZIP Unicode Path field whose
/// checksum fits.
fn zip_local(spool: &File, offset: u64) -> io::Result<(Vec<u8>, u8, rawzip::CompressionMethod)> {
    let mut head = [0u8; 30];
    sysfs::read_exact_at(spool, &mut head, offset)?;
    let len = |at: usize| usize::from(u16::from_le_bytes([head[at], head[at + 1]]));
    let mut rest = vec![0u8; len(26) + len(28)];
    sysfs::read_exact_at(spool, &mut rest, offset + 30)?;
    let extra = rest.split_off(len(26));
    let mut name = rest;
    let mut fields = extra.as_slice();
    while let [id0, id1, n0, n1, tail @ ..] = fields {
        let size = usize::from(u16::from_le_bytes([*n0, *n1]));
        let Some((field, next)) = tail.split_at_checked(size) else {
            break;
        };
        if let ([0x75, 0x70], [1, c0, c1, c2, c3, path @ ..]) = ([*id0, *id1], field)
            && u32::from_le_bytes([*c0, *c1, *c2, *c3]) == crc32fast::hash(&name)
        {
            name = path.to_vec();
        }
        fields = next;
    }
    let method = u16::from_le_bytes([head[8], head[9]]);
    Ok((name, head[5], method.into()))
}

/// ZIP extended timestamps are UTC. The DOS fallback is local civil time,
/// including daylight saving time, as in libarchive.
fn zip_mtime(time: ZipDateTimeKind) -> u64 {
    let secs = match time {
        ZipDateTimeKind::Utc(t) => t.to_unix(),
        ZipDateTimeKind::Local(t) => {
            // SAFETY: Zero initializes the scalar and pointer fields of C's tm.
            let mut tm: libc::tm = unsafe { mem::zeroed() };
            tm.tm_year = i32::from(t.year()) - 1900;
            tm.tm_mon = i32::from(t.month()) - 1;
            tm.tm_mday = i32::from(t.day());
            tm.tm_hour = i32::from(t.hour());
            tm.tm_min = i32::from(t.minute());
            tm.tm_sec = i32::from(t.second());
            tm.tm_isdst = -1;
            #[cfg(not(windows))]
            // SAFETY: mktime receives an initialized, exclusively borrowed tm.
            let secs = unsafe { libc::mktime(&mut tm) } as i64;
            #[cfg(windows)]
            let secs = {
                unsafe extern "C" {
                    fn _mktime64(tm: *mut libc::tm) -> i64;
                }
                // SAFETY: the CRT receives the same initialized tm.
                unsafe { _mktime64(&mut tm) }
            };
            secs
        }
    };
    secs.max(0) as u64
}

/// The map a format 1.0 sparse member holds at the head of its data: decimal
/// numbers on their own lines, padded out to whole 512-byte blocks.
fn read_map(entry: &mut impl Read) -> io::Result<Vec<(u64, u64)>> {
    let mut at = Decimals {
        src: entry,
        buf: [0; 512],
        pos: 512,
    };
    let count = at.next()?;
    let mut map = Vec::new();
    for _ in 0..count {
        map.push((at.next()?, at.next()?));
    }
    Ok(map)
}

struct Decimals<'a, R: Read> {
    src: &'a mut R,
    buf: [u8; 512],
    pos: usize,
}

impl<R: Read> Decimals<'_, R> {
    fn next(&mut self) -> io::Result<u64> {
        let (mut n, mut digits) = (0u64, 0);
        loop {
            if self.pos == self.buf.len() {
                self.src.read_exact(&mut self.buf)?;
                self.pos = 0;
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            if b == b'\n' && digits > 0 {
                return Ok(n);
            }
            let d = u64::from(b.wrapping_sub(b'0'));
            n = match (d < 10)
                .then(|| n.checked_mul(10)?.checked_add(d))
                .flatten()
            {
                Some(n) => n,
                None => return Err(io::Error::other("a bad sparse map in a tarball member")),
            };
            digits += 1;
        }
    }
}

fn link_target(
    entry: &mut tar::Entry<'_, impl Read>,
    parts: &[Vec<u8>],
    what: &str,
) -> Result<Vec<u8>> {
    let target = entry
        .link_name()
        .map_err(|e| Error::io(format!("cannot read a {what} target"), e))?
        .ok_or_else(|| bad(format!("tarball {what} '{}' has no target", show(parts))))?;
    Ok(target.as_os_str().as_bytes().to_vec())
}

/// git-utils.cc:dereferenceSingletonDirectory: one entry, and a directory.
fn dereference(mut root: Dir) -> Dir {
    if root.len() == 1 && matches!(root[0].1, Node::Dir(_)) {
        match root.pop() {
            Some((_, Node::Dir(d))) => d,
            _ => unreachable!("a directory"),
        }
    } else {
        root
    }
}

struct HashingReader<'a> {
    src: Box<dyn Read + 'a>,
    hash: Hasher,
}

impl Read for HashingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.src.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

/// A member's bytes, read by `pread` from where they lie: the spooled archive,
/// or the side file that holds the expanded sparse members. The NAR writer
/// pulls through its own buffer, so no chunk of a member is ever held twice.
struct Bytes<'a> {
    src: &'a File,
    offset: u64,
    left: u64,
}

impl Read for Bytes<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (self.left.min(buf.len() as u64) as usize).min(CHUNK);
        if n == 0 {
            return Ok(0);
        }
        sysfs::read_exact_at(self.src, &mut buf[..n], self.offset)
            .map_err(|_| io::Error::other("the spooled tarball is truncated"))?;
        self.offset += n as u64;
        self.left -= n as u64;
        Ok(n)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rstest::rstest;
    use std::fs;
    use tempfile::tempdir;

    use crate::fetch::http;
    use crate::store::hash::Hasher;
    use crate::store::nar;
    use crate::treestore::pack::{self, PackWriter};

    const DIR: tar::EntryType = tar::EntryType::Directory;
    const REG: tar::EntryType = tar::EntryType::Regular;
    const SYM: tar::EntryType = tar::EntryType::Symlink;
    const HARD: tar::EntryType = tar::EntryType::Link;

    pub(crate) fn tar_gz(entries: &[(&str, tar::EntryType, u32, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, kind, mode, data) in entries {
            let carries = !matches!(*kind, DIR | SYM | HARD);
            let mut h = tar::Header::new_ustar();
            h.set_entry_type(*kind);
            h.set_mode(*mode);
            h.set_size(if carries { data.len() as u64 } else { 0 });
            if *kind == SYM || *kind == HARD {
                h.set_link_name(str::from_utf8(data).unwrap()).unwrap();
            }
            // `set_path` refuses a `..`, which is a member name a tarball may
            // hold; the field is 100 bytes and these names are short
            let raw = &mut h.as_ustar_mut().unwrap().name;
            raw[..name.len()].copy_from_slice(name.as_bytes());
            h.set_cksum();
            let body: &[u8] = if carries { data } else { &[] };
            b.append(&h, body).unwrap();
        }
        let tar = b.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        io::Write::write_all(&mut gz, &tar).unwrap();
        gz.finish().unwrap()
    }

    /// The NAR the spool writes for `bytes`, and the NAR the tree path writes
    /// for the same archive.
    fn both(bytes: Vec<u8>) -> (Result<Vec<u8>>, Result<Vec<u8>>) {
        let plain = http::decompress(bytes.clone()).unwrap();
        let mut spool = Spool::scratch().unwrap();
        spool.write_all(&plain).unwrap();
        let streamed = Tree::index(spool, u64::MAX).and_then(|t| {
            let mut nar = Vec::new();
            t.dump(&mut nar)
                .map_err(|e| Error::io("cannot dump the spool", e))?;
            Ok(nar)
        });

        let dest = tempdir().unwrap();
        let tree = unpack::unpack(plain, dest.path()).and_then(|root| {
            let mut nar = Vec::new();
            nar::dump_path(&root, &mut nar, &mut |_, _| true)
                .map_err(|e| Error::io("cannot dump the tree", e))?;
            Ok(nar)
        });
        (streamed, tree)
    }

    fn same(tag: &str, entries: &[(&str, tar::EntryType, u32, &[u8])]) -> Vec<u8> {
        let (streamed, tree) = both(tar_gz(entries));
        let streamed = streamed.unwrap_or_else(|e| panic!("{tag}: the spool path failed: {e}"));
        let tree = tree.unwrap_or_else(|e| panic!("{tag}: the tree path failed: {e}"));
        assert_eq!(streamed, tree, "{tag}: the two NARs differ");
        streamed
    }

    /// Every rule the git sink applies, both ways, byte for byte.
    // TODO: Windows has no executable bit, so the fixture archives differently. Port with a fixture that has none.
    #[cfg(unix)]
    #[test]
    fn spool_matches_the_tree() {
        let big = vec![b'z'; 70 * 1024];
        same(
            "rules",
            &[
                (
                    "pax_global_header",
                    tar::EntryType::XGlobalHeader,
                    0o644,
                    b"",
                ),
                ("repo-abc/", DIR, 0o755, b""),
                ("repo-abc/flake.nix", REG, 0o644, b"{}\n"),
                ("repo-abc/run", REG, 0o755, b"#!/bin/sh\n"),
                ("repo-abc/empty/", DIR, 0o700, b""),
                ("repo-abc/link", SYM, 0o777, b"flake.nix"),
                ("repo-abc/dup", REG, 0o644, b"first"),
                ("repo-abc/dup", REG, 0o755, b"second"),
                ("repo-abc/same", HARD, 0o644, b"repo-abc/run"),
                ("repo-abc/deep/a/b/c", REG, 0o644, b"nested\n"),
                ("repo-abc/big", REG, 0o644, &big),
            ],
        );
    }

    /// One leading directory is stripped; two top-level entries are not.
    #[test]
    fn spool_matches_the_tree_on_the_top_level() {
        let one = same(
            "single",
            &[("t/", DIR, 0o755, b""), ("t/f", REG, 0o644, b"x")],
        );
        let two = same(
            "double",
            &[
                ("t/", DIR, 0o755, b""),
                ("t/f", REG, 0o644, b"x"),
                ("g", REG, 0o644, b"y"),
            ],
        );
        assert_ne!(one, two);
        same("file-at-top", &[("only", REG, 0o644, b"x")]);
    }

    #[test]
    fn an_empty_archive_is_an_empty_directory() {
        let nar = same("empty", &[]);
        let dest = tempdir().unwrap();
        let mut want = Vec::new();
        nar::dump_path(dest.path(), &mut want, &mut |_, _| true).unwrap();
        assert_eq!(nar, want);
    }

    /// The same errors as the tree path, for the same archives.
    #[rstest]
    #[case("fifo", vec![("dev", tar::EntryType::Fifo, 0o644, &b""[..])], "unsupported file type")]
    #[case("dangling-link", vec![("l", HARD, 0o644, &b"missing"[..])], "hard link")]
    #[case(
        "link-to-dir",
        vec![
            ("d/", DIR, 0o755, &b""[..]),
            ("l", HARD, 0o644, &b"d"[..]),
            ("k", REG, 0o644, &b"x"[..]),
        ],
        "hard link"
    )]
    fn the_errors_match(
        #[case] tag: &str,
        #[case] entries: Vec<(&str, tar::EntryType, u32, &[u8])>,
        #[case] why: &str,
    ) {
        let (streamed, tree) = both(tar_gz(&entries));
        let e = streamed.unwrap_err().to_string();
        assert!(e.contains(why), "{tag}: {e}");
        assert!(tree.is_err(), "the tree path accepted it");
    }

    /// The archives the git sink takes and libarchive's extract flags would
    /// not: a `..` that `CanonPath` applies, a member below a symlink, and a
    /// type flag libarchive gives `AE_IFREG`.
    #[test]
    fn archives_the_git_sink_accepts() {
        let escaped = same(
            "dotdot",
            &[
                ("t/", DIR, 0o755, b""),
                ("t/a", REG, 0o644, b"in"),
                ("t/../../esc", REG, 0o644, b"out"),
            ],
        );
        let want = same(
            "dotdot-want",
            &[
                ("t/", DIR, 0o755, b""),
                ("t/a", REG, 0o644, b"in"),
                ("esc", REG, 0o644, b"out"),
            ],
        );
        assert_eq!(escaped, want, "'..' is applied, not refused");

        let under = same(
            "under-a-symlink",
            &[
                ("t/", DIR, 0o755, b""),
                ("t/s", SYM, 0o777, b"/etc"),
                ("t/s/f", REG, 0o644, b"x"),
            ],
        );
        let want = same(
            "under-a-symlink-want",
            &[("t/", DIR, 0o755, b""), ("t/s/f", REG, 0o644, b"x")],
        );
        assert_eq!(under, want, "the symlink becomes the directory");

        let unknown = same(
            "unknown-type-flag",
            &[
                ("t/", DIR, 0o755, b""),
                ("t/f", tar::EntryType::new(b'Z'), 0o644, b"hello"),
            ],
        );
        let want = same(
            "unknown-type-flag-want",
            &[("t/", DIR, 0o755, b""), ("t/f", REG, 0o644, b"hello")],
        );
        assert_eq!(unknown, want, "an unknown type flag is a regular file");
    }

    /// The tree as the store keeps it: its files as objects in a pack under
    /// `dir`, and the index naming them.
    fn stored(dir: &Path, tree: &Tree) -> (Tree, Vec<u8>) {
        let mut w = PackWriter::new(dir).unwrap();
        let mut ids = HashMap::new();
        for at in tree.files() {
            let bytes = tree.read(&at).unwrap();
            let id = pack::id_of(&bytes);
            w.add(id, &bytes).unwrap();
            ids.insert(at, id);
        }
        let root = tree.with_ids(&ids);
        w.finish().unwrap();
        let mut h = Hasher::new(HashAlgo::Sha256);
        tree.dump(&mut h).unwrap();
        let (size, hash) = (h.bytes_written(), h.finish());
        let index = encode_index(&root, (&hash, size));
        let packs = Arc::new(Packs::open(dir));
        (Tree::stored(root, packs), index)
    }

    #[test]
    fn the_newest_member_dates_the_archive() {
        let mut b = tar::Builder::new(Vec::new());
        for (name, mtime) in [("top/a", 5), ("top/b", 9), ("top/c", 7)] {
            let mut h = tar::Header::new_ustar();
            h.set_size(0);
            h.set_mtime(mtime);
            b.append_data(&mut h, name, &b""[..]).unwrap();
        }
        let mut spool = Spool::scratch().unwrap();
        spool.write_all(&b.into_inner().unwrap()).unwrap();
        assert_eq!(Tree::index_dated(spool, u64::MAX).unwrap().1, 9);
    }

    #[test]
    fn a_pax_mtime_dates_its_member() {
        let mut spool = Spool::scratch().unwrap();
        spool
            .write_all(&pax_tar(&[("mtime", "9.5".into())], "top/a", b""))
            .unwrap();
        assert_eq!(Tree::index_dated(spool, u64::MAX).unwrap().1, 9);
    }

    fn spooled(entries: &[(&str, tar::EntryType, u32, &[u8])]) -> Tree {
        let plain = http::decompress(tar_gz(entries)).unwrap();
        let mut spool = Spool::scratch().unwrap();
        spool.write_all(&plain).unwrap();
        Tree::index(spool, u64::MAX).unwrap()
    }

    #[test]
    fn a_flat_executable_keeps_its_mode_in_the_nar() {
        let mut tree = spooled(&[("script", REG, 0o755, b"#!/bin/sh\n")]);
        tree.root = tree.resolve(b"script", false).and_then(Node::copy).unwrap();
        assert!(matches!(tree.root, Node::File { exec: true, .. }));
        let (mut got, mut want) = (Vec::new(), Vec::new());
        let flat = tree.dump_file(&mut got, HashAlgo::Sha512).unwrap();
        tree.dump(&mut want).unwrap();
        assert_eq!(got, want);
        assert_eq!(Some(flat), tree.file_hash(HashAlgo::Sha512).unwrap());
    }

    /// A stored tree is the tree that was fetched: the same NAR, member for
    /// member, and the same answers to a read. Two members with one content
    /// are one object.
    #[test]
    fn a_stored_tree_dumps_the_spools_nar() {
        let dir = tempdir().unwrap();
        let long = vec![b'z'; 10_000];
        let tree = spooled(&[
            ("t/", DIR, 0o755, b""),
            ("t/a", REG, 0o644, b"same"),
            ("t/sub/", DIR, 0o755, b""),
            ("t/sub/b", REG, 0o755, b"same"),
            ("t/sub/long", REG, 0o644, &long),
            ("t/empty", REG, 0o644, b""),
            ("t/l", SYM, 0o777, b"sub/b"),
        ]);
        let (back, index) = stored(dir.path(), &tree);
        let (mut want, mut got) = (Vec::new(), Vec::new());
        tree.dump(&mut want).unwrap();
        back.dump(&mut got).unwrap();
        assert_eq!(got, want);
        let Some(Node::File { at, .. }) = back.resolve(b"l", true) else {
            panic!("the symlink resolves to a file")
        };
        assert_eq!(back.read(at).unwrap(), b"same");
        let mut ids = HashSet::new();
        let (root, _, _) = decode_index(&index).expect("the index decodes");
        object_ids(&root, &mut ids);
        assert_eq!(
            ids.len(),
            3,
            "\"same\" twice, the long file and the empty one"
        );
    }

    #[test]
    fn index_sizes_must_fit_u64() {
        let mut body = vec![INDEX_VERSION, 6];
        body.extend_from_slice(b"sha256");
        body.push(32);
        body.extend_from_slice(&[0; 32]);
        body.extend_from_slice(&[0xff; 9]);
        let last = body.len();
        body.extend_from_slice(&[1, 0, 0]); // size u64::MAX, empty directory
        for (byte, expected) in [(1, Some(u64::MAX)), (2, None), (0x80, None)] {
            body[last] = byte;
            let bytes = [body.as_slice(), &checksum(&body)].concat();
            assert_eq!(decode_index(&bytes).map(|(_, _, size)| size), expected);
        }
    }

    /// No byte of a stored index is believed on its own: one flipped byte is a
    /// miss, never a crash and never a tree that is not the one stored.
    #[test]
    fn a_changed_index_byte_is_a_miss() {
        let dir = tempdir().unwrap();
        let tree = spooled(&[
            ("t/", DIR, 0o755, b""),
            ("t/f", REG, 0o644, b"x"),
            ("t/l", SYM, 0o777, b"f"),
        ]);
        let (_, good) = stored(dir.path(), &tree);
        assert!(decode_index(&good).is_some());
        for i in 0..good.len() {
            let mut broken = good.clone();
            broken[i] ^= 0xff;
            assert!(decode_index(&broken).is_none(), "byte {i} was believed");
        }
    }

    /// A hard link fills a name no member claimed, and it may name a link whose
    /// own name sorts before it (git-utils.cc:1352).
    #[test]
    fn a_hard_link_never_replaces_a_member() {
        let later = same(
            "link-then-member",
            &[
                ("t/", DIR, 0o755, b""),
                ("t/f", REG, 0o644, b"first"),
                ("t/h", HARD, 0o644, b"t/f"),
                ("t/h", REG, 0o644, b"second"),
            ],
        );
        let want = same(
            "link-then-member-want",
            &[
                ("t/", DIR, 0o755, b""),
                ("t/f", REG, 0o644, b"first"),
                ("t/h", REG, 0o644, b"second"),
            ],
        );
        assert_eq!(later, want, "the member after the link must win");

        let chain = same(
            "link-to-a-later-link",
            &[
                ("t/", DIR, 0o755, b""),
                ("t/f", REG, 0o644, b"x"),
                ("t/h2", HARD, 0o644, b"t/h1"),
                ("t/h1", HARD, 0o644, b"t/f"),
            ],
        );
        let want = same(
            "link-to-a-later-link-want",
            &[
                ("t/", DIR, 0o755, b""),
                ("t/f", REG, 0o644, b"x"),
                ("t/h1", REG, 0o644, b"x"),
                ("t/h2", REG, 0o644, b"x"),
            ],
        );
        assert_eq!(chain, want, "a link to a link that comes later");
    }

    /// One pax local extended header and the member it belongs to.
    fn pax_tar(records: &[(&str, String)], name: &str, data: &[u8]) -> Vec<u8> {
        let one = |key: &str, value: &str| {
            let body = format!(" {key}={value}\n");
            let mut len = body.len() + 1;
            loop {
                let rec = format!("{len}{body}");
                if rec.len() == len {
                    return rec;
                }
                len = rec.len();
            }
        };
        let recs: String = records.iter().map(|(k, v)| one(k, v)).collect();
        let mut b = tar::Builder::new(Vec::new());
        for (kind, name, body) in [
            (tar::EntryType::XHeader, "PaxHeaders/x", recs.as_bytes()),
            (REG, name, data),
        ] {
            let mut h = tar::Header::new_ustar();
            h.set_entry_type(kind);
            h.set_mode(0o644);
            h.set_size(body.len() as u64);
            b.append_data(&mut h, name, body).unwrap();
        }
        b.into_inner().unwrap()
    }

    /// 4096 zeros, `abcd`, 4092 zeros: one hole, one block and one hole.
    fn holey() -> Vec<u8> {
        let mut want = vec![0u8; 8192];
        want[4096..4100].copy_from_slice(b"abcd");
        want
    }

    /// GNU tar's three pax sparse formats give the file the archive describes,
    /// under the name its records name, and not the condensed bytes.
    #[test]
    fn pax_sparse_members_are_expanded() {
        fn n(k: &str, v: u64) -> (&str, String) {
            (k, v.to_string())
        }
        let mut one_zero = b"1\n4096\n4\n".to_vec();
        one_zero.resize(512, 0);
        one_zero.extend_from_slice(b"abcd");
        for (tag, records, name, data) in [
            (
                "v0.0",
                vec![
                    n("GNU.sparse.size", 8192),
                    n("GNU.sparse.numblocks", 1),
                    n("GNU.sparse.offset", 4096),
                    n("GNU.sparse.numbytes", 4),
                ],
                "top/sparse",
                b"abcd".to_vec(),
            ),
            (
                "v0.1",
                vec![
                    n("GNU.sparse.size", 8192),
                    n("GNU.sparse.numblocks", 1),
                    ("GNU.sparse.name", "top/sparse".into()),
                    ("GNU.sparse.map", "4096,4".into()),
                ],
                "top/GNUSparseFile.1/sparse",
                b"abcd".to_vec(),
            ),
            (
                "v1.0",
                vec![
                    n("GNU.sparse.major", 1),
                    n("GNU.sparse.minor", 0),
                    ("GNU.sparse.name", "top/sparse".into()),
                    n("GNU.sparse.realsize", 8192),
                ],
                "top/GNUSparseFile.1/sparse",
                one_zero.clone(),
            ),
        ] {
            let (streamed, tree) = both(pax_tar(&records, name, &data));
            let streamed = streamed.unwrap_or_else(|e| panic!("{tag}: {e}"));
            assert_eq!(streamed, tree.unwrap(), "{tag}: the two NARs differ");
            let want = same(
                &format!("{tag}-plain"),
                &[
                    ("top/", DIR, 0o755, b""),
                    ("top/sparse", REG, 0o644, &holey()),
                ],
            );
            assert_eq!(streamed, want, "{tag}: not the file the records describe");
        }
    }

    /// A member that expands past `fetch-max-size` is refused before it is
    /// written: the archive is small, the file it claims is not.
    #[test]
    fn a_sparse_member_counts_against_the_size_limit() {
        let bomb = pax_tar(
            &[
                ("GNU.sparse.major", "1".into()),
                ("GNU.sparse.minor", "0".into()),
                ("GNU.sparse.name", "top/hole".into()),
                ("GNU.sparse.realsize", (1u64 << 40).to_string()),
            ],
            "top/GNUSparseFile.1/hole",
            &{
                let mut d = b"0\n".to_vec();
                d.resize(512, 0);
                d
            },
        );
        assert!(bomb.len() < 4096, "the archive is small: {}", bomb.len());
        let mut spool = Spool::scratch().unwrap();
        spool.write_all(&bomb).unwrap();
        let e = Tree::index(spool, 1 << 20).unwrap_err().to_string();
        assert!(e.contains("fetch-max-size"), "{e}");
    }

    /// Each hard link is read and hashed again, so it costs its size too.
    #[test]
    fn hard_links_count_against_the_budget() {
        let big = vec![b'x'; 64 << 10];
        let mut entries = vec![("f", REG, 0o644, &big[..])];
        let names: Vec<String> = (0..32).map(|i| format!("l{i}")).collect();
        entries.extend(names.iter().map(|n| (n.as_str(), HARD, 0o644, &b"f"[..])));
        let tar = http::decompress(tar_gz(&entries)).unwrap();
        let mut spool = Spool::scratch().unwrap();
        spool.write_all(&tar).unwrap();
        let e = Tree::index(spool, 1 << 20).unwrap_err().to_string();
        assert!(e.contains("fetch-max-size"), "{e}");
    }

    /// A hard link to a symlink copies its target.
    #[test]
    fn hard_links_to_a_symlink_count_against_the_budget() {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(SYM);
        h.set_size(0);
        h.set_mode(0o777);
        b.append_link(&mut h, "s", "x".repeat(60_000)).unwrap();
        for i in 0..32 {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(HARD);
            h.set_size(0);
            h.set_mode(0o644);
            b.append_link(&mut h, format!("l{i}"), "s").unwrap();
        }
        let mut spool = Spool::scratch().unwrap();
        spool.write_all(&b.into_inner().unwrap()).unwrap();
        let e = Tree::index(spool, 1 << 20).unwrap_err().to_string();
        assert!(e.contains("fetch-max-size"), "{e}");
    }

    /// A link whose name a member already holds is dropped, so it costs
    /// nothing.
    #[test]
    fn a_dropped_hard_link_costs_nothing() {
        let big = vec![b'x'; 300 << 10];
        let tar = http::decompress(tar_gz(&[
            ("f", REG, 0o644, &big[..]),
            ("a", HARD, 0o644, b"f"),
            ("b", HARD, 0o644, b"f"),
            ("c", HARD, 0o644, b"f"),
            ("a", REG, 0o644, b"a"),
            ("b", REG, 0o644, b"b"),
            ("c", REG, 0o644, b"c"),
        ]))
        .unwrap();
        let mut spool = Spool::scratch().unwrap();
        spool.write_all(&tar).unwrap();
        Tree::index(spool, 1 << 20).unwrap();
    }

    #[test]
    fn a_member_nested_too_deep_is_refused() {
        let deep = vec!["d"; NAR_MAX_DEPTH + 1].join("/");
        let tar = pax_tar(&[("path", deep)], "x", b"x");
        let mut spool = Spool::scratch().unwrap();
        spool.write_all(&tar).unwrap();
        let e = Tree::index(spool, u64::MAX).unwrap_err().to_string();
        assert!(e.contains("nested deeper"), "{e}");
    }

    /// The fixture whose `narHash` a lock file records, hashed out of the spool.
    // TODO: Windows has no executable bit, so the fixture archives differently. Port with a fixture that has none.
    #[cfg(unix)]
    #[test]
    fn nar_hash_of_the_fixture() {
        let bytes = fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .join("tests/data/tarball/tree.tar.gz"),
        )
        .unwrap();
        let (streamed, tree) = both(bytes);
        let streamed = streamed.unwrap();
        assert_eq!(streamed, tree.unwrap());
        let want = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .join("tests/data/tarball/narHash"),
        )
        .unwrap();
        let mut h = Hasher::new(HashAlgo::Sha256);
        h.write_all(&streamed).unwrap();
        assert_eq!(h.finish().to_sri(), want.trim());
    }

    /// A zip of `(name, mode, data, deflate)` entries. `mode` is the Unix mode
    /// of a member made on Unix, or `None` for one made on MS-DOS. A symlink's
    /// data is its target.
    fn zip_of(entries: &[(&str, Option<u32>, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut w = rawzip::ZipArchiveWriter::new(&mut out);
        for (name, mode, data, deflate) in entries {
            if name.ends_with('/') {
                let mut d = w.new_dir(*name);
                if let Some(m) = mode {
                    d = d.unix_permissions(*m);
                }
                d.create().unwrap();
                continue;
            }
            let method = if *deflate {
                rawzip::CompressionMethod::DEFLATE
            } else {
                rawzip::CompressionMethod::STORE
            };
            let mut f = w.new_file(*name).compression_method(method);
            if let Some(m) = mode {
                f = f.unix_permissions(*m);
            }
            let (mut entry, config) = f.start().unwrap();
            let desc = if *deflate {
                let enc =
                    flate2::write::DeflateEncoder::new(&mut entry, flate2::Compression::fast());
                let mut wr = config.wrap(enc);
                wr.write_all(data).unwrap();
                let (enc, desc) = wr.finish().unwrap();
                enc.finish().unwrap();
                desc
            } else {
                let mut wr = config.wrap(&mut entry);
                wr.write_all(data).unwrap();
                wr.finish().unwrap().1
            };
            entry.finish(desc).unwrap();
        }
        w.finish().unwrap();
        out
    }

    /// The NAR the spool writes for the plain archive `bytes`.
    fn spool_nar(bytes: &[u8], max_size: u64) -> Result<Vec<u8>> {
        let mut spool = Spool::scratch().unwrap();
        spool.write_all(bytes).unwrap();
        let t = Tree::index(spool, max_size)?;
        let mut nar = Vec::new();
        t.dump(&mut nar)
            .map_err(|e| Error::io("cannot dump the spool", e))?;
        Ok(nar)
    }

    /// Covers the modes, a deflated symlink, a deflated and a stored member,
    /// an implied parent, an empty directory, a repeated member, and the
    /// single top-level directory that is stripped.
    #[test]
    fn a_zip_hashes_as_the_tar_of_the_same_tree() {
        let big = vec![b'z'; 70 * 1024];
        let zip = zip_of(&[
            ("t/", Some(0o40755), b"", false),
            ("t/run", Some(0o100755), b"#!/bin/sh\n", false),
            ("t/plain", Some(0o100644), b"first", true),
            ("t/empty/", Some(0o40755), b"", false),
            ("t/link", Some(0o120777), b"plain", true),
            ("t/big", Some(0o100644), &big, true),
            ("t/sub/deep.txt", Some(0o100644), b"d", false),
            ("t/plain", Some(0o100644), b"second", false),
        ]);
        let tar = tar_gz(&[
            ("t/", DIR, 0o755, b""),
            ("t/run", REG, 0o755, b"#!/bin/sh\n"),
            ("t/empty/", DIR, 0o755, b""),
            ("t/link", SYM, 0o777, b"plain"),
            ("t/big", REG, 0o644, &big),
            ("t/sub/deep.txt", REG, 0o644, b"d"),
            ("t/plain", REG, 0o644, b"second"),
        ]);
        let want = spool_nar(&http::decompress(tar).unwrap(), u64::MAX).unwrap();
        assert_eq!(spool_nar(&zip, u64::MAX).unwrap(), want);
    }

    /// A member made on MS-DOS has no mode of its own, so it is never
    /// executable. A backslash separates in a name without a slash when the
    /// system byte of the local header is zero, which it is on Unix too.
    #[rstest]
    #[case::msdos(None)]
    #[case::unix(Some(0o100644))]
    fn a_backslash_separates_in_a_name_without_a_slash(#[case] mode: Option<u32>) {
        let zip = zip_of(&[("d\\b.txt", mode, b"x", true), ("d/c", mode, b"y", false)]);
        let tar = tar_gz(&[("d/b.txt", REG, 0o644, b"x"), ("d/c", REG, 0o644, b"y")]);
        let want = spool_nar(&http::decompress(tar).unwrap(), u64::MAX).unwrap();
        assert_eq!(spool_nar(&zip, u64::MAX).unwrap(), want);
    }

    #[test]
    fn a_zip_that_inflates_past_the_fetch_max_size_is_refused() {
        let zip = zip_of(&[("big", Some(0o100644), &vec![0u8; 300 * 1024], true)]);
        let e = spool_nar(&zip, zip.len() as u64 + 100 * 1024).unwrap_err();
        assert!(e.to_string().contains("fetch-max-size"), "{e}");
    }

    #[test]
    fn a_member_the_directory_names_twice_has_its_first_name() {
        let one = zip_of(&[("p/x", Some(0o100644), b"data", false)]);
        let dir = one.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        let end = one.windows(4).position(|w| w == b"PK\x05\x06").unwrap();
        let entry = &one[dir..end];
        let mut again = entry.to_vec();
        let name = again.windows(3).position(|w| w == b"p/x").unwrap();
        again[name + 2] = b'y';
        let mut tail = one[end..].to_vec();
        tail[8..10].copy_from_slice(&2u16.to_le_bytes());
        tail[10..12].copy_from_slice(&2u16.to_le_bytes());
        tail[12..16].copy_from_slice(&(2 * entry.len() as u32).to_le_bytes());
        let twice = [&one[..end], &again, &tail].concat();
        assert_eq!(
            spool_nar(&twice, u64::MAX).unwrap(),
            spool_nar(&one, u64::MAX).unwrap()
        );
    }

    /// libarchive reads members in the order of the file, so the later one
    /// replaces the earlier whatever the directory says.
    #[test]
    fn a_repeated_member_is_the_later_one_in_the_file() {
        let zip = zip_of(&[
            ("f", Some(0o100644), b"old", false),
            ("f", Some(0o100644), b"new", false),
        ]);
        let at =
            |sig: &[u8], from: usize| from + zip[from..].windows(4).position(|w| w == sig).unwrap();
        let first = at(b"PK\x01\x02", 0);
        let second = at(b"PK\x01\x02", first + 4);
        let end = at(b"PK\x05\x06", second);
        let swapped = [
            &zip[..first],
            &zip[second..end],
            &zip[first..second],
            &zip[end..],
        ]
        .concat();
        let want = zip_of(&[("f", Some(0o100644), b"new", false)]);
        assert_eq!(
            spool_nar(&swapped, u64::MAX).unwrap(),
            spool_nar(&want, u64::MAX).unwrap()
        );
    }

    /// A zip of the one member `p/loc`, with `extra` in its local header.
    fn zip_with_extra(extra: &[u8]) -> Vec<u8> {
        let mut zip = zip_of(&[("p/loc", Some(0o100644), b"data", false)]);
        zip[28..30].copy_from_slice(&(extra.len() as u16).to_le_bytes());
        zip.splice(35..35, extra.iter().copied());
        let end = zip.windows(4).rposition(|w| w == b"PK\x05\x06").unwrap();
        let dir = u32::from_le_bytes(zip[end + 16..end + 20].try_into().unwrap());
        zip[end + 16..end + 20].copy_from_slice(&(dir + extra.len() as u32).to_le_bytes());
        zip
    }

    #[test]
    fn a_member_has_the_name_of_its_local_header() {
        let named = |name: &str| {
            spool_nar(&zip_of(&[(name, Some(0o100644), b"data", false)]), u64::MAX).unwrap()
        };
        let mut zip = zip_with_extra(b"");
        let dir = zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        let at = dir + zip[dir..].windows(5).position(|w| w == b"p/loc").unwrap();
        zip[at..at + 5].copy_from_slice(b"p/cen");
        assert_eq!(spool_nar(&zip, u64::MAX).unwrap(), named("p/loc"));

        let unicode = |crc: u32| {
            let mut field = vec![0x75, 0x70, 10, 0, 1];
            field.extend(crc.to_le_bytes());
            field.extend(b"p/uni");
            spool_nar(&zip_with_extra(&field), u64::MAX).unwrap()
        };
        assert_eq!(unicode(crc32fast::hash(b"p/loc")), named("p/uni"));
        assert_eq!(unicode(1), named("p/loc"));
    }

    #[test]
    fn a_member_is_packed_as_its_local_header_says() {
        let data = [b'a'; 40];
        let stored = zip_of(&[("f", Some(0o100644), &data, false)]);
        for deflate in [false, true] {
            let mut zip = zip_of(&[("f", Some(0o100644), &data, deflate)]);
            let dir = zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
            zip[dir + 10] ^= 8;
            assert_eq!(
                spool_nar(&zip, u64::MAX).unwrap(),
                spool_nar(&stored, u64::MAX).unwrap()
            );
        }
    }

    /// A stored member inside another one would be counted twice in the
    /// tree but once in the download.
    #[test]
    fn stored_members_that_overlap_are_refused() {
        let at = |zip: &[u8], sig: &[u8]| zip.windows(4).rposition(|w| w == sig).unwrap();
        let inner = zip_of(&[("b", Some(0o100644), &[0u8; 1000], false)]);
        let (dir, end) = (at(&inner, b"PK\x01\x02"), at(&inner, b"PK\x05\x06"));
        let outer = zip_of(&[("a", Some(0o100644), &inner[..dir], false)]);
        let mut entry = inner[dir..end].to_vec();
        entry[42..46].copy_from_slice(&31u32.to_le_bytes());
        let end = at(&outer, b"PK\x05\x06");
        let mut tail = outer[end..].to_vec();
        let size = u32::from_le_bytes(tail[12..16].try_into().unwrap());
        tail[8..10].copy_from_slice(&2u16.to_le_bytes());
        tail[10..12].copy_from_slice(&2u16.to_le_bytes());
        tail[12..16].copy_from_slice(&(size + entry.len() as u32).to_le_bytes());
        let zip = [&outer[..end], &entry, &tail].concat();
        let e = spool_nar(&zip, u64::MAX).unwrap_err();
        assert!(e.to_string().contains("overlapping members"), "{e}");
    }

    #[test]
    fn a_damaged_stored_member_is_an_error() {
        let mut zip = zip_of(&[("f", Some(0o100644), b"stored bytes", false)]);
        let at = zip.windows(6).position(|w| w == b"stored").unwrap();
        zip[at] ^= 1;
        assert!(spool_nar(&zip, u64::MAX).is_err());
    }

    #[test]
    fn a_zip_device_member_is_an_error() {
        let zip = zip_of(&[("dev", Some(0o20644), b"", false)]);
        let e = spool_nar(&zip, u64::MAX).unwrap_err();
        assert!(e.to_string().contains("unsupported file type"), "{e}");
    }

    #[test]
    fn a_zip_member_of_another_method_is_an_error() {
        let mut out = Vec::new();
        let mut w = rawzip::ZipArchiveWriter::new(&mut out);
        let (mut entry, config) = w
            .new_file("x")
            .compression_method(rawzip::CompressionMethod::BZIP2)
            .start()
            .unwrap();
        let mut wr = config.wrap(&mut entry);
        wr.write_all(b"BZh9").unwrap();
        let (_, desc) = wr.finish().unwrap();
        entry.finish(desc).unwrap();
        w.finish().unwrap();
        let e = spool_nar(&out, u64::MAX).unwrap_err();
        assert!(e.to_string().contains("compression method 12"), "{e}");
    }
}
