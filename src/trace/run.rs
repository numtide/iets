//! The tracing cache for one command run: the key a subcommand's arguments
//! make, the lookup, and the entry it writes.

use std::collections::HashMap;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use crate::builtins::derivation::DrvInfo;
use crate::cachefs::{self, Shape};
use crate::eval::{Evaluator, Known};
use crate::ignored;
use crate::lint::Lints;
use crate::log;
use crate::parallel::shared::SharedMap;
use crate::remote::plan::Inputs;
use crate::session::Session;
use crate::store::narinfo::Fetched;
use crate::store::path::StorePath;
use crate::store::source::SourceOrigin;
use crate::syntax::symbol::FxHashMap;
use crate::sys;
use crate::trace::key::Key;
use crate::trace::store::{self, Entry, Opened, Part};
use crate::trace::{Kind, Obs, Trace, validate, wire};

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
}

impl EvalTables {
    pub(crate) fn encode(&self) -> Tables {
        Tables::encode(&self.drvs, &self.sources, &self.fetched)
    }

    /// `fetched` is `None` when the entry has no fetched closures.
    pub(crate) fn decode(drvs: &[u8], sources: &[u8], fetched: Option<&[u8]>) -> Option<Self> {
        Some(EvalTables {
            drvs: wire::decode_drvs(drvs)?,
            sources: wire::decode_sources(sources)?,
            fetched: match fetched {
                Some(b) => wire::decode_fetched(b)?,
                None => HashMap::new(),
            },
        })
    }
}

/// The tables an evaluation is building, before they are encoded.
pub(crate) type Shared<'a> = (
    &'a SharedMap<StorePath, DrvInfo>,
    &'a SharedMap<StorePath, Known>,
);

/// [`EvalTables`] encoded for an entry's parts.
pub(crate) struct Tables {
    pub drvs: Vec<u8>,
    pub sources: Vec<u8>,
    /// `None` when `builtins.fetchClosure` checked nothing.
    pub fetched: Option<Vec<u8>>,
}

impl Tables {
    fn encode(
        drvs: &FxHashMap<StorePath, DrvInfo>,
        sources: &HashMap<StorePath, SourceOrigin>,
        fetched: &HashMap<StorePath, Arc<Fetched>>,
    ) -> Tables {
        Tables {
            drvs: wire::encode_drvs(drvs),
            sources: wire::encode_sources(sources),
            fetched: (!fetched.is_empty()).then(|| wire::encode_fetched(fetched)),
        }
    }

    pub(crate) fn of((drvs, known): Shared<'_>) -> Tables {
        Tables::encode(&drvs.lock(), &known.origins(), &known.all_fetched())
    }
}

/// What a `build` entry holds besides its read set.
pub struct BuildTables {
    pub roots: Vec<(StorePath, Option<String>)>,
    pub drvs: FxHashMap<StorePath, DrvInfo>,
    pub sources: HashMap<StorePath, SourceOrigin>,
    pub fetched: HashMap<StorePath, Arc<Fetched>>,
}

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

impl BuildTables {
    pub(crate) fn inputs(&self) -> Inputs<'_> {
        Inputs {
            drvs: &self.drvs,
            sources: &self.sources,
            fetched: &self.fetched,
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

    pub(crate) fn part_bytes(&self, part: Part) -> Option<&[u8]> {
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
            Part::Result,
            Part::OutputSizes,
        ]
        .into_iter()
        .filter_map(|p| Some((p, entry.part_bytes(p)?)))
        .collect();
        parts.push((Part::Readset, readset));
        let _ = self.store.publish(&self.key, &parts);
    }

