//! Tracing-cache integration and worker-to-collector read-set handoff for
//! `iets eval-jobs`.
//!
//! Under `--max-memory-size > 0`, each worker process evaluates a slice of the
//! attribute tree in its own address space and may restart mid-run. Before
//! exiting cleanly, a worker writes its observations, lint warnings, and
//! (when the run keeps them) derivation/source tables to one atomic file in
//! the collector's temporary directory. Once all workers finish, the
//! collector merges those files into a single tracing-cache entry.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::{fs, mem, str};

use tempfile::TempDir;

use crate::builtins::derivation::{DrvInfo, write_dump};
use crate::cachefs;
use crate::error::{self, Error};
use crate::eval::Known;
use crate::jobs::{Line, Opts};
use crate::parallel::shared::SharedMap;
use crate::session::Session;
use crate::store::path::StorePath;
use crate::sys;
use crate::sys::tmp;
use crate::trace::key::{Key, has_relative_path};
use crate::trace::run::{
    Cache, EvalTables, LazyTables, Recorded, RecordedRun, Tables, shared_known,
};
use crate::trace::store::Part;
use crate::trace::wire;

const MAGIC: &[u8; 4] = b"IJT2";
const UNREADABLE: &str = "unreadable worker trace";

pub type SharedTables = (SharedMap<StorePath, DrvInfo>, SharedMap<StorePath, Known>);

/// What a hit replays: the job lines, and the tables to upload them with, to
/// write the `--dump-drvs` files from, or both.
pub struct CachedJobs {
    pub lines: Vec<Line>,
    pub tables: Option<EvalTables>,
}

/// What a `--submit` hit replays: the job lines and the entry's tables, so
/// that pruned roots do not decode the full closure.
pub struct CachedSubmit {
    pub lines: Vec<Line>,
    pub tables: LazyTables,
}

/// The fields of an `eval-jobs` key beyond those of `iets eval`: every flag
/// that changes the lines it prints. `--check-cache-status`, `--gc-roots-dir`
/// and `--eval-store` are not among them, as a hit replays them against the
/// daemon.
pub struct KeyFields<'a> {
    pub opts: Opts,
    pub flake: bool,
    pub worker_stats: bool,
    /// An entry without tables cannot replay `--dump-drvs`.
    pub tables: bool,
    pub apply: Option<&'a str>,
    pub select: Option<&'a str>,
}

impl KeyFields<'_> {
    /// True when `--apply` or `--select` names a relative path.
    pub fn add_to(&self, k: &mut Key) -> bool {
        let opts = &self.opts;
        k.flag("force-recurse", opts.force_recurse);
        k.flag("meta", opts.meta);
        k.flag("show-input-drvs", opts.show_input_drvs);
        k.flag("no-instantiate", opts.no_instantiate);
        k.flag("has-tables", self.tables);
        k.flag("constituents", opts.constituents);
        k.field("chunks", &opts.chunks.to_le_bytes());
        k.field("chunk", &opts.chunk.to_le_bytes());
        k.field("chunk-depth", &opts.chunk_depth.to_le_bytes());
        k.flag("provenance", opts.provenance);
        k.flag("flake", self.flake);
        k.flag("worker-stats", self.worker_stats);
        let mut relative = false;
        for (name, e) in [("apply", self.apply), ("select", self.select)] {
            if let Some(e) = e {
                k.field(name, e.as_bytes());
                relative |= has_relative_path(e);
            }
        }
        relative
    }
}

/// Appends `line` to the output a tracing-cache entry keeps. An error drops
/// it: only a run whose every job evaluated writes an entry.
pub fn capture(out: &mut Option<Vec<u8>>, line: &Line) {
    if matches!(line, Line::Error(_)) {
        *out = None;
    } else if let Some(b) = out {
        b.extend_from_slice(&line.render());
        b.push(b'\n');
    }
}

