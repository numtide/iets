//! Tracing-cache integration and worker-to-collector read-set handoff for
//! `iets eval-jobs`.
//!
//! Under `--max-memory-size > 0`, each worker process evaluates a slice of the
//! attribute tree in its own address space and may restart mid-run. Before
//! exiting cleanly, a worker writes its observations, lint warnings, and
//! (when the run keeps them) derivation/source tables to one atomic file in
//! the collector's temporary directory. Once all workers finish, the
//! collector merges those files into a single tracing-cache entry.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::{fs, mem, str};

use serde_json::{Map, Value, json};
use tempfile::TempDir;

use crate::builtins::derivation::{DrvInfo, write_dump};
use crate::cachefs;
use crate::error::{self, Error};
use crate::eval::{Evaluator, Known};
use crate::jobs::{Line, Opts};
use crate::parallel::shared::SharedMap;
use crate::session::Session;
use crate::store::hash::base64_encode;
use crate::store::path::StorePath;
use crate::store::source::{Accepted, SourceKind, SourceOrigin, Src};
use crate::sys;
use crate::sys::tmp;
use crate::trace::key::{Key, has_relative_path};
use crate::trace::run::{Cache, EvalTables, Tables, encode_lint_warnings};
use crate::trace::store::Part;
use crate::trace::{Obs, dedupe_obs, wire};

const MAGIC: &[u8; 4] = b"IJT1";

pub type SharedTables = (SharedMap<StorePath, DrvInfo>, SharedMap<StorePath, Known>);

/// The tables a run keeps: none, the drv, source and fetched tables an
/// entry stores (to upload with, or for `--dump-drvs`), or those and the
/// source table every worker hands over for `--dump-sources`, cached or not.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TableMode {
    Off,
    Entry,
    Sources,
}

impl TableMode {
    pub fn of(entry: bool, sources: bool) -> TableMode {
        match (entry, sources) {
            (_, true) => TableMode::Sources,
            (true, false) => TableMode::Entry,
            (false, false) => TableMode::Off,
        }
    }

    pub fn on(self) -> bool {
        self != TableMode::Off
    }
}

/// A worker trace's tables: none, all three, or the sources alone.
const NO_TABLES: u8 = 0;
const ALL_TABLES: u8 = 1;
const SOURCES_ONLY: u8 = 2;

/// What a hit replays: the job lines, and the tables to upload them with,
/// dump them from, or both.
pub struct CachedJobs {
    pub lines: Vec<Line>,
    pub tables: Option<EvalTables>,
}

