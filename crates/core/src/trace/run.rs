//! The tracing cache for one command run: the key a subcommand's arguments
//! make, the lookup, and the entry it writes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use crate::builtins::derivation::{DrvInfo, DrvState};
use crate::cachefs::{self, Shape};
use crate::eval::{Evaluator, Known};
use crate::ignored;
use crate::lint::Lints;
use crate::log;
use crate::parallel::shared::SharedMap;
use crate::remote::plan::Inputs;
use crate::session::Session;
#[cfg(not(target_os = "wasi"))]
use crate::store::drv::DrvHash;
use crate::store::drv::DrvHashCache;
use crate::store::narinfo::Fetched;
use crate::store::path::StorePath;
use crate::store::source::SourceOrigin;
use crate::syntax::symbol::FxHashMap;
use crate::sys;
use crate::trace::key::Key;
use crate::trace::store::{self, Entry, Opened, Part};
use crate::trace::{Kind, Obs, Trace, dedupe_obs, validate, wire};

/// Combine adjacent witnesses so a different observation cannot move ahead
/// of the first failure. Other targets need independent pathname lookups
/// for stamp fields that Unix can refresh from the open descriptor.
fn combine_regular_files(mut obs: Vec<Obs>) -> Vec<Obs> {
    if cfg!(unix) {
        obs.dedup_by(|next, prev| {
            if let Obs::File { path, follow, .. } = next
                && let Obs::Stat {
                    path: checked,
                    follow: false,
                    kind: Kind::Regular,
                } = prev
                && path == checked
            {
                *follow = false;
                // dedup_by retains prev. Keep the byte receipt in that slot.
                mem::swap(prev, next);
                return true;
            }
            false
        });
    }
    obs
}

/// The drv, source, and fetched-closure tables stored alongside a cached
/// evaluation that may need daemon upload on replay.
#[derive(Default)]
pub struct EvalTables {
    pub drvs: FxHashMap<StorePath, DrvInfo>,
    pub sources: HashMap<StorePath, SourceOrigin>,
    pub fetched: HashMap<StorePath, Arc<Fetched>>,
    /// [`SharedMap::on_disk`] of the run: a confined hit may read these too.
    pub on_disk: BTreeSet<StorePath>,
    /// Memoized `hash_derivation_modulo` results, when the entry kept them.
    pub drv_hashes: DrvHashCache,
}

impl EvalTables {
    pub fn inputs(&self) -> Inputs<'_> {
        Inputs {
            drvs: &self.drvs,
            sources: &self.sources,
            fetched: &self.fetched,
        }
    }

    /// `fetched` and `drv_hashes` are `None` when the entry omits those parts.
    pub(crate) fn decode(
        drvs: &[u8],
        sources: &[u8],
        fetched: Option<&[u8]>,
        on_disk: &[u8],
        drv_hashes: Option<&[u8]>,
    ) -> Option<Self> {
        Some(EvalTables {
            drvs: wire::decode_drvs(drvs)?,
            sources: wire::decode_sources(sources)?,
            fetched: match fetched {
                Some(b) => wire::decode_fetched(b)?,
                None => HashMap::new(),
            },
            on_disk: wire::decode_store_paths(on_disk)?,
            drv_hashes: match drv_hashes {
                Some(b) => wire::decode_drv_hashes(b)?,
                None => DrvHashCache::new(),
            },
        })
    }
}

/// The source tables of a run as an evaluator holds them.
pub(crate) fn shared_known(
    sources: HashMap<StorePath, SourceOrigin>,
    fetched: HashMap<StorePath, Arc<Fetched>>,
    on_disk: BTreeSet<StorePath>,
) -> SharedMap<StorePath, Known> {
    let known = SharedMap::default();
    for (p, origin) in sources {
        known.add(p, origin);
    }
    for (p, f) in fetched {
        known.add_fetched(p, f);
    }
    for p in on_disk {
        known.add_on_disk(p);
    }
    known
}