/// The job lines of the entry `cache` validated, with its lint warnings
/// replayed, and under `tables` its tables. An entry that does not decode is
/// discarded, and the run evaluates.
pub fn cached_jobs(cache: &Cache, tables: bool) -> Option<CachedJobs> {
    let Some(lines) = cache.part_bytes(Part::Result).and_then(parse_cached_lines) else {
        cache.discard_bad();
        return None;
    };
    let tables = if tables {
        Some(cache.read_tables()?)
    } else {
        None
    };
    cache.replay_warnings();
    Some(CachedJobs { lines, tables })
}

/// Like [`cached_jobs`], keeping the entry's tables lazily indexed for
/// `--submit` replay.
pub fn cached_submit(cache: &Cache) -> Option<CachedSubmit> {
    let Some(lines) = cache.part_bytes(Part::Result).and_then(parse_cached_lines) else {
        cache.discard_bad();
        return None;
    };
    let tables = cache.read_lazy_tables()?;
    cache.replay_warnings();
    Some(CachedSubmit { lines, tables })
}

/// Writes `--dump-drvs` files straight from a lazily indexed cache entry.
pub fn dump_lazy(tables: &LazyTables, dir: &Path) -> error::Result<()> {
    for (path, aterm) in tables.iter_drvs() {
        write_dump(dir, &path, aterm)
            .map_err(|(file, e)| Error::io(format!("writing '{}'", file.display()), e))?;
    }
    Ok(())
}

/// On a hit: the `.drv` files of `--dump-drvs`, from the entry's tables, into
/// the directory `EvalArgs::config` made.
pub fn dump_cached(tables: &EvalTables, dir: &Path) -> error::Result<()> {
    // every drv of an entry has its ATerm: `wire::encode_drvs` stores no other
    for (path, info) in &tables.drvs {
        if let Some(aterm) = &info.aterm {
            write_dump(dir, path, aterm)
                .map_err(|(file, e)| Error::io(format!("writing '{}'", file.display()), e))?;
        }
    }
    Ok(())
}

/// The output an entry keeps, as the collector's sink [`Capture::push`]es it.
pub type Output = Arc<Mutex<Capture>>;

