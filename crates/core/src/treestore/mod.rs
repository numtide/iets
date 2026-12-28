//! The local content-addressed tree store: where a fetched tree lives instead
//! of `/nix/store`.
//!
//! Two different things are called a store in iets. `crate::remote` is a Nix
//! store reached over a protocol, with its trust model. This is the other one:
//! content we own on local disk, under `crate::cachefs`'s rules — a version
//! file, one writer at a time, an atomic rename into place, a TTL sweep
//! (docs/explanation/caching.md) — like the IR cache and the tracing store. `cachefs` does
//! not know about this module; this module is one of its users.
//!
//! Put a tree in, get a store path. Read bytes back for evaluation. Stream a
//! NAR out for an upload. Nothing else.
//!
//! **The store is fixed-output only, and that is what makes it safe in user
//! space.** [`put`] takes the hash the caller already knows — a lock entry's
//! `narHash`, or the `sha256` of a `fetchurl` — and has no form without it, so
//! the content verifies itself: no signature, no trusted builder, no daemon. An
//! entry's name *is* its content address, which is why a reader never re-hashes
//! and why two processes can share one entry.
//!
//! `crate::source` fetches a `github`/`gitlab`/`sourcehut`/`tarball` input as
//! one decompressed tar and indexes it (`crate::fetch::spool`).
//! `builtins.fetchurl` downloads one file and stores it as a tree of one
//! regular file. The store keeps the index as
//! `$XDG_CACHE_HOME/iets/inputs/<store path base name>`, with every file named
//! by the blake3 of its bytes, and the bytes themselves in `inputs/packs/`
//! (`pack`), where a file that two inputs share is stored once. Evaluation
//! reads the input straight out of the packs: `import`, `readFile`,
//! `readDir`, `pathExists`, `readFileType`, `hashFile`, `builtins.path`,
//! `filterSource` and string coercion all answer from them. Evaluation of a
//! flake with fetched inputs needs no daemon and writes to no store. A build
//! uploads the tree from the same packs when its target store lacks it
//! (`remote::plan`).

pub mod pack;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use std::{fs, io, result, str, thread};

use crate::cachefs;
use crate::error::Result;
use crate::eval::Evaluator;
use crate::fetch::spool::{self, Blob, Node, Tree};
use crate::session::Session;
use crate::store::hash::{Hash, HashAlgo, Hasher};
use crate::store::nar::{FileType, PathFilter};
use crate::store::path::{IngestionMethod, StorePath, make_fixed_output_path};
use crate::sys::errno;
use crate::trace::{Obs, Trace};
use std::cmp::Reverse;
use std::sync::atomic::Ordering::{self, Relaxed};

/// The store path a tree with this NAR hash has. The one naming site for a
/// tree the store holds: `fetchTree`, `fetchTarball` and a copied source all
/// ask here, so a stored entry's name and an evaluated store path cannot
/// disagree.
pub fn store_path(name: &str, nar_hash: &Hash) -> Result<StorePath> {
    make_fixed_output_path(IngestionMethod::Recursive, nar_hash, name, &BTreeSet::new())
        .map_err(Into::into)
}

/// The store path a flat file whose bytes hash to `hash` has: the naming site
/// for a `fetchurl` download, as [`store_path`] is for a tree.
pub fn file_path(name: &str, hash: &Hash) -> Result<StorePath> {
    make_fixed_output_path(IngestionMethod::Flat, hash, name, &BTreeSet::new()).map_err(Into::into)
}

/// One tree the store holds: its content, and the NAR hash and size that were
/// verified against the caller's expectation before it was named.
#[derive(Debug)]
pub struct StoredTree {
    tree: Tree,
    nar_hash: Hash,
    nar_size: u64,
    /// The read set that last recorded this tree. Independent evaluators can
    /// share the tree through a session. Interleaved recorders may each see a
    /// tree more than once, and `Trace::take` deduplicates those observations.
    recorded_by: AtomicU64,
}

impl StoredTree {
    fn new(tree: Tree, nar_hash: Hash, nar_size: u64) -> StoredTree {
        StoredTree {
            tree,
            nar_hash,
            nar_size,
            recorded_by: AtomicU64::new(0),
        }
    }

    pub fn nar_hash(&self) -> Hash {
        self.nar_hash
    }

    pub fn nar_size(&self) -> u64 {
        self.nar_size
    }

    /// The type of the member at `rel` (`b""` is the tree itself), with
    /// symlinks followed as the kernel follows them under `/nix/store`;
    /// `follow` is false for an `lstat`.
    pub fn stat(&self, rel: &[u8], follow: bool) -> Option<FileType> {
        self.tree.resolve(rel, follow).map(Node::file_type)
    }