/// A validated cache entry's tables for a `--submit` replay, with the
/// derivations indexed in place. Decoding them all copies every ATerm of the
/// closure, and a replay whose roots are pruned reads none of them. That copy
/// grows with the closure, and a large nixpkgs or multi-host NixOS run has
/// well over 10,000 derivations.
pub struct LazyTables {
    entry: Entry,
    drvs: wire::DrvIndex,
    #[cfg(not(target_os = "wasi"))]
    hashes: Option<wire::DrvHashIndex>,
    #[cfg(not(target_os = "wasi"))]
    hash_cache: Mutex<DrvHashCache>,
    #[cfg(not(target_os = "wasi"))]
    known: SharedMap<StorePath, Known>,
}

impl LazyTables {
    /// `None` when a table does not decode, so that the caller discards the
    /// entry instead of failing each job that reads the table.
    fn open(entry: &Entry) -> Option<Self> {
        let drvs = wire::DrvIndex::build(entry.part_bytes(Part::Drvs)?)?;
        #[cfg(not(target_os = "wasi"))]
        let known = shared_known(
            wire::decode_sources(entry.part_bytes(Part::Sources)?)?,
            match entry.part_bytes(Part::Fetched) {
                Some(b) => wire::decode_fetched(b)?,
                None => HashMap::new(),
            },
            wire::decode_store_paths(entry.part_bytes(Part::OnDisk)?)?,
        );
        #[cfg(not(target_os = "wasi"))]
        let hashes = match entry.part_bytes(Part::DrvHashes) {
            Some(b) => Some(wire::DrvHashIndex::build(b)?),
            None => None,
        };
        Some(Self {
            entry: entry.clone(),
            drvs,
            #[cfg(not(target_os = "wasi"))]
            hashes,
            #[cfg(not(target_os = "wasi"))]
            hash_cache: Mutex::new(DrvHashCache::new()),
            #[cfg(not(target_os = "wasi"))]
            known,
        })
    }

    pub(crate) fn iter_drvs(&self) -> impl Iterator<Item = (StorePath, &[u8])> + '_ {
        let bytes = self.entry.part_bytes(Part::Drvs).unwrap_or_default();
        self.drvs.iter(bytes)
    }
}

#[cfg(not(target_os = "wasi"))]
impl LazyTables {
    pub(crate) fn aterm(&self, path: &StorePath) -> Option<&[u8]> {
        self.drvs.aterm(self.entry.part_bytes(Part::Drvs)?, path)
    }

    pub(crate) fn aterm_and_refs(&self, path: &StorePath) -> Option<(&[u8], BTreeSet<StorePath>)> {
        self.drvs
            .aterm_and_refs(self.entry.part_bytes(Part::Drvs)?, path)
    }

    pub(crate) fn cached_hash(&self, path: &StorePath) -> Option<Arc<DrvHash>> {
        let idx = self.hashes.as_ref()?;
        let bytes = self.entry.part_bytes(Part::DrvHashes)?;
        idx.get(bytes, path).map(Arc::new)
    }

    pub(crate) fn hash_cache(&self) -> &Mutex<DrvHashCache> {
        &self.hash_cache
    }

    pub(crate) fn known(&self) -> &SharedMap<StorePath, Known> {
        &self.known
    }
}

/// [`EvalTables`] encoded for an entry's parts.
pub(crate) struct Tables {
    pub drvs: Vec<u8>,
    pub sources: Vec<u8>,
    /// `None` when `builtins.fetchClosure` checked nothing.
    pub fetched: Option<Vec<u8>>,
    pub on_disk: Vec<u8>,
    /// `None` when no derivation modulo hashes were recorded.
    pub drv_hashes: Option<Vec<u8>>,
}

