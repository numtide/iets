//! Getting what a batch of derivations needs onto the builder, over the
//! backend the builds themselves use.
//!
//! Two shapes. `PlanUpload` ships a `remote::plan::Plan` computed once, for
//! the commands that evaluate to a fixed set of roots before they build
//! anything (`iets build`, `nix-build`, `nix build`). `StreamUpload` is
//! incremental, for the eval-jobs walk that hands over jobs while it runs:
//! per batch it walks only the part of the closure it has not registered
//! yet. The walk is `remote::plan::walk`, stopped at paths already known
//! valid, because re-planning the whole closure per batch is quadratic on a
//! big `checks` set.
//!
//! Neither shape knows the transport: both speak `build::backend::Backend`,
//! so the same upload runs over the worker protocol and over `grpc://`.

use std::collections::{HashMap, HashSet};
use std::slice;
use std::time::{Duration, Instant};

use crate::builtins::derivation::DrvInfo;
use crate::error::{Error, Result};
use crate::eval::Known;
use crate::parallel::shared::SharedMap;
use crate::remote::closure;
use crate::remote::event::Event;
use crate::remote::plan::{self, Locator, Node, Object, Plan};
use crate::store::locate;
use crate::store::path::StorePath;
use crate::store::source::{SourceKind, SourceOrigin};

use super::backend::{Backend, Drv, Phase, PruneMode};

#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub batches: usize,
    pub queried: usize,
    pub added: usize,
    pub bytes: u64,
    pub substituted: usize,
    pub time: Duration,
}

impl Stats {
    pub fn merge(&mut self, o: Stats) {
        self.batches += o.batches;
        self.queried += o.queried;
        self.added += o.added;
        self.bytes += o.bytes;
        self.substituted += o.substituted;
        self.time += o.time;
    }
}

/// Registers everything `roots` need that the builder lacks.
pub trait Uploader {
    fn upload(
        &mut self,
        b: &mut dyn Backend,
        roots: &[StorePath],
        on_event: &mut dyn FnMut(Event),
    ) -> Result<Stats>;

    /// The derivations `roots` name, and with `deep` everything they need as
    /// well, references before referrers: what a backend that reports outputs
    /// itself, or schedules the builds itself, drives. The worker backend never
    /// asks, so neither walk costs anything there.
    fn drvs(&self, roots: &[StorePath], deep: bool) -> Result<Vec<Drv>>;

    /// The store for the upcoming upload was asked about `roots` already and
    /// holds `valid` of them.
    fn roots_answered(&mut self, roots: &[StorePath], valid: &HashSet<String>);
}

/// A closure planned once, uploaded as each batch needs it.
pub struct PlanUpload<'a> {
    pub plan: &'a Plan,
    pub locate: &'a Locator<'a>,
    answered: Option<(Vec<StorePath>, HashSet<String>)>,
}