    /// A directory's entries, in NAR order. `ENOTDIR` for anything else.
    pub fn list(&self, rel: &[u8]) -> io::Result<Vec<(Vec<u8>, FileType)>> {
        match self.tree.resolve(rel, true) {
            Some(Node::Dir(d)) => Ok(d
                .iter()
                .map(|(n, child)| (n.clone(), child.file_type()))
                .collect()),
            Some(_) => Err(errno::not_a_directory()),
            None => Err(errno::not_found()),
        }
    }

    /// A regular member's whole contents, in one `pread` into one buffer: no
    /// `open`, no copy through a staging buffer, so a read of a member costs
    /// less than a read of the same file under `/nix/store`. `EISDIR` for a
    /// member that is not a regular file.
    pub fn read(&self, rel: &[u8]) -> io::Result<Vec<u8>> {
        self.read_traced(rel, &Trace::default())
    }

    pub(crate) fn read_traced(&self, rel: &[u8], trace: &Trace) -> io::Result<Vec<u8>> {
        match self.tree.resolve(rel, true) {
            Some(Node::File { at, .. }) => self.tree.read_traced(at, trace),
            Some(_) => Err(errno::is_a_directory()),
            None => Err(errno::not_found()),
        }
    }

    /// The NAR of the member at `rel`, with `filter` asked about every entry
    /// below it under the path Nix would show (`shown`), as
    /// `nar::dump_path` asks. This is what an upload streams.
    pub fn dump(
        &self,
        rel: &[u8],
        shown: &Path,
        sink: &mut dyn io::Write,
        filter: &mut PathFilter<'_>,
    ) -> io::Result<()> {
        self.dump_traced(rel, shown, sink, filter, &Trace::default())
    }

    pub(crate) fn dump_traced(
        &self,
        rel: &[u8],
        shown: &Path,
        sink: &mut dyn io::Write,
        filter: &mut PathFilter<'_>,
        trace: &Trace,
    ) -> io::Result<()> {
        let node = self.tree.resolve(rel, true).ok_or_else(errno::not_found)?;
        self.tree
            .dump_traced(node, Some(shown), sink, filter, trace)
    }
}

/// `--cache-dir DIR`, else `IETS_CACHE_DIR`, else `$XDG_CACHE_HOME/iets`,
/// else `~/.cache/iets`; the entries live in its `inputs/` subdirectory.
/// `None` when no home is known.
pub fn locate(override_dir: Option<&str>) -> Option<PathBuf> {
    Some(cachefs::root(override_dir)?.join("inputs"))
}

/// The store of one run: where it lives, the trees it opened, and what
/// opening them cost. The session owns it (`crate::session`).
#[derive(Default)]
pub struct Store {
    root: OnceLock<Option<PathBuf>>,
    packs: OnceLock<Option<Arc<pack::Packs>>>,
    // A prospective listing may lose its descriptor budget and decline.
    // Serialize its fallible installation with a first native open.
    first_listing: Mutex<()>,
    /// Trees opened, by store path base name. An entry is
    /// content-addressed, so one open serves every read of it; a stored
    /// `None` records a name the store does not hold, so a miss is asked
    /// once.
    opened: Mutex<HashMap<String, Option<Arc<StoredTree>>>>,
    entries: AtomicUsize,
    nanos: AtomicU64,
}

fn session() -> Arc<Session> {
    Session::current()
}

/// The store this run uses, prepared on first use.
pub fn root() -> Option<PathBuf> {
    session()
        .trees
        .root
        .get_or_init(|| {
            let root = locate(None)?;
            cachefs::prepare(&root, cachefs::Shape::StoreEntries, false).then_some(root)
        })
        .clone()
}

fn dir_of(name: &str) -> Option<PathBuf> {
    Some(root()?.join(name))
}

fn packs() -> Option<Arc<pack::Packs>> {
    let s = session();
    if let Some(p) = s.trees.packs.get() {
        return p.clone();
    }
    let _first = s.trees.first_listing.lock().unwrap();
    s.trees
        .packs
        .get_or_init(|| Some(Arc::new(pack::Packs::open(&root()?.join(pack::PACKS)))))
        .clone()
}

enum ValidationView {
    Session(Arc<pack::Packs>),
    Private(Arc<Session>, pack::ValidationPacks),
}

/// A lookup that the validator or the callback declines must not give a
/// later evaluation access to an unlinked file. Keep newly opened pack
/// descriptors private until the callback accepts.
#[derive(Default)]
pub(crate) struct PackValidation {
    view: OnceLock<Option<ValidationView>>,
    retained_only: bool,
}

impl PackValidation {
    pub(crate) fn for_lookup(retained_only: bool) -> Self {
        Self {
            retained_only,
            ..Self::default()
        }
    }