impl Tables {
    fn encode(
        drvs: &FxHashMap<StorePath, DrvInfo>,
        sources: &HashMap<StorePath, SourceOrigin>,
        fetched: &HashMap<StorePath, Arc<Fetched>>,
        on_disk: &BTreeSet<StorePath>,
        drv_hashes: &DrvHashCache,
    ) -> Tables {
        Tables {
            drvs: wire::encode_drvs(drvs),
            sources: wire::encode_sources(sources),
            fetched: (!fetched.is_empty()).then(|| wire::encode_fetched(fetched)),
            on_disk: wire::encode_store_paths(on_disk),
            drv_hashes: (!drv_hashes.is_empty()).then(|| wire::encode_drv_hashes(drv_hashes)),
        }
    }
}

/// What an evaluation leaves for its tracing-cache entry besides the output:
/// one shape for a process's own run and for the merged runs of several.
pub struct RecordedRun {
    pub(crate) obs: Vec<Obs>,
    /// The lint warnings, one per line.
    pub(crate) warnings: Vec<u8>,
    /// The top-level flake had a `nixConfig`.
    pub(crate) nix_config: bool,
    /// For a hit that uploads or dumps derivations.
    pub(crate) tables: Option<Tables>,
}

/// A run, or why it can make no entry.
pub type Recorded = Result<RecordedRun, &'static str>;

impl RecordedRun {
    /// One run out of those of several processes. The first that can make no
    /// entry decides for all, as the read set would be incomplete.
    pub(crate) fn merge(runs: impl IntoIterator<Item = Recorded>) -> Recorded {
        let mut obs = Vec::new();
        let mut warnings = Vec::new();
        let mut seen_warnings = HashSet::new();
        let mut nix_config = false;
        let mut tables: Option<EvalTables> = None;
        for run in runs {
            let run = run?;
            obs.extend(run.obs);
            for line in run.warnings.split_inclusive(|&b| b == b'\n') {
                if seen_warnings.insert(line.to_vec()) {
                    warnings.extend_from_slice(line);
                }
            }
            nix_config |= run.nix_config;
            if let Some(t) = run.tables {
                let got = EvalTables::decode(
                    &t.drvs,
                    &t.sources,
                    t.fetched.as_deref(),
                    &t.on_disk,
                    t.drv_hashes.as_deref(),
                )
                .ok_or("unreadable tables")?;
                let all = tables.get_or_insert_default();
                all.drvs.extend(got.drvs);
                // two processes may have found one path in different places: its
                // contents are the same, so either origin does
                all.sources.extend(got.sources);
                all.fetched.extend(got.fetched);
                all.on_disk.extend(got.on_disk);
                all.drv_hashes.absorb(got.drv_hashes);
            }
        }
        Ok(RecordedRun {
            obs: dedupe_obs(obs),
            warnings,
            nix_config,
            tables: tables.map(|t| {
                Tables::encode(&t.drvs, &t.sources, &t.fetched, &t.on_disk, &t.drv_hashes)
            }),
        })
    }
}

/// Takes the [`RecordedRun`] of an evaluator that another thread drives, once
/// its fibers have joined: until then a speculative one can still observe a
/// file or emit a diagnostic.
pub struct Recorder {
    trace: Trace,
    lints: Lints,
    session: Arc<Session>,
    tables: Option<(DrvState, SharedMap<StorePath, Known>)>,
    before: Option<u64>,
}

impl Evaluator {
    /// What this evaluator did so far, for [`Cache::write`].
    pub fn recorded(&self) -> Recorded {
        self.recorder(false).finish()
    }

    /// With `tables`, the run keeps them, for a hit that uploads or dumps
    /// derivations.
    pub fn recorder(&self, tables: bool) -> Recorder {
        Recorder {
            trace: self.trace().clone(),
            lints: self.lints.clone(),
            session: self.session().clone(),
            tables: tables.then(|| (self.drv.clone(), self.known.clone())),
            before: None,
        }
    }
}

impl Recorder {
    /// Refuses a run that printed a diagnostic after the first `before`
    /// lines, as a hit would not repeat it.
    pub fn since(mut self, before: u64) -> Recorder {
        self.before = Some(before);
        self
    }