/// The collector's copy of its output, spooled to the handoff directory so a
/// large job set is not held in memory.
pub enum Capture {
    Spooling {
        file: BufWriter<File>,
        len: u64,
    },
    /// A job failed: the run writes no entry.
    Failed,
    /// Why the output cannot make an entry, though every job evaluated.
    Skipped(&'static str),
}

impl Capture {
    /// Appends `line`, as [`capture`] does in memory: an error drops the
    /// output, and so does growing past what an entry may hold.
    pub fn push(&mut self, line: &Line) {
        let Capture::Spooling { file, len } = self else {
            return;
        };
        if matches!(line, Line::Error(_)) {
            *self = Capture::Failed;
            return;
        }
        let mut bytes = line.render();
        bytes.push(b'\n');
        *len += bytes.len() as u64;
        if *len > cachefs::MAX_ENTRY {
            *self = Capture::Skipped("output too large for an entry");
        } else if file.write_all(&bytes).is_err() {
            *self = Capture::Skipped("cannot spool the output");
        }
    }
}

/// A collector's handoff directory, where its workers leave their traces for
/// the entry it writes, with the output that entry keeps. Only this user can
/// enter it.
pub struct Handoff {
    cache: Cache,
    output: Output,
    dir: TempDir,
}

const SPOOL: &str = "output";

impl Handoff {
    /// `None` when the directory cannot be made: the run then writes no entry.
    pub fn new(mut cache: Cache) -> Option<Handoff> {
        let dir = tmp::private_tempdir("iets-jobs-").ok()?;
        cache.release_read();
        let spool = match File::create_new(dir.path().join(SPOOL)) {
            Ok(f) => Capture::Spooling {
                file: BufWriter::new(f),
                len: 0,
            },
            Err(_) => Capture::Skipped("cannot spool the output"),
        };
        let output = Arc::new(Mutex::new(spool));
        Some(Handoff { cache, output, dir })
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Where the collector's sink [`Capture::push`]es the lines.
    pub fn output(&self) -> Output {
        self.output.clone()
    }

    /// Writes the entry from the output and the workers' merged traces, one
    /// from every worker process spawned, restarts included; under
    /// `--timings`, why not otherwise. The caller writes only a run whose
    /// output was whole.
    pub fn write(self, tables: bool) {
        let out = match mem::replace(&mut *self.output.lock().unwrap(), Capture::Failed) {
            Capture::Spooling { mut file, .. } => match file.flush() {
                Ok(()) => fs::read(self.dir.path().join(SPOOL))
                    .map_err(|_| "cannot read the spooled output"),
                Err(_) => Err("cannot spool the output"),
            },
            Capture::Failed => return,
            Capture::Skipped(why) => Err(why),
        };
        let spawned = Session::current().jobs.spawned.load(Ordering::Relaxed);
        match out {
            Ok(out) => {
                let run = read_worker_runs(self.dir.path(), tables, spawned, &self.cache.key);
                self.cache.write(run, &out);
            }
            Err(why) => self.cache.not_written(why),
        }
    }
}

fn parse_cached_lines(bytes: &[u8]) -> Option<Vec<Line>> {
    let mut lines = Vec::new();
    for raw in bytes.split(|&b| b == b'\n') {
        if raw.is_empty() {
            continue;
        }
        lines.push(Line::parse(raw).ok()?);
    }
    Some(lines)
}

/// The tables a hit instantiates with.
pub fn tables_to_shared(tables: EvalTables) -> SharedTables {
    let drvs = SharedMap::default();
    drvs.lock().extend(tables.drvs);
    let known = shared_known(tables.sources, tables.fetched, tables.on_disk);
    (drvs, known)
}

fn take_blob<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (len, rest) = input.split_first_chunk::<4>()?;
    let (body, tail) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
    *input = tail;
    Some(body)
}

/// Writes one worker process's `run` and cache key into `dir`. Errors are
/// ignored: a missing handoff file only means no entry.
pub fn write_worker_run(dir: &Path, run: Recorded, key: Option<&str>) {
    let (cacheable, nix_config) = run
        .as_ref()
        .map_or((false, false), |r| (true, r.nix_config));
    let mut head = MAGIC.to_vec();
    head.extend([u8::from(cacheable), u8::from(nix_config)]);
    // empty for a worker without a cache, whose run is not cacheable
    let mut blobs = vec![key.unwrap_or_default().as_bytes().to_vec()];
    if let Ok(run) = run {
        blobs.extend([wire::encode_readset(&run.obs), run.warnings]);
        if let Some(t) = run.tables {
            // an empty blob omits an optional part, as an entry without it does
            blobs.extend([
                t.drvs,
                t.sources,
                t.fetched.unwrap_or_default(),
                t.on_disk,
                t.drv_hashes.unwrap_or_default(),
            ]);
        }
    }
    let Some(lens) = blobs
        .iter()
        .map(|b| u32::try_from(b.len()).ok().map(u32::to_le_bytes))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let mut chunks: Vec<&[u8]> = vec![&head];
    for (len, blob) in lens.iter().zip(&blobs) {
        chunks.push(len);
        chunks.push(blob);
    }
    // not the pid: a restarted worker may get the pid of one that exited
    let mut id = [0u8; 8];
    sys::random(&mut id);
    let name = format!("w-{:016x}.trace", u64::from_le_bytes(id));
    let _ = cachefs::write_atomic(dir, &name, &chunks);
}

/// The merged runs of the trace files in `dir`, one from each of `workers`
/// processes. `Err` is why they make no entry: a trace missing or unreadable,
/// a worker whose run was uncacheable, or one whose nix.conf gave it a key
/// other than `key`.
fn read_worker_runs(dir: &Path, tables: bool, workers: usize, key: &str) -> Recorded {
    let mut files: Vec<_> = fs::read_dir(dir)
        .map_err(|_| UNREADABLE)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "trace"))
        .collect();
    if workers == 0 || files.len() != workers {
        return Err("a worker wrote no trace");
    }
    files.sort();
    RecordedRun::merge(files.iter().map(|f| {
        let raw = fs::read(f).map_err(|_| UNREADABLE)?;
        read_worker_run(&raw, tables, key)
    }))
}