    pub(crate) fn matches(&self, id: &pack::Id, encoded: Option<&pack::Id>) -> bool {
        let view = self.view.get_or_init(|| {
            let s = session();
            if let Some(packs) = s.trees.packs.get() {
                return packs.clone().map(ValidationView::Session);
            }
            if self.retained_only {
                return None;
            }
            let dir = match s.trees.root.get() {
                Some(root) => root.clone()?,
                None => locate(None)?,
            };
            Some(ValidationView::Private(
                s,
                pack::ValidationPacks::open(dir.join(pack::PACKS))?,
            ))
        });
        match view {
            Some(ValidationView::Session(p)) => p.matches_retained(id, encoded),
            Some(ValidationView::Private(_, p)) => p.matches(id, encoded),
            None => false,
        }
    }

    pub(crate) fn is_current(&self) -> bool {
        match self.view.get() {
            Some(Some(ValidationView::Private(s, _))) => s.trees.packs.get().is_none(),
            _ => true,
        }
    }

    pub(crate) fn accept(self) -> bool {
        if let Some(Some(ValidationView::Private(s, packs))) = self.view.into_inner() {
            let _first = s.trees.first_listing.lock().unwrap();
            if s.trees.packs.get().is_some() {
                return false;
            }
            return packs
                .adopt()
                .is_some_and(|p| s.trees.packs.set(Some(Arc::new(p))).is_ok());
        }
        true
    }
}

/// What opening the trees of this run cost, for `--timings`: reading each
/// index and decoding it is the one fixed cost the tree store adds to an
/// evaluation that `/nix/store` does not pay.
pub fn report_timings() {
    let s = session();
    let n = s.trees.entries.load(Relaxed);
    if n > 0 {
        errln!(
            "inputs: {n} entries opened, {:.3}s",
            s.trees.nanos.load(Relaxed) as f64 / 1e9
        );
    }
}

/// A readable but invalid entry is `Ok(None)`.
fn read_entry(path: &Path) -> io::Result<Option<(Node, Hash, u64)>> {
    let Some((f, _)) = cachefs::try_open_entry(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut &f, &mut bytes)?;
    Ok(spool::decode_index(&bytes))
}

/// The entry `name` of the store at `root`. One whose index does not decode is
/// wiped: the next evaluation fetches it again.
fn open(root: &Path, packs: Arc<pack::Packs>, name: &str) -> Option<StoredTree> {
    let path = root.join(name);
    match read_entry(&path).ok()? {
        Some((tree, nar_hash, nar_size)) => {
            cachefs::touch(&path);
            Some(StoredTree::new(
                Tree::stored(tree, packs),
                nar_hash,
                nar_size,
            ))
        }
        None => {
            if path.exists() {
                let _ = fs::remove_file(&path);
            }
            None
        }
    }
}

/// The tree named `name`, opened once per run.
pub fn get(name: &str) -> Option<Arc<StoredTree>> {
    let s = session();
    if let Some(hit) = s.trees.opened.lock().unwrap().get(name) {
        return hit.clone();
    }
    let t0 = Instant::now();
    let found = root()
        .zip(packs())
        .and_then(|(root, packs)| open(&root, packs, name))
        .map(Arc::new);
    if found.is_some() {
        s.trees.entries.fetch_add(1, Relaxed);
        s.trees
            .nanos
            .fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
    }
    s.trees
        .opened
        .lock()
        .unwrap()
        .entry(name.to_string())
        .or_insert(found)
        .clone()
}

/// Whether the store holds `name`, for the tracing cache: an entry's presence
/// is the whole observation, because its name is its content address.
pub fn has(name: &[u8], version: u8) -> bool {
    if version != spool::INDEX_VERSION {
        return false;
    }
    let Some(path) = str::from_utf8(name).ok().and_then(dir_of) else {
        return false;
    };
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    // a tracing-cache hit reads nothing out of the entry, so this is the only
    // thing that keeps the TTL sweep from removing an input that is in use.
    // `touch` compares the mtime first, so a hit inside the interval writes
    // nothing (docs/explanation/caching.md)
    cachefs::touch(&path);
    true
}

/// A place to download into, under the store root. The staged directory is
/// named like a `cachefs` temporary, so a killed writer's leftovers are swept.
pub struct Staged {
    dir: PathBuf,
}