    /// Stdout streams from the demand fiber. Its speculative workers can still
    /// observe a file or emit a diagnostic until the evaluation has joined.
    pub(crate) fn finish_eval(
        self,
        ev: &Evaluator,
        before: u64,
    ) -> impl FnOnce(&[u8], &[u8]) + Send + 'static + use<> {
        self.finish_eval_tables(ev, before, false)
    }

    /// Like [`Cache::finish_eval`], optionally recording the drv, source, and
    /// fetched-closure tables after all fibers have joined.
    pub(crate) fn finish_eval_tables(
        mut self,
        ev: &Evaluator,
        before: u64,
        with_tables: bool,
    ) -> impl FnOnce(&[u8], &[u8]) + Send + 'static + use<> {
        self.release_read();
        let trace = ev.trace().clone();
        // The worker has not evaluated yet, so its local lint caches are empty.
        let lints = ev.lints.clone();
        let session = ev.session().clone();
        let tables = with_tables.then(|| (ev.drv.drvs.clone(), ev.known.clone()));
        move |result, sizes| {
            let _entered = session.enter();
            if session.log.diagnostic_lines() == before {
                self.write_result(
                    &trace,
                    &lints,
                    result,
                    tables.as_ref().map(|(d, k)| (d, k)),
                    sizes,
                );
            } else {
                self.not_written("unrecorded evaluation diagnostic");
            }
        }
    }

    /// Drops the generation a miss read: the entry this run writes replaces
    /// it, so its bytes need not stay in memory while the run evaluates.
    pub fn release_read(&mut self) {
        self.entry.take();
    }

    /// Writes the entry after a successful run; a run that observed
    /// `currentTime` or called a fetcher writes nothing. `tables` adds the
    /// drv and source tables, which only a `build` hit reads back.
    pub fn write(&self, ev: &Evaluator, result: &[u8], tables: bool) {
        let shared = tables.then_some((&ev.drv.drvs, &ev.known));
        self.write_result(ev.trace(), &ev.lints, result, shared, &[]);
    }

    /// Under `--timings`, why this run writes no entry.
    pub fn not_written(&self, why: &str) {
        if self.timings {
            errln!("cache: not written ({why})");
        }
    }

    fn write_result(
        &self,
        trace: &Trace,
        lints: &Lints,
        result: &[u8],
        tables: Option<Shared<'_>>,
        output_sizes: &[u8],
    ) {
        if !trace.is_cacheable() {
            self.not_written("uncacheable run");
            return;
        }
        let mut obs = combine_regular_files(trace.take());
        compact_filtered_copies(&mut obs);
        let tables = tables.map(Tables::of);
        self.write_encoded(
            &obs,
            &encode_lint_warnings(lints),
            ignored::nix_config_was_seen(),
            result,
            tables.as_ref(),
            output_sizes,
        );
    }

    /// Writes a cache entry from pre-merged observations and optional tables
    /// (for multi-process commands such as `eval-jobs`).
    pub fn write_merged(
        &self,
        obs: &[Obs],
        warnings: &[u8],
        nix_config: bool,
        result: &[u8],
        tables: Option<&EvalTables>,
    ) {
        let mut obs = combine_regular_files(obs.to_vec());
        compact_filtered_copies(&mut obs);
        let tables = tables.map(EvalTables::encode);
        self.write_encoded(&obs, warnings, nix_config, result, tables.as_ref(), &[]);
    }

    fn write_encoded(
        &self,
        obs: &[Obs],
        warnings: &[u8],
        nix_config: bool,
        result: &[u8],
        tables: Option<&Tables>,
        output_sizes: &[u8],
    ) {
        let t0 = Instant::now();
        let readset = wire::encode_readset(obs);
        let mut parts: Vec<(Part, &[u8])> = Vec::with_capacity(6);
        if !warnings.is_empty() {
            parts.push((Part::Warnings, warnings));
        }
        if nix_config {
            parts.push((Part::NixConfig, &[]));
        }
        if let Some(t) = tables {
            parts.push((Part::Drvs, &t.drvs));
            parts.push((Part::Sources, &t.sources));
            if let Some(f) = &t.fetched {
                parts.push((Part::Fetched, f));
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

    /// [`Cache::write`] for a command that builds: `roots` is the result, and
    /// the tables go with it, for [`Cache::read_build`].
    pub fn write_build(&self, ev: &Evaluator, roots: &[(StorePath, Option<String>)]) {
        self.write(ev, &wire::encode_roots(roots), true);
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

    /// The drv table, source table, and fetched closures of a cached entry.
    pub fn read_tables(&self) -> Option<EvalTables> {
        let tables = (|| {
            EvalTables::decode(
                &self.part(Part::Drvs)?,
                &self.part(Part::Sources)?,
                self.part(Part::Fetched).as_deref(),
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

    /// The roots, drv table, source table and fetched closures of a `build`
    /// entry.
    pub fn read_build(&self) -> Option<BuildTables> {
        let Some(roots) = self.part(Part::Result).and_then(|b| wire::decode_roots(&b)) else {
            self.discard_bad();
            return None;
        };
        let t = self.read_tables()?;
        Some(BuildTables {
            roots,
            drvs: t.drvs,
            sources: t.sources,
            fetched: t.fetched,
        })
    }
}

pub(crate) fn encode_lint_warnings(lints: &Lints) -> Vec<u8> {
    let mut warnings = Vec::new();
    for w in lints.records() {
        warnings.extend_from_slice(w.as_bytes());
        warnings.push(b'\n');
    }
    warnings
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
        let finish = |key| open(key).finish_eval(&ev, session.log.diagnostic_lines());
        let write = finish("quiet");
        ev.trace().env(b"LATE_HELPER_INPUT");
        write(b"result", &[]);
        let readset = open("quiet").part(Part::Readset).unwrap();
        assert_eq!(wire::decode_readset(&readset).unwrap().len(), 1);

        let write = finish("diagnostic");
        thread::spawn(session::bind(|| log::line("late diagnostic")))
            .join()
            .unwrap();
        write(b"result", &[]);
        assert!(open("diagnostic").part(Part::Result).is_none());
    }

    #[test]
    fn refreshing_the_readset_preserves_fetched_closures() {
        let dir = tempdir().unwrap();
        let open = || Cache::open(dir.path().to_str(), Key::new("build"), false).unwrap();
        let cache = open();
        let parts: &[(Part, &[u8])] = &[(Part::Readset, b"old"), (Part::Fetched, b"fetched")];
        assert!(cache.store.publish(&cache.key, parts).unwrap());
        let Opened::Entry(entry) = cache.opened() else {
            panic!("expected the published entry");
        };
        cache.republish(entry, b"new");

        let next = open();
        assert_eq!(next.part(Part::Readset).as_deref(), Some(&b"new"[..]));
        assert_eq!(next.part(Part::Fetched).as_deref(), Some(&b"fetched"[..]));
    }
}