    /// `Err` for a run that observed `currentTime` or called a fetcher.
    pub fn finish(self) -> Recorded {
        let _entered = self.session.enter();
        if (self.before).is_some_and(|n| self.session.log.diagnostic_lines() != n) {
            return Err("unrecorded evaluation diagnostic");
        }
        if !self.trace.is_cacheable() {
            return Err("uncacheable run");
        }
        let mut warnings = Vec::new();
        for w in self.lints.records() {
            warnings.extend_from_slice(w.as_bytes());
            warnings.push(b'\n');
        }
        let tables = match self.tables {
            Some((drv, known)) => {
                let drvs = wire::encode_drv_state(&drv).ok_or("cannot render derivation ATerm")?;
                let fetched = known.all_fetched();
                let drv_hashes = {
                    let hashes = drv.hash_cache.lock().unwrap();
                    (!hashes.is_empty()).then(|| wire::encode_drv_hashes(&hashes))
                };
                Some(Tables {
                    drvs,
                    sources: wire::encode_sources(&known.origins()),
                    fetched: (!fetched.is_empty()).then(|| wire::encode_fetched(&fetched)),
                    on_disk: wire::encode_store_paths(&known.on_disk()),
                    drv_hashes,
                })
            }
            None => None,
        };
        Ok(RecordedRun {
            obs: self.trace.take(),
            warnings,
            nix_config: ignored::nix_config_was_seen(),
            tables,
        })
    }
}

/// Store paths to build, each named by the attribute it was reached by.
type Roots = Vec<(StorePath, Option<String>)>;

/// Report a delayed miss in the session that performed the lookup.
pub(crate) struct Invalidation {
    session: Arc<Session>,
    reason: String,
    timing: Option<String>,
}

impl Drop for Invalidation {
    fn drop(&mut self) {
        let _entered = self.session.enter();
        log::invalidated(mem::take(&mut self.reason));
        if let Some(timing) = &self.timing {
            self.session.log.errln(timing);
        }
    }
}

/// The tracing cache for one run: where the entry lives and its key. See docs/explanation/caching.md.
pub struct Cache {
    pub store: store::Store,
    pub key: String,
    timings: bool,
    /// The generation of the entry this run reads, opened once. Everything a
    /// hit replays comes from it, so a sibling that publishes meanwhile
    /// cannot mix its parts into this run.
    entry: OnceLock<Opened>,
    invalidations: OnceLock<Box<Mutex<Vec<Invalidation>>>>,
}

/// A parent filter already validates the same tree and its selected members.
fn compact_filtered_copies(obs: &mut Vec<Obs>) {
    let mut parents = HashMap::new();
    let mut redundant = Vec::new();
    for (i, o) in obs.iter().enumerate() {
        let Obs::Tree {
            root,
            nar_hash,
            stat_hash,
            filtered: Some(f),
            newest,
        } = o
        else {
            continue;
        };
        let answer = (nar_hash, stat_hash, newest, &f.accepted);
        if f.seen_hash.is_some() {
            parents.insert(root, answer);
        } else if parents.get(root) == Some(&answer) {
            redundant.push(i);
        }
    }
    if !redundant.is_empty() {
        let mut redundant = redundant.into_iter().peekable();
        let mut i = 0;
        obs.retain(|_| {
            let keep = redundant.next_if_eq(&i).is_none();
            i += 1;
            keep
        });
    }
}

impl Cache {
    /// `None` when no cache store can be located, or when its directory is
    /// not iets's to write in.
    pub fn open(cache_dir: Option<&str>, key: Key, timings: bool) -> Option<Cache> {
        let store = store::Store::locate(cache_dir)?;
        if !cachefs::prepare(store.root(), Shape::Dirs, timings) {
            return None;
        }
        // before any evaluation records an `Env` observation
        cachefs::use_env_key(store.root());
        Some(Cache {
            store,
            key: key.finish(),
            timings,
            entry: OnceLock::new(),
            invalidations: OnceLock::new(),
        })
    }