impl Staged {
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.dir.exists() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

pub fn stage(name: &str) -> Option<Staged> {
    let dir = tempfile::Builder::new()
        .prefix(&format!(".{name}."))
        .suffix(".tmp")
        .tempdir_in(root()?)
        .ok()?
        .keep();
    Some(Staged { dir })
}

/// One download per tree: every process that is about to fetch `name` takes
/// this lock first, and one that had to wait finds the tree its sibling
/// stored (`reopen`). The lock file is named like a temporary, so the sweep
/// removes it once it is a day old and unused.
pub fn fetch_lock(name: &str, on_wait: impl FnOnce()) -> Option<cachefs::WriteLock> {
    cachefs::wait_lock(&root()?.join(format!(".{name}.fetching.tmp")), on_wait)
}

/// [`get`], past a miss this process recorded earlier.
pub fn reopen(name: &str) -> Option<Arc<StoredTree>> {
    session().trees.opened.lock().unwrap().remove(name);
    get(name)
}

/// Why a tree was not stored. A mismatch carries the hash the content really
/// has, so the caller can say what it expected instead.
#[derive(Debug)]
pub enum Rejected {
    Mismatch(Hash),
    Io(io::Error),
    /// No cache directory, or the rename lost to something that is not a
    /// sibling's entry: the tree stays unstored, which costs a fetch on the
    /// next run and nothing else.
    Unstorable,
}

/// Puts a tree in, under the store path `name`, `method` and `expect` name.
/// `expect` is known before: a `narHash` (`Recursive`) or the hash of the
/// bytes of one file (`Flat`, `fetchurl`). A tree that does not hash to it is
/// refused, so an entry's name is its content address: the whole trust model.
/// The pack, then the index, is renamed into place; a sibling first wins.
pub fn put(
    name: &str,
    method: IngestionMethod,
    expect: &Hash,
    staged: Staged,
    tree: Tree,
) -> result::Result<Arc<StoredTree>, Rejected> {
    let root = root().ok_or(Rejected::Unstorable)?;
    let packs = packs().ok_or(Rejected::Unstorable)?;
    let (name, stored) = store(&root, packs, name, method, expect, tree)?;
    drop(staged);
    cachefs::maybe_sweep(&root, cachefs::Shape::StoreEntries, false);
    let stored = Arc::new(stored);
    session()
        .trees
        .opened
        .lock()
        .unwrap()
        .insert(name, Some(stored.clone()));
    Ok(stored)
}

/// A new object for the pack: compressed already, or read again as it goes in.
enum Object {
    Ready(pack::Prepared),
    Stream,
}

/// A file's id, and its object unless some pack already holds it.
type Made = io::Result<(pack::Id, Option<Object>)>;

/// Reads, hashes and, unless some pack already holds it, compresses every
/// distinct file of `tree` on several threads, a batch at a time so that one
/// batch bounds the memory, and appends the new ones to `writer` in the tree's
/// order. Gives each file's id, and the files left to the packs that hold them.
fn objects(
    tree: &Tree,
    packs: &pack::Packs,
    writer: &mut pack::PackWriter,
) -> io::Result<(HashMap<Blob, pack::Id>, HashMap<pack::Id, Blob>)> {
    const BATCH: u64 = 32 << 20;
    let threads = thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let files = tree.files();
    let mut ids = HashMap::with_capacity(files.len());
    let mut elsewhere = HashMap::new();
    let mut start = 0;
    while start < files.len() {
        let (mut end, mut size) = (start, 0);
        while end < files.len() && (end == start || size < BATCH) {
            size += files[end].size();
            end += 1;
        }
        let batch = &files[start..end];
        // the workers take the next file, the biggest first, so a big file
        // does not hold up a share of small ones behind it
        let mut order: Vec<usize> = (0..batch.len()).collect();
        order.sort_unstable_by_key(|&i| Reverse(batch[i].size()));
        let next = AtomicUsize::new(0);
        let made: Vec<OnceLock<Made>> = (0..batch.len()).map(|_| OnceLock::new()).collect();
        let make = |at: &Blob| -> Made {
            if at.size() >= pack::STREAM {
                let id = pack::id_of_reader(&mut tree.blob(at)?)?;
                let new = !packs.contains(&id);
                return Ok((id, new.then_some(Object::Stream)));
            }
            let bytes = tree.read(at)?;
            let id = pack::id_of(&bytes);
            let new = !packs.contains(&id);
            Ok((id, new.then(|| Object::Ready(pack::prepare(bytes)))))
        };
        let work = || {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(&k) = order.get(i) else { break };
                let r = make(&batch[k]);
                let failed = r.is_err();
                let _ = made[k].set(r);
                if failed {
                    // the others stop at the next file
                    next.store(order.len(), Ordering::Relaxed);
                    break;
                }
            }
        };
        thread::scope(|s| {
            let helpers: Vec<_> = (1..threads.min(batch.len()))
                .map(|_| s.spawn(work))
                .collect();
            work();
            for h in helpers {
                h.join().expect("an object worker panicked");
            }
        });
        for (at, m) in batch.iter().zip(made) {
            let Some(r) = m.into_inner() else {
                // a worker failed before this file
                continue;
            };
            let (id, prepared) = r?;
            ids.insert(*at, id);
            match prepared {
                Some(Object::Ready(p)) => writer.add_prepared(id, p)?,
                Some(Object::Stream) => writer.add_stream(id, &mut tree.blob(at)?, at.size())?,
                None => {
                    elsewhere.entry(id).or_insert(*at);
                }
            }
        }
        writer.start_writeback();
        start = end;
    }
    Ok((ids, elsewhere))
}