/// What [`write_worker_run`] wrote, with tables when the run keeps them.
fn read_worker_run(raw: &[u8], tables: bool, key: &str) -> Recorded {
    let (&[cacheable, nix_config], mut body) = raw
        .strip_prefix(MAGIC)
        .and_then(<[u8]>::split_first_chunk)
        .ok_or(UNREADABLE)?;
    let mut blob = || take_blob(&mut body).ok_or(UNREADABLE);
    let worker_key = blob()?;
    if cacheable == 0 {
        return Err("uncacheable worker run");
    }
    if worker_key != key.as_bytes() {
        return Err("a worker's key differs");
    }
    let obs = wire::decode_readset(blob()?).ok_or(UNREADABLE)?;
    let warnings = blob()?.to_vec();
    let tables = if tables {
        let (drvs, sources, fetched, on_disk, drv_hashes) =
            (blob()?, blob()?, blob()?, blob()?, blob()?);
        Some(Tables {
            drvs: drvs.to_vec(),
            sources: sources.to_vec(),
            fetched: (!fetched.is_empty()).then(|| fetched.to_vec()),
            on_disk: on_disk.to_vec(),
            drv_hashes: (!drv_hashes.is_empty()).then(|| drv_hashes.to_vec()),
        })
    } else {
        None
    };
    if !body.is_empty() {
        return Err(UNREADABLE);
    }
    Ok(RecordedRun {
        obs,
        warnings,
        nix_config: nix_config != 0,
        tables,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::EvalConfig;
    use crate::store::drv::{DrvHash, DrvHashKind};
    use crate::store::nar;

    #[test]
    fn an_entry_needs_a_trace_from_every_worker() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new();
        let _entered = session.enter();
        let ev = EvalConfig::new()
            .session(session.clone())
            .trace(true)
            .build();
        ev.trace().env(b"IETS_HANDOFF_TEST");
        write_worker_run(dir.path(), ev.recorded(), Some("k"));
        write_worker_run(dir.path(), ev.recorded(), Some("k"));
        let merged = read_worker_runs(dir.path(), false, 2, "k");
        assert_eq!(merged.ok().unwrap().obs.len(), 1);
        // a third worker that exited without its trace
        let missing = read_worker_runs(dir.path(), false, 3, "k").err();
        assert_eq!(missing, Some("a worker wrote no trace"));
    }

    /// A worker that read another nix.conf keyed its run otherwise, so its
    /// read set is not the one this key validates: no entry.
    #[test]
    fn an_entry_needs_every_worker_keyed_alike() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new();
        let _entered = session.enter();
        let trace = |key| {
            let ev = EvalConfig::new()
                .session(session.clone())
                .trace(true)
                .build();
            write_worker_run(dir.path(), ev.recorded(), Some(key));
        };
        trace("parent");
        trace("other");
        let merged = read_worker_runs(dir.path(), false, 2, "parent");
        assert_eq!(merged.err(), Some("a worker's key differs"));
    }

    #[test]
    fn worker_handoff_merges_drv_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new();
        let _entered = session.enter();
        let p1 = StorePath::from_base_name("a3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-a.drv").unwrap();
        let p2 = StorePath::from_base_name("b3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-b.drv").unwrap();
        let h1 = Arc::new(DrvHash::new(
            [("out".into(), nar::nar_hash_of_string(b"a"))].into(),
            DrvHashKind::Regular,
        ));
        let h2 = Arc::new(DrvHash::new(
            [("out".into(), nar::nar_hash_of_string(b"b"))].into(),
            DrvHashKind::Deferred,
        ));
        for (p, h) in [(&p1, &h1), (&p2, &h2)] {
            let ev = EvalConfig::new()
                .session(session.clone())
                .trace(true)
                .build();
            ev.drv
                .hash_cache
                .lock()
                .unwrap()
                .insert(p.clone(), Arc::clone(h));
            write_worker_run(dir.path(), ev.recorder(true).finish(), Some("k"));
        }
        let merged = read_worker_runs(dir.path(), true, 2, "k").unwrap();
        let raw = merged.tables.unwrap().drv_hashes.unwrap();
        let decoded = wire::decode_drv_hashes(&raw).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded.get(&p1), Some(&h1));
        assert_eq!(decoded.get(&p2), Some(&h2));
    }
}