    fn opened(&self) -> &Opened {
        self.entry.get_or_init(|| self.store.open(&self.key))
    }

    /// One part of the entry this run validated.
    pub fn part(&self, part: Part) -> Option<Vec<u8>> {
        self.part_bytes(part).map(<[u8]>::to_vec)
    }

    pub fn part_bytes(&self, part: Part) -> Option<&[u8]> {
        match self.opened() {
            Opened::Entry(e) => e.part_bytes(part),
            _ => None,
        }
    }

    /// Where this run's entry lives, for a caller that hands the entry to
    /// `iets cache paths` instead of deriving the key again. The file need
    /// not exist yet: a first run names the entry it is about to write.
    pub fn entry_path(&self) -> PathBuf {
        self.store.entry_dir(&self.key).join(store::ENTRY)
    }

    /// Validates the stored read set; true on a hit. A hit that refreshed
    /// stat fields publishes the entry again with the new read set. An entry
    /// that existed and no longer holds reports what changed; a run with no
    /// entry says nothing, because a first run invalidated nothing.
    ///
    /// The entry is opened once per [`Cache`], as one run looks its key up
    /// once: everything this run replays comes from that one generation.
    pub fn lookup(&self) -> bool {
        self.lookup_notifying(drop)
    }

    pub(crate) fn take_invalidations(&mut self) -> Vec<Invalidation> {
        self.invalidations.take().map_or_else(Vec::new, |pending| {
            pending.into_inner().unwrap_or_else(|e| e.into_inner())
        })
    }

    pub(crate) fn lookup_before_eval(&self) -> bool {
        self.lookup_notifying(|notice| {
            self.invalidations
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(notice);
        })
    }

    fn lookup_notifying(&self, notify: impl FnOnce(Invalidation)) -> bool {
        let t0 = Instant::now();
        let bad = || {
            self.discard_bad();
            false
        };
        let entry = match self.opened() {
            Opened::None => {
                if self.timings {
                    errln!("cache: miss (no entry)");
                }
                return false;
            }
            Opened::Bad => return bad(),
            Opened::Entry(e) => e,
        };
        let Some(mut obs) = entry.readset() else {
            return bad();
        };
        let threads = thread::available_parallelism().map_or(1, |n| n.get().min(4));
        let t_load = t0.elapsed();
        match validate::validate(&mut obs, threads) {
            Ok(r) => {
                // Evaluation messages can append to a file the expression reads.
                // Use the current identities, including any the validator refreshed.
                let mut files = obs
                    .iter()
                    .filter_map(|o| match o {
                        Obs::File { dev, ino, .. } => Some((*dev, *ino)),
                        _ => None,
                    })
                    .peekable();
                if files.peek().is_some()
                    && let Some(stderr) = sys::stderr_file_id()
                    // On Windows, an unavailable file identity is stored as zeros.
                    && (stderr == (0, 0) || files.any(|id| id == stderr || id == (0, 0)))
                {
                    return false;
                }
                if r.refreshed > 0 {
                    self.republish(entry, &wire::encode_readset(&obs));
                } else {
                    self.store.touch(&self.key);
                }
                if self.timings {
                    errln!(
                        "cache: hit, {} entries validated, {} rehashed, load {:.3}s, validate {:.3}s",
                        r.entries,
                        r.rehashed,
                        t_load.as_secs_f64(),
                        (t0.elapsed() - t_load).as_secs_f64()
                    );
                }
                true
            }
            Err(m) => {
                let session = Session::current();
                let timing = self.timings.then(|| {
                    format!(
                        "cache: miss ({}), {} entries, {:.3}s",
                        m.0,
                        obs.len(),
                        t0.elapsed().as_secs_f64()
                    )
                });
                notify(Invalidation {
                    session,
                    reason: m.0,
                    timing,
                });
                false
            }
        }
    }