/// [`put`] into the store at `root`; the name of the entry, and the tree read
/// back out of the packs.
fn store(
    root: &Path,
    packs: Arc<pack::Packs>,
    name: &str,
    method: IngestionMethod,
    expect: &Hash,
    tree: Tree,
) -> result::Result<(String, StoredTree), Rejected> {
    // the index and an upload carry a sha256 NAR hash, whatever algorithm
    // names a flat file
    let nar_algo = match method {
        IngestionMethod::Recursive => expect.algo,
        IngestionMethod::Flat => HashAlgo::Sha256,
        IngestionMethod::Text => return Err(Rejected::Unstorable),
    };
    let mut writer = pack::PackWriter::new(packs.dir()).map_err(Rejected::Io)?;
    // the objects go into a pack that is still a temporary, so they can be
    // made while the NAR is hashed: a mismatch drops the pack unnamed
    let (nar, objects) = thread::scope(|s| {
        let nar = s.spawn(|| -> io::Result<(u64, Hash, Option<Hash>)> {
            let mut h = Hasher::new(nar_algo);
            let flat = match method {
                IngestionMethod::Flat => Some(tree.dump_file(&mut h, expect.algo)?),
                _ => {
                    tree.dump(&mut h)?;
                    None
                }
            };
            Ok((h.bytes_written(), h.finish(), flat))
        });
        let objects = objects(&tree, &packs, &mut writer);
        (nar.join().expect("the NAR hasher panicked"), objects)
    });
    let (nar_size, nar_hash, flat) = nar.map_err(Rejected::Io)?;
    let got = flat.unwrap_or(nar_hash);
    if got != *expect {
        return Err(Rejected::Mismatch(got));
    }
    let (ids, elsewhere) = objects.map_err(Rejected::Io)?;
    let sp = match method {
        IngestionMethod::Flat => file_path(name, &got),
        _ => store_path(name, &got),
    }
    .map_err(|_| Rejected::Unstorable)?;
    let name = sp.base_name();
    let stored_root = tree.with_ids(&ids);
    let index = spool::encode_index(&stored_root, (&nar_hash, nar_size));
    {
        // `collect` holds the lock for as long as a compaction takes, so this
        // waits rather than drop a whole download; under it, a pack this tree
        // relied on may have gone, and its objects come from the spool instead
        let _lock = cachefs::store_lock(root).map_err(Rejected::Io)?;
        let now = packs.refresh();
        for (id, at) in &elsewhere {
            if now.find(id).is_none() {
                writer
                    .add(*id, &tree.read(at).map_err(Rejected::Io)?)
                    .map_err(Rejected::Io)?;
            }
        }
        writer.finish().map_err(Rejected::Io)?;
        let path = root.join(name);
        if !path.exists() {
            cachefs::write_atomic(root, name, &[&index]).map_err(Rejected::Io)?;
        }
        // the tree is stored; a merge that fails leaves the packs as they are
        let _ = packs.merge();
    }
    let tree = Tree::stored(stored_root, packs);
    Ok((name.to_string(), StoredTree::new(tree, nar_hash, nar_size)))
}