impl<'a> PlanUpload<'a> {
    pub fn new(plan: &'a Plan, locate: &'a Locator<'a>) -> PlanUpload<'a> {
        PlanUpload {
            plan,
            locate,
            answered: None,
        }
    }
}

impl Uploader for PlanUpload<'_> {
    fn upload(
        &mut self,
        b: &mut dyn Backend,
        roots: &[StorePath],
        on_event: &mut dyn FnMut(Event),
    ) -> Result<Stats> {
        let answered = self.answered.take();
        if roots.is_empty() {
            return Ok(Stats::default());
        }
        let t0 = Instant::now();
        let plan = self.plan;
        let mut queried = 0;
        let valid = answered
            .as_ref()
            .filter(|(asked, _)| asked == roots)
            .map(|(_, valid)| valid);
        let prune_mode = b.prune_mode();
        let by_output = prune_mode != PruneMode::Derivation;
        let mut query = |paths: &[StorePath]| {
            queried += paths.len();
            b.query_valid(&paths.iter().collect::<Vec<_>>(), on_event)
        };
        let missing = match prune_mode {
            PruneMode::Derivation => plan.query_missing(roots, valid, &mut query)?,
            PruneMode::Outputs => plan.query_missing_by_output(roots, false, &mut query)?,
            PruneMode::OutputsAndInputDrvs => {
                plan.query_missing_by_output(roots, true, &mut query)?
            }
        };
        let (fetched, missing_sources): (Vec<StorePath>, Vec<StorePath>) = plan
            .sources
            .iter()
            .filter(|p| missing.contains(p))
            .cloned()
            .partition(|p| plan.fetched.contains_key(p));
        let missing_drvs: Vec<&Object> = if by_output {
            // Keep the pruned frontier (roots and direct input drvs of
            // unpruned drvs) so `--dry-run` can still emit `PrunedNode` stubs.
            let mut keep: HashSet<&StorePath> =
                roots.iter().filter(|p| p.is_derivation()).collect();
            for o in &plan.drvs {
                if let Object::Drv {
                    path, references, ..
                } = o
                    && missing.contains(path)
                {
                    keep.insert(path);
                    keep.extend(references.iter().filter(|r| r.is_derivation()));
                }
            }
            plan.drvs
                .iter()
                .filter(|o| keep.contains(o.store_path()))
                .collect()
        } else {
            plan.drvs
                .iter()
                .filter(|o| missing.contains(o.store_path()))
                .collect()
        };

        let t1 = Instant::now();
        let resolved = plan.resolve(&missing_sources, self.locate)?;
        b.note_upload(Phase {
            missing: missing_sources.len() + missing_drvs.len(),
            resolve: t1.elapsed(),
            resolve_paths: resolved.objects.len(),
            store_sources: resolved.store_sources,
        });

        b.substitute(&resolved.substitute, on_event)?;
        let fetched = closure::missing(&fetched, &|p| plan.fetched.get(p).cloned(), &mut |ps| {
            b.query_valid(ps, on_event)
        })?;
        let mut bytes = b.add_fetched(&fetched, on_event)?;

        let missing = registration_order(resolved.objects.iter().chain(missing_drvs));
        bytes += b.add_objects(&missing, on_event)?;
        Ok(Stats {
            batches: 1,
            queried,
            added: fetched.len() + missing.len(),
            bytes,
            substituted: resolved.substitute.len(),
            time: t0.elapsed(),
        })
    }

    fn roots_answered(&mut self, roots: &[StorePath], valid: &HashSet<String>) {
        self.answered = Some((roots.to_vec(), valid.clone()));
    }

    /// The plan is the closure of every root, in post-order already.
    fn drvs(&self, roots: &[StorePath], deep: bool) -> Result<Vec<Drv>> {
        let wanted: HashSet<&StorePath> = roots.iter().collect();
        Ok(self
            .plan
            .drvs
            .iter()
            .filter_map(|o| match o {
                Object::Drv { path, aterm, .. } if deep || wanted.contains(path) => Some(Drv {
                    path: path.clone(),
                    aterm: aterm.clone(),
                    parsed: self.plan.parsed.get(path).cloned(),
                    modulo: self.plan.modulo.get(path).cloned(),
                }),
                _ => None,
            })
            .collect())
    }
}

/// Text sources can reference derivations, so neither kind can always go first.
fn registration_order<'a>(objects: impl Iterator<Item = &'a Object>) -> Vec<&'a Object> {
    let mut pending: HashMap<&StorePath, &Object> = objects.map(|o| (o.store_path(), o)).collect();
    let roots: Vec<_> = pending.keys().copied().collect();
    let mut ordered = Vec::with_capacity(pending.len());
    let mut stack = Vec::new();
    for root in roots {
        stack.push((root, None));
        while let Some((path, done)) = stack.pop() {
            if let Some(object) = done {
                ordered.push(object);
                continue;
            }
            let Some(object) = pending.remove(path) else {
                continue;
            };
            stack.push((path, Some(object)));
            let references = match object {
                Object::Drv { references, .. }
                | Object::Source {
                    kind: SourceKind::Text { references },
                    ..
                } => references,
                _ => continue,
            };
            stack.extend(references.iter().map(|p| (p, None)));
        }
    }
    ordered
}

/// The incremental one: the evaluation's tables plus what the builder is
/// already known to hold.
pub struct StreamUpload {
    drvs: SharedMap<StorePath, DrvInfo>,
    sources: SharedMap<StorePath, Known>,
    valid: HashSet<StorePath>,
}

impl StreamUpload {
    pub fn new(
        drvs: SharedMap<StorePath, DrvInfo>,
        sources: SharedMap<StorePath, Known>,
    ) -> StreamUpload {
        StreamUpload {
            drvs,
            sources,
            valid: HashSet::new(),
        }
    }

    /// The drvs `roots` need and the sources they name, pruned at `known`
    /// (`plan::walk`).
    fn walk(
        &self,
        roots: &[StorePath],
        known: &HashSet<StorePath>,
    ) -> Result<(Vec<Node>, Vec<StorePath>)> {
        let (drvs, srcs, _) = plan::walk(roots, known, &|p| self.drvs.get(p), &|p| {
            self.sources.origin(p)?.text_refs().cloned()
        })?;
        Ok((drvs, srcs))
    }