    /// A hit that refreshed stat fields publishes the whole entry again, with
    /// the parts it validated and the new read set. The other parts come from
    /// the open generation, so a sibling's publish in between is not mixed in.
    fn republish(&self, entry: &Entry, readset: &[u8]) {
        let mut parts: Vec<_> = [
            Part::Warnings,
            Part::NixConfig,
            Part::Drvs,
            Part::Sources,
            Part::Fetched,
            Part::OnDisk,
            Part::DrvHashes,
            Part::Result,
            Part::OutputSizes,
        ]
        .into_iter()
        .filter_map(|p| Some((p, entry.part_bytes(p)?)))
        .collect();
        parts.push((Part::Readset, readset));
        let _ = self.store.publish(&self.key, &parts);
    }

    /// Drops the generation a miss read: the entry this run writes replaces
    /// it, so its bytes need not stay in memory while the run evaluates.
    pub fn release_read(&mut self) {
        self.entry.take();
    }

    /// Under `--timings`, why this run writes no entry.
    pub fn not_written(&self, why: &str) {
        if self.timings {
            errln!("cache: not written ({why})");
        }
    }

    /// Writes the entry of a successful run, with what it printed or built.
    pub fn write(&self, run: Recorded, result: &[u8]) {
        self.write_sized(run, result, &[]);
    }

    /// [`Cache::write`] for a command that builds: `roots` is the result, and
    /// the tables go with it, for [`Cache::read_build`].
    pub fn write_build(&self, ev: &Evaluator, roots: &[(StorePath, Option<String>)]) {
        self.write(ev.recorder(true).finish(), &wire::encode_roots(roots));
    }

    /// [`Cache::write`] with where each selection of `result` ends, for
    /// `iets eval`.
    pub fn write_sized(&self, run: Recorded, result: &[u8], output_sizes: &[u8]) {
        let run = match run {
            Ok(r) => r,
            Err(why) => return self.not_written(why),
        };
        let t0 = Instant::now();
        let mut obs = combine_regular_files(run.obs);
        compact_filtered_copies(&mut obs);
        let readset = wire::encode_readset(&obs);
        let mut parts: Vec<(Part, &[u8])> = Vec::with_capacity(6);
        if !run.warnings.is_empty() {
            parts.push((Part::Warnings, &run.warnings));
        }
        if run.nix_config {
            parts.push((Part::NixConfig, &[]));
        }
        if let Some(t) = &run.tables {
            parts.push((Part::Drvs, &t.drvs));
            parts.push((Part::Sources, &t.sources));
            if let Some(f) = &t.fetched {
                parts.push((Part::Fetched, f));
            }
            parts.push((Part::OnDisk, &t.on_disk));
            if let Some(h) = &t.drv_hashes {
                parts.push((Part::DrvHashes, h));
            }
        }
        if !output_sizes.is_empty() {
            parts.push((Part::OutputSizes, output_sizes));
        }
        parts.push((Part::Result, result));
        parts.push((Part::Readset, &readset));
        match self.store.publish(&self.key, &parts) {
            Ok(wrote) => {
                if self.timings {
                    if wrote && !obs.is_empty() {
                        errln!(
                            "cache: wrote {} entries, {:.3}s",
                            obs.len(),
                            t0.elapsed().as_secs_f64()
                        );
                    } else if !wrote {
                        errln!("cache: not written (a sibling holds the store lock)");
                    }
                }
            }
            Err(e) => log::line(&format!(
                "warning: cannot write cache entry {}: {e}",
                self.store.entry_dir(&self.key).display()
            )),
        }
        cachefs::maybe_sweep(self.store.root(), Shape::Dirs, self.timings);
    }

    /// Discards the opened entry after a caller rejected its payload bytes.
    pub fn discard_bad(&self) {
        self.store.discard(&self.key, self.opened());
        if self.timings {
            errln!("cache: miss (unreadable entry, discarded)");
        }
    }