/// Drops the objects no entry names any more: a pack none of them uses goes,
/// and one mostly unused is rewritten (`pack::collect`). An entry whose index
/// does not decode goes too. Runs under the store's lock, so no `put` publishes
/// an entry between the marking and the sweeping.
pub fn collect(root: &Path, dry_run: bool) -> pack::Collected {
    let skip = |path: &Path, e: io::Error| {
        errln!("cache: skipping input pack sweep: {}: {e}", path.display());
        pack::Collected::default()
    };
    let mut live = HashSet::new();
    let _lock = match cachefs::store_lock(root) {
        Ok(lock) => lock,
        Err(e) if e.kind() == io::ErrorKind::NotFound && matches!(root.try_exists(), Ok(false)) => {
            return pack::Collected::default();
        }
        Err(e) => return skip(root, e),
    };
    let rd = match fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) => return skip(root, e),
    };
    for entry in rd {
        let e = match entry {
            Ok(e) => e,
            Err(e) => return skip(root, e),
        };
        let path = e.path();
        let is_entry = e
            .file_name()
            .to_str()
            .is_some_and(|n| StorePath::from_base_name(n).is_ok());
        if !is_entry {
            continue;
        }
        match e.file_type() {
            Ok(kind) if kind.is_file() => {}
            Ok(_) => continue,
            Err(e) => return skip(&path, e),
        }
        match read_entry(&path) {
            Ok(Some((tree, _, _))) => spool::object_ids(&tree, &mut live),
            Ok(None) if !dry_run => {
                let _ = fs::remove_file(&path);
            }
            Ok(None) => {}
            // its objects are unknown, so no pack can be proved dead
            Err(e) => return skip(&path, e),
        }
    }
    let dir = root.join(pack::PACKS);
    pack::collect(&dir, &live, dry_run).unwrap_or_else(|e| {
        errln!(
            "cache: input pack collection failed at {}: {e}",
            dir.display()
        );
        pack::Collected::default()
    })
}