    /// Where to read a source and how it was addressed: from the evaluation,
    /// else from the local store, else `None` and the builder substitutes it.
    fn source_info(&self, p: &StorePath) -> Result<Option<SourceOrigin>> {
        if let Some(origin) = self.sources.origin(p) {
            return Ok(Some(origin));
        }
        let found = locate::locate_in_store(slice::from_ref(p), &HashMap::new())?;
        Ok(found.into_iter().next().flatten())
    }
}

impl Uploader for StreamUpload {
    fn upload(
        &mut self,
        b: &mut dyn Backend,
        roots: &[StorePath],
        on_event: &mut dyn FnMut(Event),
    ) -> Result<Stats> {
        let t0 = Instant::now();
        let mut st = Stats {
            batches: 1,
            ..Stats::default()
        };
        // read on this machine, before the builder is asked anything
        let (drvs, srcs) = self.walk(roots, &self.valid).map_err(Error::local)?;
        let paths: Vec<&StorePath> = srcs.iter().chain(drvs.iter().map(|d| &d.0)).collect();
        if paths.is_empty() {
            st.time = t0.elapsed();
            return Ok(st);
        }
        st.queried = paths.len();
        let valid = b.query_valid(&paths, on_event)?;

        let t1 = Instant::now();
        let mut objects: Vec<Object> = Vec::new();
        let mut substitute: Vec<StorePath> = Vec::new();
        let mut fetched: Vec<StorePath> = Vec::new();
        for p in &srcs {
            if valid.contains(p.base_name()) {
                continue;
            }
            if self.sources.fetched(p).is_some() {
                fetched.push(p.clone());
                continue;
            }
            match self.source_info(p).map_err(Error::local)? {
                Some(info) => objects.push(
                    Object::source(p.clone(), info)
                        .map_err(|e| Error::io(format!("cannot dump '{p}'"), e).local())?,
                ),
                None => substitute.push(p.clone()),
            }
        }
        let missing_drvs = drvs
            .iter()
            .filter(|(p, _, _)| !valid.contains(p.base_name()))
            .count();
        b.note_upload(Phase {
            missing: objects.len() + substitute.len() + missing_drvs,
            resolve: t1.elapsed(),
            resolve_paths: objects.len(),
            // A streamed batch never prints `--timings`.
            store_sources: 0,
        });

        // A path registers only once its references are valid, so the
        // substituted sources must land before the drvs that name them.
        st.substituted = substitute.len();
        b.substitute(&substitute, on_event)?;
        let fetched = closure::missing(&fetched, &|p| self.sources.fetched(p), &mut |ps| {
            b.query_valid(ps, on_event)
        })?;
        st.bytes = b.add_fetched(&fetched, on_event)?;

        for (path, aterm, references) in &drvs {
            if valid.contains(path.base_name()) {
                continue;
            }
            objects.push(Object::drv(path.clone(), aterm.clone(), references.clone()));
        }
        let refs = registration_order(objects.iter());
        st.bytes += b.add_objects(&refs, on_event)?;
        st.added = fetched.len() + objects.len();
        self.valid.extend(srcs);
        self.valid.extend(drvs.into_iter().map(|d| d.0));
        st.time = t0.elapsed();
        Ok(st)
    }

    /// A held root prunes the walk at it, as a registered one does.
    fn roots_answered(&mut self, roots: &[StorePath], valid: &HashSet<String>) {
        let held = roots.iter().filter(|r| valid.contains(r.base_name()));
        self.valid.extend(held.cloned());
    }

    fn drvs(&self, roots: &[StorePath], deep: bool) -> Result<Vec<Drv>> {
        if !deep {
            return roots
                .iter()
                .map(|p| {
                    plan::load_drv(p, &|p| self.drvs.get(p)).map(|(aterm, ..)| Drv {
                        path: p.clone(),
                        aterm,
                        parsed: None,
                        modulo: None,
                    })
                })
                .collect();
        }
        // No pruning: a derivation whose `.drv` the store already has still
        // needs building when its outputs are missing.
        let (drvs, _) = self.walk(roots, &HashSet::new())?;
        Ok(drvs
            .into_iter()
            .map(|(path, aterm, _)| Drv {
                path,
                aterm,
                parsed: None,
                modulo: None,
            })
            .collect())
    }
}