    /// On a hit: the lint warnings the recorded run printed, to stderr.
    pub fn replay_warnings(&self) {
        if let Some(bytes) = self.part(Part::Warnings) {
            Session::current().log.err(&log::replay_lints(&bytes));
        }
    }

    /// On a hit: the warnings that wait for a `nixConfig`, when the recorded
    /// run's top-level flake had one. Classic mode replays no lints, but
    /// these come from its command line.
    pub fn replay_nix_config(&self) {
        if self.part(Part::NixConfig).is_some() {
            ignored::nix_config_seen();
        }
    }

    /// The recorded read set of a cached entry.
    pub fn read_readset(&self) -> Option<Vec<Obs>> {
        self.part_bytes(Part::Readset)
            .and_then(wire::decode_readset)
    }

    /// The drv table, source table, and fetched closures of a cached entry.
    pub fn read_tables(&self) -> Option<EvalTables> {
        let tables = (|| {
            EvalTables::decode(
                self.part_bytes(Part::Drvs)?,
                self.part_bytes(Part::Sources)?,
                self.part_bytes(Part::Fetched),
                self.part_bytes(Part::OnDisk)?,
                self.part_bytes(Part::DrvHashes),
            )
        })();
        if tables.is_none() {
            self.store.discard(&self.key, self.opened());
            if self.timings {
                errln!("cache: miss (unreadable tables, discarded)");
            }
        }
        tables
    }

    /// The tables of a cached entry, its derivations indexed in place.
    pub fn read_lazy_tables(&self) -> Option<LazyTables> {
        let tables = match self.opened() {
            Opened::Entry(e) => LazyTables::open(e),
            _ => None,
        };
        if tables.is_none() {
            self.store.discard(&self.key, self.opened());
            if self.timings {
                errln!("cache: miss (unreadable tables, discarded)");
            }
        }
        tables
    }

    /// The roots and tables of a `build` entry.
    pub fn read_build(&self) -> Option<(Roots, EvalTables)> {
        let Some(roots) = self.part_bytes(Part::Result).and_then(wire::decode_roots) else {
            self.discard_bad();
            return None;
        };
        Some((roots, self.read_tables()?))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::super::{file_obs, sha256};
    use super::*;
    #[cfg(unix)]
    use crate::sys::path_to_internal;
    use crate::trace::Filtered;
    use crate::{eval::EvalConfig, session};
    #[cfg(unix)]
    use std::{fs, os::unix::fs::symlink};
    use tempfile::tempdir;

    #[cfg(unix)]
    #[test]
    fn a_combined_file_preserves_kind_through_refresh_and_wire_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("module.nix");
        fs::write(&path, b"42").unwrap();
        let name = path_to_internal(&path);
        let bytes = file_obs(&name, &path.metadata().unwrap(), sha256(b"42"));
        let stat = |kind| Obs::Stat {
            path: name.clone(),
            follow: false,
            kind,
        };
        let mut obs = combine_regular_files(vec![stat(Kind::Regular), bytes.clone()]);
        assert!(matches!(obs.as_slice(), [Obs::File { follow: false, .. }]));
        let mixed = vec![
            bytes.clone(),
            obs[0].clone(),
            Obs::RevMapping {
                key: [0; 32],
                size: 0,
                hash: [0; 32],
            },
        ];
        assert_eq!(
            wire::decode_readset(&wire::encode_readset(&mixed)),
            Some(mixed)
        );
        fs::write(&path, b"77").unwrap();
        let other = file_obs(&name, &path.metadata().unwrap(), sha256(b"77"));
        let mut conflict = combine_regular_files(vec![stat(Kind::Regular), bytes.clone(), other]);
        assert!(validate::validate(&mut conflict, 1).is_err());
        fs::rename(&path, dir.path().join("previous")).unwrap();
        fs::write(&path, b"42").unwrap();
        assert_eq!(validate::validate(&mut obs, 1).unwrap().refreshed, 1);
        let target = dir.path().join("target");
        fs::rename(&path, &target).unwrap();
        symlink(&target, &path).unwrap();
        assert!(validate::validate(&mut obs, 1).is_err());
        assert!(validate::validate(&mut [bytes.clone()], 1).is_ok());

        let mut conflict =
            combine_regular_files(vec![bytes, stat(Kind::Regular), stat(Kind::Symlink)]);
        assert!(conflict.contains(&stat(Kind::Symlink)));
        assert!(validate::validate(&mut conflict, 1).is_err());
    }