/// Record the index once per read set. Reading a regular file also records
/// the content object that supplied its bytes.
pub fn record(ev: &Evaluator, tree: &StoredTree, name: &str) {
    if let Some(id) = ev.trace().readset_id()
        && tree.recorded_by.load(Relaxed) != id
    {
        ev.trace().record(Obs::Input {
            entry: name.as_bytes().to_vec(),
            version: spool::INDEX_VERSION,
        });
        tree.recorded_by.store(id, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use tempfile::tempdir;

    use crate::env::Env;
    use crate::eval::EvalConfig;
    use crate::store::hash::{HashAlgo, hash_bytes};
    use crate::store::nar::dump_string;
    use crate::store::source::SrcPath;
    use crate::trace::validate;

    #[test]
    fn a_staged_directory_goes_when_it_is_dropped() {
        let d = tempdir().unwrap();
        let staged = Staged {
            dir: d.path().join("x"),
        };
        fs::create_dir_all(staged.dir()).expect("staged");
        let at = staged.dir().to_path_buf();
        drop(staged);
        assert!(!at.exists());
    }

    /// The name an entry gets is the store path the lock's `narHash` implies.
    /// cache.nixos.org serves the last three nixpkgs trees at these paths; a
    /// wrong name asks the daemon for a path no cache holds (#189).
    #[rstest]
    #[case(
        "sha256-9i/VTdusq/+NM/tz+J1Re+ojkMB8MBf0QshnYfzHz30=",
        "/nix/store/z4wkdlk69gck09s64a8ghpn6h7bxhkyy-source"
    )]
    #[case(
        "sha256-vlHUuqAcbcH2RKmHbPiuQzbv1pnzzavXnI62RD0bqCU=",
        "/nix/store/7j1q60m17gf95k3s0gk2qvjqygnp1q36-source"
    )]
    #[case(
        "sha256-Ft/BRnIqw1MywFoXydKobjjWmDFgDdYtSpJliE8+yUw=",
        "/nix/store/mkp6xi3vnvrllpmc17337m6sci9chm5l-source"
    )]
    #[case(
        "sha256-m0pDuRJG7EDo9ri+4Ksu83VsI+PlxNC9lNBfydejce4=",
        "/nix/store/aiapnjc6w07cz0jxy8s3j8cg1vfh1k8b-source"
    )]
    fn a_tree_is_named_by_its_nar_hash(#[case] nar_hash: &str, #[case] path: &str) {
        let h = Hash::parse_any(nar_hash, None).unwrap();
        assert_eq!(store_path("source", &h).unwrap().to_full_string(), path);
    }

    /// A spooled tarball holding `files` under one top-level directory.
    fn tree_of(files: &[(&str, &[u8])]) -> (Tree, Hash) {
        let mut b = tar::Builder::new(Vec::new());
        for (name, bytes) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, format!("top/{name}"), *bytes)
                .unwrap();
        }
        let mut spool = spool::Spool::scratch().unwrap();
        io::Write::write_all(&mut spool, &b.into_inner().unwrap()).unwrap();
        let tree = Tree::index(spool, u64::MAX).unwrap();
        let mut h = Hasher::new(HashAlgo::Sha256);
        tree.dump(&mut h).unwrap();
        (tree, h.finish())
    }

    fn put_in(root: &Path, files: &[(&str, &[u8])]) -> String {
        let (tree, hash) = tree_of(files);
        let packs = Arc::new(pack::Packs::open(&root.join(pack::PACKS)));
        store(
            root,
            packs,
            "source",
            IngestionMethod::Recursive,
            &hash,
            tree,
        )
        .unwrap()
        .0
    }

    fn read(root: &Path, name: &str, file: &str) -> io::Result<Vec<u8>> {
        let packs = Arc::new(pack::Packs::open(&root.join(pack::PACKS)));
        open(root, packs, name)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?
            .read(file.as_bytes())
    }

    fn objects(root: &Path) -> usize {
        pack::PackSet::load(&root.join(pack::PACKS))
            .packs()
            .iter()
            .map(|p| p.ids().count())
            .sum()
    }

    #[test]
    fn a_stored_input_reads_back_and_a_wrong_hash_is_refused() {
        let root = tempdir().unwrap();
        let name = put_in(root.path(), &[("a", b"alpha"), ("b", b"beta")]);
        assert_eq!(read(root.path(), &name, "a").unwrap(), b"alpha");
        assert_eq!(read(root.path(), &name, "b").unwrap(), b"beta");

        let (tree, _) = tree_of(&[("a", b"alpha")]);
        let (_, other) = tree_of(&[("a", b"other")]);
        let packs = Arc::new(pack::Packs::open(&root.path().join(pack::PACKS)));
        assert!(matches!(
            store(
                root.path(),
                packs,
                "source",
                IngestionMethod::Recursive,
                &other,
                tree
            ),
            Err(Rejected::Mismatch(_))
        ));
        fs::remove_dir_all(root.path()).unwrap();
    }

    #[test]
    fn two_inputs_share_their_common_files() {
        let root = tempdir().unwrap();
        let shared = vec![b's'; 5000];
        let a = put_in(root.path(), &[("shared", &shared), ("only-a", b"a")]);
        let b = put_in(root.path(), &[("shared", &shared), ("only-b", b"b")]);
        assert_ne!(a, b);
        assert_eq!(objects(root.path()), 3);
        assert_eq!(read(root.path(), &b, "shared").unwrap(), shared);
        fs::remove_dir_all(root.path()).unwrap();
    }

    /// An input whose entry is gone loses the objects only it named; another
    /// input keeps the ones it shares, and a reader that opened the gone input
    /// before the collection still reads it.
    #[test]
    fn collect_keeps_what_an_entry_names() {
        let _held = pack::OPEN_IN_TESTS.read().unwrap();
        let root = tempdir().unwrap();
        let big = vec![b'x'; 50_000];
        let a = put_in(root.path(), &[("shared", b"shared bytes"), ("big", &big)]);
        let b = put_in(root.path(), &[("shared", b"shared bytes"), ("small", b"y")]);
        let packs = Arc::new(pack::Packs::open(&root.path().join(pack::PACKS)));
        let early = open(root.path(), packs, &a).unwrap();

        fs::remove_file(root.path().join(&a)).unwrap();
        let c = collect(root.path(), false);
        assert!(c.rewritten + c.removed >= 1, "{c:?}");
        assert_eq!(objects(root.path()), 2, "the shared file and the small one");
        assert_eq!(read(root.path(), &b, "shared").unwrap(), b"shared bytes");
        assert_eq!(
            early.read(b"big").unwrap(),
            big,
            "an open pack stays readable"
        );
        fs::remove_dir_all(root.path()).unwrap();
    }

    /// A writer that relied on a pack a collection then removed stores those
    /// objects itself, from the spool it still holds.
    #[test]
    fn a_put_after_a_collection_brings_its_own_objects() {
        let root = tempdir().unwrap();
        let shared = vec![b'r'; 5000];
        let a = put_in(root.path(), &[("shared", &shared)]);
        let stale = Arc::new(pack::Packs::open(&root.path().join(pack::PACKS)));
        fs::remove_file(root.path().join(&a)).unwrap();
        collect(root.path(), false);
        assert_eq!(objects(root.path()), 0);

        let (tree, hash) = tree_of(&[("shared", &shared), ("new", b"n")]);
        let (b, _) = store(
            root.path(),
            stale,
            "source",
            IngestionMethod::Recursive,
            &hash,
            tree,
        )
        .unwrap();
        assert_eq!(read(root.path(), &b, "shared").unwrap(), shared);
        fs::remove_dir_all(root.path()).unwrap();
    }

    fn file_of(bytes: &[u8]) -> Tree {
        let mut spool = spool::Spool::scratch().unwrap();
        io::Write::write_all(&mut spool, bytes).unwrap();
        Tree::file(spool).unwrap()
    }

    #[test]
    fn evaluators_sharing_a_session_each_record_the_stored_input() {
        let dir = tempdir().unwrap();
        let session = Session::with_env(Env::isolated());
        let _entered = session.enter();
        session.set_cache_dir(dir.path().to_str().unwrap());
        let root = root().unwrap();
        let name = put_in(&root, &[("a", b"one")]);
        let source = SrcPath::spool(&name, b"a");
        let expected = [
            Obs::InputObject {
                id: pack::id_of(b"one"),
                encoded: None,
            },
            Obs::Input {
                entry: name.as_bytes().to_vec(),
                version: spool::INDEX_VERSION,
            },
        ];
        let evaluator = || {
            EvalConfig::new()
                .session(session.clone())
                .trace(true)
                .build()
        };
        let (a, b) = (evaluator(), evaluator());
        source.read(&a, true).unwrap();
        source.read(&b, true).unwrap();
        for ev in [&b, &a] {
            assert_eq!(ev.trace().take(), expected);
        }
        source.read(&b, true).unwrap();
        assert_eq!(b.trace().take(), expected);
    }

    #[test]
    fn a_missing_pack_invalidates_byte_reads_but_not_directory_queries() {
        let _can_retain = pack::OPEN_IN_TESTS.read().unwrap();
        let dir = tempdir().unwrap();
        let fresh_session = || {
            let s = Session::with_env(Env::isolated());
            s.set_cache_dir(dir.path().to_str().unwrap());
            s
        };
        let session = fresh_session();
        let (mut contents, mut names, name, pack_dir) = {
            let _entered = session.enter();
            let root = root().unwrap();
            let name = put_in(&root, &[("a", b"one")]);
            let ev = EvalConfig::new()
                .session(session.clone())
                .trace(true)
                .build();
            SrcPath::spool(&name, b"").read_dir(&ev).unwrap();
            let names = ev.trace().take();
            assert_eq!(SrcPath::spool(&name, b"a").read(&ev, true).unwrap(), b"one");
            let mut contents = ev.trace().take();
            validate::validate(&mut contents, 2).unwrap();
            (contents, names, name, root.join(pack::PACKS))
        };
        drop(session);
        let accepted = fresh_session();
        let declined = fresh_session();
        for (s, accept) in [(&accepted, true), (&declined, false)] {
            let _entered = s.enter();
            let packs = PackValidation::default();
            validate::validate_with_packs(&mut contents, 2, &packs).unwrap();
            if accept {
                packs.accept();
            }
        }
        let stored_pack = fs::read_dir(pack_dir)
            .unwrap()
            .find_map(|p| {
                let path = p.ok()?.path();
                (path.extension()?.to_str()? == "pack").then_some(path)
            })
            .unwrap();
        fs::remove_file(stored_pack).unwrap();
        {
            let _entered = accepted.enter();
            assert_eq!(get(&name).unwrap().read(b"a").unwrap(), b"one");
            validate::validate(&mut contents, 2).unwrap();
        }
        let _entered = declined.enter();
        assert!(get(&name).unwrap().read(b"a").is_err());
        assert!(validate::validate(&mut contents, 2).is_err());
        validate::validate(&mut names, 2).unwrap();
    }

    /// A download is named by the hash of its bytes, as `nix eval` names
    /// `builtins.fetchurl` of the same file (Nix 2.36.0), and reads back
    /// whole; any other hash is refused with the one the bytes have.
    #[test]
    fn a_flat_file_is_named_by_the_hash_of_its_bytes() {
        let root = tempdir().unwrap();
        let hash = Hash::parse_any(
            "113a52l57f2jv9fh9igj2xh2mi0is40flxbkqi69wbh7nlybkcbm",
            Some(HashAlgo::Sha256),
        )
        .unwrap();
        let packs = Arc::new(pack::Packs::open(&root.path().join(pack::PACKS)));
        let tree = file_of(b"hello fetchurl\n");
        let (name, stored) = store(
            root.path(),
            packs.clone(),
            "hello.txt",
            IngestionMethod::Flat,
            &hash,
            tree,
        )
        .unwrap();
        assert_eq!(name, "3ay25cl2lpykmx07i7m22qxz7zwzqmvy-hello.txt");
        assert_eq!(read(root.path(), &name, "").unwrap(), b"hello fetchurl\n");
        assert_eq!(stored.stat(b"", true), Some(FileType::Regular));
        let mut nar = Hasher::new(HashAlgo::Sha256);
        dump_string(b"hello fetchurl\n", &mut nar).unwrap();
        assert_eq!(stored.nar_hash(), nar.finish());

        let other = file_of(b"other\n");
        match store(
            root.path(),
            packs,
            "hello.txt",
            IngestionMethod::Flat,
            &hash,
            other,
        ) {
            Err(Rejected::Mismatch(got)) => {
                assert_eq!(got, hash_bytes(HashAlgo::Sha256, b"other\n"))
            }
            r => panic!("{:?}", r.map(|(n, _)| n)),
        }
        fs::remove_dir_all(root.path()).unwrap();
    }
}