/// The fields of an `eval-jobs` key beyond those of `iets eval`: every flag
/// that changes the lines it prints. `--check-cache-status`, `--gc-roots-dir`
/// and `--eval-store` are not among them, as a hit replays them against the
/// daemon. True when `--apply` or `--select` names a relative path.
pub fn key_fields(
    k: &mut Key,
    opts: Opts,
    flake: bool,
    has_worker_stats: bool,
    has_tables: bool,
    apply: Option<&str>,
    select: Option<&str>,
) -> bool {
    k.flag("force-recurse", opts.force_recurse);
    k.flag("meta", opts.meta);
    k.flag("show-input-drvs", opts.show_input_drvs);
    k.flag("no-instantiate", opts.no_instantiate);
    // an entry without tables cannot replay `--dump-drvs` or `--dump-sources`
    k.flag("has-tables", has_tables);
    k.flag("constituents", opts.constituents);
    k.field("chunks", &opts.chunks.to_le_bytes());
    k.field("chunk", &opts.chunk.to_le_bytes());
    k.field("chunk-depth", &opts.chunk_depth.to_le_bytes());
    k.flag("provenance", opts.provenance);
    k.flag("flake", flake);
    k.flag("worker-stats", has_worker_stats);
    let mut relative = false;
    for (name, e) in [("apply", apply), ("select", select)] {
        if let Some(e) = e {
            k.field(name, e.as_bytes());
            relative |= has_relative_path(e);
        }
    }
    relative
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
/// replayed, and its tables: all of them for `full`, the source table alone
/// for `sources`. An entry that does not decode is discarded, and the run
/// evaluates.
pub fn cached_jobs(cache: &Cache, full: bool, sources: bool) -> Option<CachedJobs> {
    let Some(lines) = cache
        .part(Part::Result)
        .and_then(|r| parse_cached_lines(&r))
    else {
        cache.discard_bad();
        return None;
    };
    let tables = if full {
        Some(cache.read_tables()?)
    } else if sources {
        let Some(sources) = cache
            .part(Part::Sources)
            .and_then(|b| wire::decode_sources(&b))
        else {
            cache.discard_bad();
            return None;
        };
        Some(EvalTables {
            sources,
            ..EvalTables::default()
        })
    } else {
        None
    };
    cache.replay_warnings();
    Some(CachedJobs { lines, tables })
}

/// On a hit: the `.drv` files of `--dump-drvs`, into the directory
/// `EvalArgs::config` made, and the manifest of `--dump-sources`, from the
/// entry's tables.
pub fn dump_cached(
    tables: &EvalTables,
    drvs: Option<&Path>,
    sources: Option<&Path>,
) -> error::Result<()> {
    if let Some(dir) = drvs {
        // every drv of an entry has its ATerm: `wire::encode_drvs` stores no other
        for (path, info) in &tables.drvs {
            if let Some(aterm) = &info.aterm {
                write_dump(dir, path, aterm)
                    .map_err(|(file, e)| Error::io(format!("writing '{}'", file.display()), e))?;
            }
        }
    }
    match sources {
        Some(path) => write_sources_manifest(path, &tables.sources),
        None => Ok(()),
    }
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

/// A collector's handoff directory, where its workers leave their traces:
/// for the entry it writes, with the output that entry keeps, and for the
/// tables `--dump-sources` merges. Only this user can enter it.
pub struct Handoff {
    entry: Option<(Cache, Output)>,
    dir: TempDir,
}

const SPOOL: &str = "output";

impl Handoff {
    /// `Ok(None)` when nothing needs the directory, or only the cache does
    /// and none can be made: the run then writes no entry. Under `sources`,
    /// failing to make it fails the run.
    pub fn new(cache: Option<Cache>, sources: bool) -> io::Result<Option<Handoff>> {
        if cache.is_none() && !sources {
            return Ok(None);
        }
        let dir = match tmp::private_tempdir("iets-jobs-") {
            Ok(d) => d,
            Err(e) if sources => return Err(e),
            Err(_) => return Ok(None),
        };
        let entry = cache.map(|mut c| {
            c.release_read();
            let spool = match File::create_new(dir.path().join(SPOOL)) {
                Ok(f) => Capture::Spooling {
                    file: BufWriter::new(f),
                    len: 0,
                },
                Err(_) => Capture::Skipped("cannot spool the output"),
            };
            (c, Arc::new(Mutex::new(spool)))
        });
        Ok(Some(Handoff { entry, dir }))
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Where the collector's sink [`Capture::push`]es the lines, when it
    /// writes an entry.
    pub fn output(&self) -> Option<Output> {
        self.entry.as_ref().map(|(_, out)| out.clone())
    }

    /// True unless a job failed: an entry, or why there is none under
    /// `--timings`, is still to come.
    pub fn writes_entry(&self) -> bool {
        (self.entry.as_ref())
            .is_some_and(|(_, out)| !matches!(*out.lock().unwrap(), Capture::Failed))
    }

    /// The workers' traces merged: one from every worker process spawned,
    /// restarts included, each keyed as this run is.
    pub fn merge(self, mode: TableMode) -> Merged {
        let spool = self.dir.path().join(SPOOL);
        let entry = self.entry.and_then(|(c, out)| {
            let out = match mem::replace(&mut *out.lock().unwrap(), Capture::Failed) {
                Capture::Spooling { mut file, .. } => match file.flush() {
                    Ok(()) => fs::read(&spool).map_err(|_| "cannot read the spooled output"),
                    Err(_) => Err("cannot spool the output"),
                },
                Capture::Failed => return None,
                Capture::Skipped(why) => Err(why),
            };
            Some((c, out))
        });
        let spawned = Session::current().jobs.spawned.load(Ordering::Relaxed);
        let key = entry.as_ref().map(|(c, _)| c.key.as_str());
        let trace = merge_worker_traces(self.dir.path(), mode, spawned, key);
        Merged { entry, trace }
    }
}

/// What [`Handoff::merge`] got: the entry to write, with its output or why
/// there is none, and the merged traces.
pub struct Merged {
    entry: Option<(Cache, Result<Vec<u8>, &'static str>)>,
    trace: Result<MergedTrace, &'static str>,
}

impl Merged {
    /// The `--dump-sources` manifest of every worker's source table; an error
    /// when a worker sent none, which would leave the manifest incomplete.
    pub fn write_sources(&self, path: &Path) -> error::Result<()> {
        match self.trace.as_ref().ok().and_then(|m| m.tables.as_ref()) {
            Some(t) => write_sources_manifest(path, &t.sources),
            None => Err(Error::Protocol(
                "cannot write --dump-sources: worker source tables are incomplete".into(),
            )),
        }
    }

    /// Writes the entry, when the run has one and every worker's run allows
    /// it; under `--timings`, why not otherwise. The caller writes only a
    /// run whose output was whole.
    pub fn write(self, nix_config: bool) {
        let Some((cache, out)) = self.entry else {
            return;
        };
        let merged = out.and_then(|out| Ok((out, self.trace?)));
        match merged.and_then(|(out, m)| Ok((out, m.entry?, m.tables))) {
            Ok((out, (obs, warnings), tables)) => {
                cache.write_merged(&obs, &warnings, nix_config, &out, tables.as_ref());
            }
            Err(why) => cache.not_written(why),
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
    let known = SharedMap::default();
    for (p, origin) in tables.sources {
        known.add(p, origin);
    }
    for (p, fetched) in tables.fetched {
        known.add_fetched(p, fetched);
    }
    (drvs, known)
}

fn utf8_path(p: &Path) -> error::Result<&str> {
    p.to_str().ok_or_else(|| {
        Error::Unsupported(format!(
            "non-UTF-8 source path in --dump-sources: {}",
            p.display()
        ))
    })
}

fn insert_rel_accepted(
    obj: &mut Map<String, Value>,
    rel: &[u8],
    accepted: &Accepted,
) -> error::Result<()> {
    if !rel.is_empty() {
        let rel = str::from_utf8(rel).map_err(|_| {
            Error::Unsupported("non-UTF-8 relative source path in --dump-sources".into())
        })?;
        obj.insert("rel".into(), json!(rel));
    }
    if let Some(acc) = accepted {
        let mut list = acc
            .iter()
            .map(|p| utf8_path(p))
            .collect::<error::Result<Vec<_>>>()?;
        list.sort_unstable();
        obj.insert("accepted".into(), json!(list));
    }
    Ok(())
}

/// The `--dump-sources` manifest: each store path with its content
/// addressing and where its bytes come from, in store path order.
pub fn write_sources_manifest(
    path: &Path,
    origins: &HashMap<StorePath, SourceOrigin>,
) -> error::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| Error::io(format!("cannot create '{}'", parent.display()), e))?;
    }
    let mut entries: BTreeMap<String, Value> = BTreeMap::new();
    for (sp, origin) in origins {
        let mut obj = Map::new();
        match &origin.kind {
            SourceKind::Source => {
                obj.insert("kind".into(), json!("source"));
            }
            SourceKind::Flat { hash } => {
                obj.insert("kind".into(), json!("flat"));
                obj.insert("flatHash".into(), json!(hash.to_sri()));
            }
            SourceKind::Text { references } => {
                obj.insert("kind".into(), json!("text"));
                let refs: Vec<String> = references.iter().map(ToString::to_string).collect();
                obj.insert("references".into(), json!(refs));
            }
        }
        if let Some((nar_hash, nar_size)) = origin.nar {
            obj.insert("narHash".into(), json!(nar_hash.to_sri()));
            obj.insert("narSize".into(), json!(nar_size));
        }
        let mut src = Map::new();
        match &origin.at.src {
            Src::Fs { root, accepted } => {
                src.insert("type".into(), json!("fs"));
                src.insert("root".into(), json!(utf8_path(root)?));
                insert_rel_accepted(&mut src, &origin.at.rel, accepted)?;
            }
            Src::Spool { name, accepted } => {
                src.insert("type".into(), json!("input-store"));
                src.insert("entry".into(), json!(name));
                insert_rel_accepted(&mut src, &origin.at.rel, accepted)?;
            }
            Src::Mem(bytes) => {
                src.insert("type".into(), json!("mem"));
                src.insert("bytesBase64".into(), json!(base64_encode(bytes)));
            }
        }
        obj.insert("origin".into(), Value::Object(src));
        entries.insert(sp.to_string(), Value::Object(obj));
    }
    let bytes = serde_json::to_vec_pretty(&entries)
        .map_err(|e| Error::Protocol(format!("cannot encode --dump-sources: {e}")))?;
    tmp::replace(path, |f| {
        f.write_all(&bytes)?;
        f.write_all(b"\n")
    })
    .map_err(|e| Error::io(format!("writing '{}'", path.display()), e))
}

/// One origin per store path whatever order the workers' traces are read
/// in: two workers may each have found the path from a different place.
fn merge_sources(
    into: &mut HashMap<StorePath, SourceOrigin>,
    from: HashMap<StorePath, SourceOrigin>,
) {
    // the displayed place first, then every field, so ties are broken too
    let key = |o: &SourceOrigin| {
        let mut b = Vec::new();
        o.at.describe_into(&mut b);
        (b, wire::encode_origin(o))
    };
    for (sp, origin) in from {
        match into.entry(sp) {
            Entry::Vacant(v) => {
                v.insert(origin);
            }
            Entry::Occupied(mut o) => {
                if key(&origin) < key(o.get()) {
                    o.insert(origin);
                }
            }
        }
    }
}

struct MergedTrace {
    /// The read set and lint warnings an entry holds, or why the traces
    /// make none.
    entry: Result<(Vec<Obs>, Vec<u8>), &'static str>,
    /// The merged tables: all three when every worker's run was cacheable,
    /// the sources otherwise. `None` when the run keeps none or a worker
    /// sent none.
    tables: Option<EvalTables>,
}

fn take_blob<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (len, rest) = input.split_first_chunk::<4>()?;
    let (body, tail) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
    *input = tail;
    Some(body)
}

/// Writes one worker process's cache key, observations and the tables
/// `mode` keeps into `dir`: an uncacheable run under `--dump-sources` hands
/// over its source table alone. Errors are ignored: a missing handoff file
/// only means no entry, and a manifest the collector refuses to write.
pub fn write_worker_trace(
    dir: &Path,
    ev: &Evaluator,
    before_diag: u64,
    mode: TableMode,
    key: Option<&str>,
) {
    // a worker whose cache did not open traced nothing
    let cacheable = ev.trace().is_on()
        && ev.trace().is_cacheable()
        && ev.session().log.diagnostic_lines() == before_diag;
    let tables = if cacheable && mode.on() {
        ALL_TABLES
    } else if mode == TableMode::Sources {
        SOURCES_ONLY
    } else {
        NO_TABLES
    };
    let head = [
        MAGIC[0],
        MAGIC[1],
        MAGIC[2],
        MAGIC[3],
        u8::from(cacheable),
        tables,
    ];
    // empty for a worker without a cache, whose run is not cacheable
    let mut blobs = vec![key.unwrap_or_default().as_bytes().to_vec()];
    if cacheable {
        blobs.push(wire::encode_readset(&ev.trace().take()));
        blobs.push(encode_lint_warnings(&ev.lints));
    }
    if tables == ALL_TABLES {
        let t = Tables::of((&ev.drv.drvs, &ev.known));
        // an empty blob is no fetched closures, as an entry without the part is
        blobs.extend([t.drvs, t.sources, t.fetched.unwrap_or_default()]);
    } else if tables == SOURCES_ONLY {
        blobs.push(wire::encode_sources(&ev.known.origins()));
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

/// Reads and merges the trace files in `dir`, one from each of `workers`
/// processes. `Err` is a trace missing, so the read set and the tables would
/// be incomplete, or a file that is not a trace; a worker whose run was
/// uncacheable, or whose nix.conf gave it a key other than `key`, still
/// contributes its source table.
fn merge_worker_traces(
    dir: &Path,
    mode: TableMode,
    workers: usize,
    key: Option<&str>,
) -> Result<MergedTrace, &'static str> {
    const UNREADABLE: &str = "unreadable worker trace";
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

    let mut all_obs = Vec::new();
    let mut warnings = Vec::new();
    let mut seen_warnings = HashSet::new();
    let mut tables = mode.on().then(EvalTables::default);
    let mut uncacheable = None;
    let mut key_differs = false;

    for path in files {
        let raw = fs::read(&path).map_err(|_| UNREADABLE)?;
        let Some((&[cacheable, kind], body)) =
            raw.strip_prefix(MAGIC).and_then(|r| r.split_first_chunk())
        else {
            return Err(UNREADABLE);
        };
        let cacheable = cacheable != 0;
        // a cacheable worker that keeps tables sends all three
        let expected = match (mode.on(), cacheable) {
            (false, _) => kind == NO_TABLES,
            (true, true) => kind == ALL_TABLES,
            (true, false) => kind <= SOURCES_ONLY,
        };
        if !expected {
            return Err(UNREADABLE);
        }
        if !cacheable {
            uncacheable = Some("uncacheable worker run");
        }
        if kind == NO_TABLES {
            // a table-less trace leaves the merged tables incomplete
            tables = None;
        }
        let mut body = body;
        let worker_key = take_blob(&mut body).ok_or(UNREADABLE)?;
        key_differs |= key.is_some_and(|k| k.as_bytes() != worker_key);
        let (obs, warn_bytes) = merge_one(body, cacheable, kind, &mut tables).ok_or(UNREADABLE)?;
        all_obs.extend(obs);
        for line in warn_bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            if seen_warnings.insert(line.to_vec()) {
                warnings.extend_from_slice(line);
                warnings.push(b'\n');
            }
        }
    }

    let entry = match (key_differs, uncacheable) {
        (true, _) => Err("a worker's key differs"),
        (false, Some(why)) => Err(why),
        (false, None) => Ok((dedupe_obs(all_obs), warnings)),
    };
    Ok(MergedTrace { entry, tables })
}

/// One trace after its header: its observations and lint warnings, when it
/// is `cacheable`, with the tables of its `kind` merged into `tables`.
/// `None` when the bytes are not a trace.
fn merge_one<'a>(
    mut cur: &'a [u8],
    cacheable: bool,
    kind: u8,
    tables: &mut Option<EvalTables>,
) -> Option<(Vec<Obs>, &'a [u8])> {
    let (obs, warnings) = if cacheable {
        (
            wire::decode_readset(take_blob(&mut cur)?)?,
            take_blob(&mut cur)?,
        )
    } else {
        (Vec::new(), &[][..])
    };
    if kind == ALL_TABLES {
        let (drvs, sources) = (take_blob(&mut cur)?, take_blob(&mut cur)?);
        let fetched = take_blob(&mut cur)?;
        let got = EvalTables::decode(drvs, sources, (!fetched.is_empty()).then_some(fetched))?;
        if let Some(t) = tables {
            t.drvs.extend(got.drvs);
            merge_sources(&mut t.sources, got.sources);
            t.fetched.extend(got.fetched);
        }
    } else if kind == SOURCES_ONLY {
        let got = wire::decode_sources(take_blob(&mut cur)?)?;
        if let Some(t) = tables {
            merge_sources(&mut t.sources, got);
        }
    }
    cur.is_empty().then_some((obs, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::EvalConfig;
    use crate::store::source::SrcPath;

    #[test]
    fn an_entry_needs_a_trace_from_every_worker() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new();
        let _entered = session.enter();
        let ev = EvalConfig::new()
            .session(session.clone())
            .trace(true)
            .build();
        let before = session.log.diagnostic_lines();
        ev.trace().env(b"IETS_HANDOFF_TEST");
        write_worker_trace(dir.path(), &ev, before, TableMode::Off, Some("k"));
        write_worker_trace(dir.path(), &ev, before, TableMode::Off, Some("k"));
        let merged = merge_worker_traces(dir.path(), TableMode::Off, 2, Some("k"));
        assert_eq!(merged.ok().unwrap().entry.unwrap().0.len(), 1);
        // a third worker that exited without its trace
        let missing = merge_worker_traces(dir.path(), TableMode::Off, 3, Some("k")).err();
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
            let before = session.log.diagnostic_lines();
            write_worker_trace(dir.path(), &ev, before, TableMode::Off, Some(key));
        };
        trace("parent");
        trace("other");
        let merged = merge_worker_traces(dir.path(), TableMode::Off, 2, Some("parent"));
        assert_eq!(
            merged.ok().unwrap().entry.err(),
            Some("a worker's key differs")
        );
    }

    /// Two workers that found one store path in different places agree on
    /// its origin whichever trace is read first.
    #[test]
    fn worker_origins_merge_in_any_order() {
        let sp = StorePath::parse("/nix/store/7m0kpfamfrm9gvbxbvj5zsasvdgp4gcl-src").unwrap();
        let at = |root: &str| SourceOrigin {
            at: SrcPath::fs(root, None),
            kind: SourceKind::Source,
            nar: None,
        };
        for (first, second) in [("/a", "/b"), ("/b", "/a")] {
            let mut into = HashMap::new();
            merge_sources(&mut into, HashMap::from([(sp.clone(), at(first))]));
            merge_sources(&mut into, HashMap::from([(sp.clone(), at(second))]));
            assert!(matches!(&into[&sp].at.src, Src::Fs { root, .. } if root == Path::new("/a")));
        }
    }
}