    #[test]
    fn a_copy_is_covered_only_by_a_matching_earlier_filter() {
        let tree = |seen_hash, member| Obs::Tree {
            root: b"/src".to_vec(),
            nar_hash: [1; 32],
            stat_hash: [2; 32],
            filtered: Some(Filtered {
                seen_hash,
                accepted: vec![vec![member]],
            }),
            newest: None,
        };
        let parent = tree(Some([3; 32]), b'a');
        let other = tree(None, b'b');
        let later = tree(Some([3; 32]), b'b');
        let mut obs = vec![
            parent.clone(),
            tree(None, b'a'),
            other.clone(),
            later.clone(),
        ];
        compact_filtered_copies(&mut obs);
        assert_eq!(obs, [parent, other, later]);
    }

    #[test]
    fn eval_publication_observes_helpers_after_rendering() {
        let dir = tempdir().unwrap();
        let session = Session::new();
        let _entered = session.enter();
        let ev = EvalConfig::new()
            .session(session.clone())
            .trace(true)
            .build();
        let open = |key| Cache::open(dir.path().to_str(), Key::new(key), false).unwrap();
        let record = || ev.recorder(false).since(session.log.diagnostic_lines());
        let recorder = record();
        ev.trace().env(b"LATE_HELPER_INPUT");
        open("quiet").write(recorder.finish(), b"result");
        let readset = open("quiet").part(Part::Readset).unwrap();
        assert_eq!(wire::decode_readset(&readset).unwrap().len(), 1);

        let recorder = record();
        thread::spawn(session::bind(|| log::line("late diagnostic")))
            .join()
            .unwrap();
        open("diagnostic").write(recorder.finish(), b"result");
        assert!(open("diagnostic").part(Part::Result).is_none());
    }

    #[test]
    fn merged_runs_keep_each_warning_once_and_need_every_run() {
        let run = |warnings: &str, nix_config| {
            Ok(RecordedRun {
                obs: Vec::new(),
                warnings: warnings.into(),
                nix_config,
                tables: None,
            })
        };
        let merged = RecordedRun::merge([run("a\nb\n", false), run("b\nc\n", true)]);
        let merged = merged.ok().unwrap();
        assert_eq!(merged.warnings, b"a\nb\nc\n");
        assert!(merged.nix_config);
        let refused = RecordedRun::merge([run("", false), Err("uncacheable run")]);
        assert_eq!(refused.err(), Some("uncacheable run"));
    }

    #[test]
    fn refreshing_the_readset_preserves_fetched_closures() {
        let dir = tempdir().unwrap();
        let open = || Cache::open(dir.path().to_str(), Key::new("build"), false).unwrap();
        let cache = open();
        let parts: &[(Part, &[u8])] = &[
            (Part::Readset, b"old"),
            (Part::Fetched, b"fetched"),
            (Part::DrvHashes, b"hashes"),
        ];
        assert!(cache.store.publish(&cache.key, parts).unwrap());
        let Opened::Entry(entry) = cache.opened() else {
            panic!("expected the published entry");
        };
        cache.republish(entry, b"new");

        let next = open();
        assert_eq!(next.part(Part::Readset).as_deref(), Some(&b"new"[..]));
        assert_eq!(next.part(Part::Fetched).as_deref(), Some(&b"fetched"[..]));
        assert_eq!(next.part(Part::DrvHashes).as_deref(), Some(&b"hashes"[..]));
    }
}
