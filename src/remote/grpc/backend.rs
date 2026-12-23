//! `grpc://` as one of the dispatcher's backends (`build::backend`).
//!
//! Where the worker protocol sends one `BuildPathsWithResults` per ready set,
//! this fans the set out. The store builds one derivation per
//! `BuildDerivation` call, so the client walks the batch's whole derivation
//! closure, dependencies first, up to `min(max-builds, max-jobs)` in flight.
//! Each derivation goes to the scheduler first (`sched.rs`), which names the
//! worker or answers that the cache has it. Every call knows its derivation,
//! so its `log_line` and `phase` events carry the drv path and the renderer
//! keys its per-build buffers on them.
//!
//! Outputs land in the farm's binary cache, not in a local store, so an
//! out-link needs them registered locally first (docs/reference/builders.md).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::build::backend::{self, Backend, Batch, Phase, Status, add_roots, link_targets, local};
use crate::build::fanout;
use crate::error::{Error, Result};
use crate::log::{
    self, ACT_BUILD, ACT_BUILD_WAITING, ACT_BUILDS, ACT_COPY_PATH, ACT_COPY_PATHS, ACT_REALISE,
    ACT_UNKNOWN, Activity, LVL_ERROR, LVL_INFO, LVL_TALKATIVE, RES_PROGRESS,
};
use crate::remote::copy::Copying;
use crate::remote::event::{Event, Started, Stopped};
use crate::remote::plan::{self, Object, Plan};
use crate::remote::worker::{Connection, failed_event};
use crate::store::drv::{Derivation, InputNode};
use crate::store::path::StorePath;
use crate::store::resolve::{resolve, should_resolve};

use super::build::{self, Limits, Objects, Timings};
use super::drvwire::{BuildResult, basic_input_srcs};
use super::sched::Sched;
use super::{Client, GrpcConfig};

pub struct Grpc {
    c: Client,
    t: Timings,
    /// Everything this run uploaded, so a `NOT_FOUND` retry can re-send one
    /// derivation's closure.
    objects: Objects,
    /// The derivations the submitted batches named, for their output paths,
    /// and the dynamic ones that their builds produced.
    drvs: BTreeMap<StorePath, Derivation>,
    /// The output paths that the builds gave, for the derivations that name
    /// none.
    realised: Mutex<Realised>,
    limits: Limits,
}

impl Grpc {
    pub fn open(cfg: &GrpcConfig, limits: Limits) -> Result<Grpc> {
        let c = Client::open(cfg)?;
        Ok(Grpc {
            t: Timings {
                common: backend::Timings {
                    trusted: c.info.trusted,
                    ..Default::default()
                },
                calls: 1,
                ..Timings::default()
            },
            c,
            objects: Objects::default(),
            drvs: BTreeMap::new(),
            realised: Mutex::default(),
            limits,
        })
    }
}

/// The paths that only a build gives: a floating content-addressed output
/// from the build result, a deferred one from the resolved derivation. Keyed
/// by the derivation the batch names, whatever the farm built in its place.
#[derive(Default)]
struct Realised(HashMap<StorePath, BTreeMap<String, StorePath>>);

impl Realised {
    fn get(&self, drv: &StorePath, output: &str) -> Option<&StorePath> {
        self.0.get(drv)?.get(output)
    }
}

/// The path of `drv!output`: the one the derivation names, else the one its
/// build gave.
fn output_of(
    drvs: &BTreeMap<StorePath, Derivation>,
    realised: &Realised,
    drv: &StorePath,
    output: &str,
) -> Option<StorePath> {
    build::output_path(drvs, drv, output).or_else(|| realised.get(drv, output).cloned())
}

/// One use of a dynamic derivation: `producer!output` is a `.drv`, and a job
/// reads the outputs `wanted` of that one.
struct Dynamic {
    producer: StorePath,
    /// The `.drv`, once a derivation or a build names it.
    produced: Option<StorePath>,
    wanted: Vec<String>,
}

fn dynamic_inputs(
    drv: &Derivation,
    output_of: &dyn Fn(&StorePath, &str) -> Option<StorePath>,
) -> Vec<Dynamic> {
    let mut out = Vec::new();
    let mut stack: Vec<(StorePath, &InputNode)> = (drv.input_drvs.iter())
        .filter(|(_, node)| !node.children.is_empty())
        .map(|(path, node)| (path.clone(), node))
        .collect();
    while let Some((producer, node)) = stack.pop() {
        for (output, child) in &node.children {
            let produced = output_of(&producer, output);
            if let Some(next) = &produced
                && !child.children.is_empty()
            {
                stack.push((next.clone(), child));
            }
            out.push(Dynamic {
                producer: producer.clone(),
                produced,
                wanted: (child.outputs.iter().chain(child.children.keys()))
                    .cloned()
                    .collect(),
            });
        }
    }
    out
}

/// What one job waits for.
struct Deps {
    /// Its input derivations, and the derivations those produced.
    all: Vec<StorePath>,
    /// It reads a derivation that a job not yet run produces: nobody can
    /// say in this round what to build for it.
    waits: bool,
}

fn deps(
    drvs: &BTreeMap<StorePath, Derivation>,
    realised: &Realised,
    todo: &BTreeSet<StorePath>,
    path: &StorePath,
) -> Deps {
    let drv = &drvs[path];
    let dynamic = dynamic_inputs(drv, &|d, o| output_of(drvs, realised, d, o));
    let waits = dynamic.iter().any(|d| todo.contains(&d.producer));
    let mut all: Vec<StorePath> = (drv.input_drvs.keys().cloned())
        .chain(dynamic.into_iter().filter_map(|d| d.produced))
        .collect();
    all.sort_unstable();
    all.dedup();
    Deps { all, waits }
}

/// The derivations of the closure of `roots` that the farm must build.
fn plan_builds(
    c: &mut Client,
    t: &mut Timings,
    drvs: &BTreeMap<StorePath, Derivation>,
    roots: &[(StorePath, Vec<String>)],
) -> Result<BTreeSet<StorePath>> {
    let roots = roots
        .iter()
        .map(|(path, outputs)| {
            drvs.get_key_value(path)
                .map(|(k, _)| (k, outputs.as_slice()))
                .ok_or_else(|| {
                    Error::Plan(format!("'{path}' is not in the batch's closure")).local()
                })
        })
        .collect::<Result<Vec<_>>>()?;
    let needs = missing_drvs(drvs, &roots, &mut |paths, mode| {
        build::query_outputs(c, paths, mode, t)
    })?;
    Ok(needs.into_iter().cloned().collect())
}

/// Loads the derivations that finished builds produced, which only the farm
/// holds, and plans what the jobs of `todo` read of them. A job that reads an
/// output such a derivation does not have fails, and no other job with it.
/// Returns how many jobs that added.
#[allow(clippy::too_many_arguments)]
fn plan_dynamic(
    c: &mut Client,
    t: &mut Timings,
    drvs: &mut BTreeMap<StorePath, Derivation>,
    realised: &Mutex<Realised>,
    todo: &mut BTreeSet<StorePath>,
    verdicts: &mut Verdicts,
    planned: &mut HashSet<(StorePath, Vec<String>)>,
    on_event: &mut dyn FnMut(Event),
) -> Result<usize> {
    let mut added = 0;
    loop {
        let ready: Vec<(StorePath, (StorePath, Vec<String>))> = {
            let realised = realised.lock().unwrap();
            (todo.iter())
                .flat_map(|p| {
                    dynamic_inputs(&drvs[p], &|d, o| output_of(drvs, &realised, d, o))
                        .into_iter()
                        .map(move |d| (p, d))
                })
                .filter(|(_, d)| !todo.contains(&d.producer))
                .filter_map(|(p, d)| Some((p.clone(), (d.produced?, d.wanted))))
                .filter(|(_, want)| !planned.contains(want))
                .collect()
        };
        if ready.is_empty() {
            return Ok(added);
        }
        for (reader, want) in ready {
            if !todo.contains(&reader) {
                continue;
            }
            let (produced, wanted) = &want;
            if !drvs.contains_key(produced) {
                let fetched = build::fetch_drvs(c, produced, &|p| drvs.contains_key(p), t)?;
                drvs.extend(build::drv_table(&fetched)?);
            }
            let lacks = drvs
                .get(produced)
                .and_then(|drv| (wanted.iter()).find(|name| !drv.outputs.contains_key(*name)));
            if let Some(name) = lacks {
                let e = Error::Plan(format!("'{produced}' has no output '{name}'"));
                todo.remove(&reader);
                verdicts.set(reader, Some(&misc_failure(&e)), on_event);
                continue;
            }
            if !planned.insert(want.clone()) {
                continue;
            }
            for path in plan_builds(c, t, drvs, &[want])? {
                if !verdicts.done.contains(&path) && todo.insert(path) {
                    added += 1;
                }
            }
        }
    }
}

/// What became of the jobs of a batch so far.
struct Verdicts {
    /// One per derivation the caller asked for.
    out: HashMap<String, Status>,
    done: HashSet<StorePath>,
    failed: HashSet<StorePath>,
}

impl Verdicts {
    /// A failure goes on the job when the caller asked for the derivation,
    /// else out as an event: the renderer still wants the verdict of a
    /// dependency. `None`: the fan-out never reached the job.
    fn set(&mut self, path: StorePath, res: Option<&BuildResult>, on_event: &mut dyn FnMut(Event)) {
        let failure = match res {
            Some(res) if res.success() => None,
            Some(res) => Some((
                format!("status {}: {}", res.status, res.error_msg),
                log::build_exit(res.status, &res.error_msg),
            )),
            None => Some(("the farm never reached this derivation".to_string(), 1)),
        };
        if let Some((reason, exit)) = failure {
            let drv = path.to_string();
            match self.out.get_mut(&drv) {
                Some(slot) => *slot = Status::failed(reason, exit),
                None => on_event(failed_event(&drv, &reason)),
            }
            self.failed.insert(path.clone());
        }
        self.done.insert(path);
    }

    /// Takes the jobs out of `todo` that need one that failed in an earlier
    /// round: a fan-out only stops the dependants of its own jobs.
    fn block(
        &mut self,
        drvs: &BTreeMap<StorePath, Derivation>,
        realised: &Mutex<Realised>,
        todo: &mut BTreeSet<StorePath>,
        on_event: &mut dyn FnMut(Event),
    ) {
        let mut hit = !self.failed.is_empty();
        while hit {
            let stopped: Vec<(StorePath, StorePath)> = {
                let realised = realised.lock().unwrap();
                (todo.iter())
                    .filter_map(|p| {
                        let deps = deps(drvs, &realised, todo, p);
                        let dep = deps.all.into_iter().find(|d| self.failed.contains(d))?;
                        Some((p.clone(), dep))
                    })
                    .collect()
            };
            hit = !stopped.is_empty();
            for (path, dep) in stopped {
                todo.remove(&path);
                self.set(path, Some(&blocked(&dep)), on_event);
            }
        }
    }
}

/// 10 = DependencyFailed.
fn blocked(dep: &StorePath) -> BuildResult {
    BuildResult {
        status: 10,
        error_msg: format!("dependency '{dep}' failed"),
        ..BuildResult::default()
    }
}

/// The paths a successful build gave the outputs of `drv` that had none.
/// `built` is what the farm built: `drv` itself, or `drv` resolved.
fn record(
    realised: &Mutex<Realised>,
    path: &StorePath,
    drv: &Derivation,
    built: &Derivation,
    res: &BuildResult,
) -> Result<()> {
    for (name, output) in &drv.outputs {
        if output.path(&drv.name, name)?.is_some() {
            continue;
        }
        let resolved = match built.outputs.get(name) {
            Some(o) => o.path(&built.name, name)?,
            None => None,
        };
        let Some(out) = resolved.or_else(|| res.built_outputs.get(name).cloned()) else {
            return Err(Error::Protocol(format!(
                "'{path}': the builder did not report the path of output '{name}'"
            )));
        };
        let mut realised = realised.lock().unwrap();
        (realised.0.entry(path.clone()).or_default()).insert(name.clone(), out);
    }
    Ok(())
}

/// The outputs that the batch reads of each derivation: the ones a root is
/// asked for (none named: all of them), and the ones a derivation to build
/// reads of an input.
fn outputs_read<'a>(
    drvs: &'a BTreeMap<StorePath, Derivation>,
    roots: impl Iterator<Item = &'a (StorePath, Vec<String>)>,
    readers: impl Iterator<Item = &'a StorePath>,
) -> HashMap<&'a StorePath, BTreeSet<&'a str>> {
    let mut read: HashMap<&StorePath, BTreeSet<&str>> = HashMap::new();
    for (path, outputs) in roots {
        let names = read.entry(path).or_default();
        match (outputs.as_slice(), drvs.get(path)) {
            ([], Some(drv)) => names.extend(drv.outputs.keys().map(String::as_str)),
            _ => names.extend(outputs.iter().map(String::as_str)),
        }
    }
    for reader in readers {
        for (input, node) in &drvs[reader].input_drvs {
            let names = node.outputs.iter().chain(node.children.keys());
            (read.entry(input).or_default()).extend(names.map(String::as_str));
        }
    }
    read
}

/// The paths of the outputs `names` of `drv`, when it names them all.
fn known_paths(drv: &Derivation, names: Option<&BTreeSet<&str>>) -> Result<Option<Vec<StorePath>>> {
    let mut paths = Vec::new();
    for (name, output) in &drv.outputs {
        if names.is_some_and(|names| !names.contains(name.as_str())) {
            continue;
        }
        match output.path(&drv.name, name)? {
            Some(path) => paths.push(path),
            None => return Ok(None),
        }
    }
    Ok(Some(paths).filter(|paths| !paths.is_empty()))
}

/// 2 = AlreadyValid.
fn already_valid() -> BuildResult {
    BuildResult {
        status: 2,
        ..BuildResult::default()
    }
}

/// A `Want` and a `BuildDerivation` per derivation of the batch's closure, at
/// most `max-builds` in flight, a derivation only once its inputs are done.
/// Derivations whose outputs the store already reports valid are skipped. The
/// planner batches checks for output paths before scheduling any builds.
/// A derivation that reads an output with no path before its build goes
/// resolved (`store::resolve`): a worker knows paths, not their derivations.
/// One round, plus one per producer of a dynamic derivation to wait for.
#[allow(clippy::too_many_arguments)]
fn build_batch(
    c: &mut Client,
    t: &mut Timings,
    objects: &Objects,
    drvs: &mut BTreeMap<StorePath, Derivation>,
    realised: &Mutex<Realised>,
    batch: &Batch<'_>,
    limits: Limits,
    on_event: &mut dyn FnMut(Event),
) -> Result<HashMap<String, Status>> {
    let out: HashMap<String, Status> = batch
        .jobs
        .iter()
        .map(|j| (j.drv.to_string(), Status::ok()))
        .collect();
    let roots: Vec<(StorePath, Vec<String>)> = (batch.jobs.iter())
        .map(|j| (j.drv.clone(), j.outputs.clone()))
        .collect();
    let mut todo = plan_builds(c, t, drvs, &roots)?;
    t.drvs += todo.len();
    t.drvs_cached += drvs.len() - todo.len();
    if todo.is_empty() {
        return Ok(out);
    }

    let sched = Sched::open(c)?;
    let calls = AtomicUsize::new(0);
    // no daemon to report, so the activities of build/worker.cc come from here
    let _realise = Activity::new(LVL_ERROR, ACT_REALISE, "", vec![]);
    let builds = Activity::new(LVL_ERROR, ACT_BUILDS, "", vec![]);
    let _substitutions = Activity::new(LVL_ERROR, ACT_COPY_PATHS, "", vec![]);
    let counts = Mutex::new([0u64, todo.len() as u64, 0, 0]);
    let progress = |f: &dyn Fn(&mut [u64; 4])| {
        let mut n = counts.lock().unwrap();
        f(&mut n);
        builds.result(RES_PROGRESS, n.iter().map(|&v| v.into()).collect());
    };
    let url = c.cfg.url();
    // Two derivations can resolve to one, and the scheduler knows a `Want`
    // by its derivation: the second waits for the result of the first.
    let once: Mutex<HashMap<StorePath, Arc<OnceLock<BuildResult>>>> = Mutex::default();
    let mut verdicts = Verdicts {
        out,
        done: HashSet::new(),
        failed: HashSet::new(),
    };
    let mut planned = HashSet::new();

    while !todo.is_empty() {
        verdicts.block(drvs, realised, &mut todo, on_event);
        let failed = verdicts.failed.len();
        let added = plan_dynamic(
            c,
            t,
            drvs,
            realised,
            &mut todo,
            &mut verdicts,
            &mut planned,
            on_event,
        )?;
        if added > 0 {
            t.drvs += added;
            progress(&|n| n[1] += added as u64);
        }
        if added > 0 || verdicts.failed.len() > failed {
            verdicts.block(drvs, realised, &mut todo, on_event);
        }

        let drvs = &*drvs;
        let (paths, graph) = {
            let realised = realised.lock().unwrap();
            let deps: BTreeMap<&StorePath, Deps> = (todo.iter())
                .map(|p| (p, deps(drvs, &realised, &todo, p)))
                .collect();
            let mut later: HashSet<&StorePath> = (deps.iter())
                .filter(|(_, d)| d.waits)
                .map(|(p, _)| *p)
                .collect();
            if !later.is_empty() {
                let mut dependants: HashMap<&StorePath, Vec<&StorePath>> = HashMap::new();
                for (p, d) in &deps {
                    for dep in &d.all {
                        dependants.entry(dep).or_default().push(p);
                    }
                }
                let mut stack: Vec<&StorePath> = later.iter().copied().collect();
                while let Some(p) = stack.pop() {
                    for d in dependants.get(p).into_iter().flatten() {
                        if later.insert(d) {
                            stack.push(d);
                        }
                    }
                }
            }
            let paths: Vec<StorePath> = (todo.iter())
                .filter(|p| !later.contains(p))
                .cloned()
                .collect();
            let index: HashMap<&StorePath, usize> =
                paths.iter().enumerate().map(|(i, p)| (p, i)).collect();
            let graph: Vec<fanout::Job> = (paths.iter())
                .map(|p| fanout::Job {
                    deps: (deps[p].all.iter())
                        .filter_map(|d| index.get(d).copied())
                        .collect(),
                })
                .collect();
            (paths, graph)
        };
        if paths.is_empty() {
            break;
        }
        // `None`: resolved once the jobs before it gave its inputs their paths
        let ready: Vec<Option<build::Job>> = (paths.iter())
            .map(|path| {
                let drv = &drvs[path];
                let named = |dep: &StorePath, output: &str| build::output_path(drvs, dep, output);
                if should_resolve(drv, &named) {
                    return Ok(None);
                }
                let srcs = basic_input_srcs(path, drv, &named)?;
                Ok(Some(build::Job::new(
                    path.clone(),
                    drv.clone(),
                    srcs,
                    limits,
                )))
            })
            .collect::<Result<_>>()?;
        let read = match ready.iter().all(Option::is_some) {
            true => HashMap::new(),
            false => outputs_read(
                drvs,
                roots.iter().chain(&planned),
                todo.iter().chain(&verdicts.done),
            ),
        };

        let client: &Client = c;
        let run = |i: usize, tx: &Sender<Event>, act: &Activity| -> Result<BuildResult> {
            let path = &paths[i];
            let resolved;
            let (job, _resolution) = match &ready[i] {
                Some(job) => (job, None),
                None => {
                    let drv = {
                        let realised = realised.lock().unwrap();
                        resolve(&drvs[path], &|d, o| output_of(drvs, &realised, d, o))?
                    };
                    resolved = build::Job::resolved(path.clone(), drv, limits)?;
                    // derivation-resolution-goal.cc:resolveDerivation
                    let to = resolved.drv_path.to_string();
                    let what = format!("resolved derivation: '{path}' -> '{to}'");
                    let f = vec![path.to_string().into(), to.into()];
                    let act = Activity::new(LVL_INFO, ACT_BUILD_WAITING, &what, f);
                    // The plan could not ask for these outputs: they had no
                    // path. The scheduler would wait for a worker with the
                    // features of the derivation, even to say that they exist.
                    if let Some(outputs) = known_paths(&resolved.drv, read.get(path))? {
                        calls.fetch_add(1, Ordering::Relaxed);
                        if build::holds(client, &outputs, resolved.drv.allow_substitutes())? {
                            let res = already_valid();
                            record(realised, path, &drvs[path], &resolved.drv, &res)?;
                            return Ok(res);
                        }
                    }
                    (&resolved, Some(act))
                }
            };
            let cell = Arc::clone(
                once.lock()
                    .unwrap()
                    .entry(job.drv_path.clone())
                    .or_default(),
            );
            let res = cell
                .get_or_init(
                    || match build::build(client, &sched, job, objects, tx, act) {
                        Ok((res, n)) => {
                            calls.fetch_add(n, Ordering::Relaxed);
                            res
                        }
                        Err(e) => misc_failure(&e),
                    },
                )
                .clone();
            if res.success() {
                record(realised, path, &drvs[path], &job.drv, &res)?;
            }
            Ok(res)
        };
        let build = |i: usize, tx: &Sender<Event>| -> BuildResult {
            let drv = paths[i].to_string();
            let f = vec![drv.as_str().into(), url.as_str().into(), 1.into(), 1.into()];
            let act = Activity::new(
                LVL_INFO,
                ACT_BUILD,
                &format!("building '{drv}' on '{url}'"),
                f,
            );
            progress(&|n| n[2] += 1);
            let _ = tx.send(Event::Started(Started {
                drv_path: drv.clone(),
            }));
            let res = run(i, tx, &act).unwrap_or_else(|e| misc_failure(&e));
            progress(&|n| {
                n[2] -= 1;
                n[if res.success() { 0 } else { 3 }] += 1;
            });
            let _ = tx.send(Event::Stopped(Stopped {
                drv_path: drv,
                built: res.success(),
            }));
            res
        };
        let work = fanout::Work {
            build: &build,
            ok: &BuildResult::success,
            blocked: &|_, dep| blocked(&paths[dep]),
        };
        let results = fanout::run(&graph, client.cfg.max_builds, &work, on_event);
        for (path, res) in paths.into_iter().zip(results) {
            todo.remove(&path);
            verdicts.set(path, res.as_ref(), on_event);
        }
    }
    t.calls += calls.load(Ordering::Relaxed);
    if let Some(path) = todo.first() {
        return Err(Error::Plan(format!(
            "'{path}' waits for a dynamic derivation that no build of the batch produces"
        )));
    }
    Ok(verdicts.out)
}

/// 9 = MiscFailure. nix reports only the top level result, so name the leaf
/// that broke.
fn misc_failure(e: &Error) -> BuildResult {
    BuildResult {
        status: 9,
        error_msg: e.to_string(),
        ..BuildResult::default()
    }
}

/// The derivations of the roots' closure the store must build: a root for
/// its `outputs` (empty: all), an input for the outputs a missing referrer
/// uses (nix's `missingForBuild`). An output with no path before its build
/// cannot be asked for, so its derivation is one to build when it is reached:
/// the farm then answers from what it built before.
fn missing_drvs<'a>(
    drvs: &'a BTreeMap<StorePath, Derivation>,
    roots: &[(&'a StorePath, &[String])],
    query: plan::Query<'_>,
) -> Result<HashSet<&'a StorePath>> {
    let want = |p: &'a StorePath, names: &mut dyn Iterator<Item = &String>| {
        let drv = &drvs[p];
        let paths = names
            .filter_map(|name| match drv.outputs.get(name) {
                Some(o) => o.path(&drv.name, name).map_err(Error::from).transpose(),
                None => Some(Err(Error::Plan(format!("'{p}' has no output '{name}'")))),
            })
            .collect::<Result<_>>()?;
        Ok((p, paths))
    };
    let roots = roots
        .iter()
        .map(|&(p, outputs)| match outputs {
            [] => want(p, &mut drvs[p].outputs.keys()),
            _ => want(p, &mut outputs.iter()),
        })
        .collect::<Result<_>>()?;
    plan::missing_top_down(
        roots,
        &|p| {
            drvs[p]
                .input_drvs
                .iter()
                .filter_map(|(d, node)| {
                    let (d, _) = drvs.get_key_value(d)?;
                    Some(want(
                        d,
                        &mut node.outputs.iter().chain(node.children.keys()),
                    ))
                })
                .collect()
        },
        None,
        Some(&|p| drvs[p].allow_substitutes()),
        &|p| !drvs[p].has_known_output_paths(),
        query,
    )
}

impl Backend for Grpc {
    fn query_valid(
        &mut self,
        paths: &[&StorePath],
        on_event: &mut dyn FnMut(Event),
    ) -> Result<HashSet<String>> {
        let _ = on_event;
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        let names: Vec<String> = paths.iter().map(|p| p.base_name().to_string()).collect();
        self.t.common.query_paths += names.len();
        let t0 = Instant::now();
        let valid = build::query_valid_paths(&mut self.c, &names, &mut self.t)?;
        self.t.common.query += t0.elapsed();
        Ok(valid)
    }

    fn substitute(&mut self, paths: &[StorePath], on_event: &mut dyn FnMut(Event)) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        self.t.common.substitute_paths += paths.len();
        let t0 = Instant::now();
        let url = self.c.cfg.url();
        let n = paths.len();
        let _ = on_event;
        let what = format!("substituting {n} paths on '{url}'");
        let _act = Activity::new(LVL_TALKATIVE, ACT_UNKNOWN, &what, vec![]);
        let r = build::substitute(&mut self.c, paths, &mut self.t);
        self.t.common.substitute += t0.elapsed();
        r
    }

    fn add_objects(&mut self, objects: &[&Object], on_event: &mut dyn FnMut(Event)) -> Result<u64> {
        let _ = on_event;
        if objects.is_empty() {
            return Ok(0);
        }
        let t0 = Instant::now();
        let _copying = Copying::new(objects.len(), "local", &self.c.cfg.url());
        let bytes = build::add_multiple(&mut self.c, objects, &mut self.t)?;
        self.t.common.add += t0.elapsed();
        self.t.common.add_paths += objects.len();
        self.t.common.add_bytes += bytes;
        self.objects.extend(objects);
        Ok(bytes)
    }

    fn submit(
        &mut self,
        batch: &Batch<'_>,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<HashMap<String, Status>> {
        // The client walks the closure, so it needs all of it. Read on this
        // machine, before the farm is asked anything.
        let drvs = (batch.drvs)(true).map_err(Error::local)?;
        self.drvs
            .extend(build::drv_table(&drvs).map_err(Error::local)?);

        let t0 = Instant::now();
        let r = build_batch(
            &mut self.c,
            &mut self.t,
            &self.objects,
            &mut self.drvs,
            &self.realised,
            batch,
            self.limits,
            on_event,
        );
        self.t.common.build += t0.elapsed();
        r
    }

    fn outputs(
        &mut self,
        drv: &str,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<BTreeMap<String, Option<String>>> {
        let _ = on_event;
        let t0 = Instant::now();
        let path = StorePath::parse(drv)?;
        let d = self
            .drvs
            .get(&path)
            .ok_or_else(|| Error::Plan(format!("'{drv}' is not in the batch's closure")))?;
        let mut out = BTreeMap::new();
        let realised = self.realised.lock().unwrap();
        for (name, o) in &d.outputs {
            let p = match o.path(&d.name, name)? {
                Some(p) => Some(p.to_string()),
                None => realised.get(&path, name).map(ToString::to_string),
            };
            out.insert(name.clone(), p);
        }
        self.t.common.outputs += t0.elapsed();
        Ok(out)
    }

    fn fetch(&mut self, store_path: &str, dir: &Path) -> Result<()> {
        let t0 = Instant::now();
        let what = format!("copying path '{store_path}' from '{}'", self.c.cfg.url());
        let _act = Activity::new(LVL_INFO, ACT_COPY_PATH, &what, vec![store_path.into()]);
        let paths = [StorePath::parse(store_path)?];
        build::fetch_into_dir(&mut self.c, &paths, dir, &mut self.t)?;
        self.t.common.fetch += t0.elapsed();
        self.t.common.fetched += 1;
        Ok(())
    }

    fn references(&mut self, store_path: &str) -> Result<BTreeSet<StorePath>> {
        let path = StorePath::parse(store_path)?;
        let infos = build::query_path_infos(&mut self.c, slice::from_ref(&path), &mut self.t)?;
        let info = (infos.get(&path))
            .ok_or_else(|| Error::Store(format!("the builder has no '{store_path}'")).local())?;
        // an answer, so the connection is still good
        (info.references.iter())
            .map(|r| StorePath::parse(r).map_err(|e| Error::from(e).local()))
            .collect()
    }

    fn add_root(&mut self, store_path: &str, link: &Path) -> Result<()> {
        self.out_links(&[(store_path.to_string(), Some(link.to_owned()))])
    }

    /// The store published the outputs to its cache, so they are copied into
    /// the local store before the symlink that names them.
    fn out_links(&mut self, links: &[(String, Option<PathBuf>)]) -> Result<()> {
        if links.is_empty() {
            return Ok(());
        }
        let t0 = Instant::now();
        self.t.common.links += links.len();
        let paths = link_targets(links)?;
        let mut conn = Connection::open(&local(), &mut |_| {})?;
        self.t.common.link_copied += build::register(&mut self.c, &paths, &mut conn, &mut |_| {})?;
        let r = add_roots(&mut conn, links);
        self.t.common.link += t0.elapsed();
        r
    }

    fn note_connect(&mut self, d: Duration) {
        self.t.common.connect = d;
    }

    fn note_upload(&mut self, p: Phase) {
        self.t.common.note_upload(p);
    }

    fn report(&self, plan: &Plan, plan_time: Duration) -> String {
        self.t.report(plan, plan_time)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::plan::PathQuery::{Substitute, Unknown, Valid};
    use crate::store::drv::DerivationOutput;
    use crate::store::hash::HashAlgo;
    use crate::store::path::IngestionMethod;

    fn sp(name: &str) -> StorePath {
        const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
        let hash: String = name
            .bytes()
            .cycle()
            .take(32)
            .map(|b| NIX32[b as usize % 32] as char)
            .collect();
        StorePath::parse(&format!("/nix/store/{hash}-{name}")).unwrap()
    }

    /// `name.drv` with outputs `name-<output>`, using `inputs` as `(drv, outputs)`.
    fn drv(name: &str, outputs: &[&str], inputs: &[(&str, &[&str])]) -> (StorePath, Derivation) {
        let drv = Derivation {
            name: name.to_string(),
            outputs: outputs
                .iter()
                .map(|o| {
                    let path = sp(&format!("{name}-{o}"));
                    (o.to_string(), DerivationOutput::InputAddressed(path))
                })
                .collect(),
            input_drvs: inputs
                .iter()
                .map(|(i, outs)| {
                    let outs = outs.iter().map(ToString::to_string).collect();
                    (sp(&format!("{i}.drv")), InputNode::of(outs))
                })
                .collect(),
            ..Derivation::default()
        };
        (sp(&format!("{name}.drv")), drv)
    }

    /// The derivations to build and the output names asked, sorted per call.
    fn run(
        drvs: &BTreeMap<StorePath, Derivation>,
        root: &[String],
        valid: &[&str],
        cached: &[&str],
    ) -> (Vec<String>, Vec<String>) {
        let root_path = sp("root.drv");
        let mut calls = Vec::new();
        let needs = missing_drvs(drvs, &[(&root_path, root)], &mut |paths, mode| {
            let mut asked: Vec<_> = paths.iter().map(StorePath::name).collect();
            asked.sort();
            calls.push(format!("{mode:?} {}", asked.join(" ")));
            Ok(paths
                .iter()
                .filter(|p| match mode {
                    Valid => valid.contains(&p.name()),
                    Substitute => valid.contains(&p.name()) || cached.contains(&p.name()),
                    Unknown => !valid.contains(&p.name()) && !cached.contains(&p.name()),
                })
                .map(|p| p.base_name().to_string())
                .collect())
        })
        .unwrap();
        let mut needs: Vec<String> = needs.iter().map(|p| drvs[*p].name.clone()).collect();
        needs.sort();
        (needs, calls)
    }

    fn chain() -> BTreeMap<StorePath, Derivation> {
        [
            drv("root", &["out"], &[("a", &["out"])]),
            drv("a", &["out"], &[("b", &["out"])]),
            drv("b", &["out"], &[("c", &["out"])]),
            drv("c", &["out"], &[("d", &["out"])]),
            drv("d", &["out"], &[]),
        ]
        .into()
    }

    /// `root` uses `dep^out` only.
    fn split() -> BTreeMap<StorePath, Derivation> {
        [
            drv("root", &["out", "dev"], &[("dep", &["out"])]),
            drv("dep", &["out", "dev"], &[]),
        ]
        .into()
    }

    #[test]
    fn a_built_root_asks_nothing_below_it() {
        let held = ["root-out", "a-out", "b-out", "c-out", "d-out"];
        let (needs, calls) = run(&chain(), &[], &held, &[]);
        assert!(needs.is_empty());
        assert_eq!(calls, ["Substitute root-out"]);
    }

    #[test]
    fn a_built_input_stops_the_walk() {
        let (needs, calls) = run(&chain(), &[], &["a-out", "b-out", "c-out", "d-out"], &[]);
        assert_eq!(needs, ["root"]);
        assert_eq!(calls, ["Substitute root-out", "Substitute a-out"]);
    }

    #[test]
    fn a_cold_store_is_asked_once_per_query_mode_after_two_levels() {
        let (needs, calls) = run(&chain(), &[], &[], &[]);
        assert_eq!(needs, ["a", "b", "c", "d", "root"]);
        assert_eq!(
            calls,
            [
                "Substitute root-out",
                "Substitute a-out",
                "Valid b-out c-out d-out",
                "Unknown b-out c-out d-out",
            ]
        );
    }

    #[test]
    fn a_long_cold_chain_costs_the_same_four_calls() {
        let mut drvs = chain();
        let mut prev = "d".to_string();
        for i in 5..64 {
            let next = format!("node{i}");
            let (path, d) = drv(&prev, &["out"], &[(&next, &["out"])]);
            drvs.insert(path, d);
            prev = next;
        }
        let (path, d) = drv(&prev, &["out"], &[]);
        drvs.insert(path, d);
        let (needs, calls) = run(&drvs, &[], &[], &[]);
        assert_eq!(needs.len(), 64);
        assert_eq!(calls.len(), 4, "{calls:?}");
    }

    #[test]
    fn a_valid_frontier_needs_no_cache_probe_below_it() {
        let (needs, calls) = run(&chain(), &[], &["b-out"], &[]);
        assert_eq!(needs, ["a", "root"]);
        assert_eq!(
            calls,
            [
                "Substitute root-out",
                "Substitute a-out",
                "Valid b-out c-out d-out",
            ]
        );
    }

    #[test]
    fn an_inconclusive_probe_does_not_skip_builds() {
        let drvs = chain();
        let root = sp("root.drv");
        let mut attempts = 0;
        let needs = missing_drvs(&drvs, &[(&root, &[])], &mut |_, mode| {
            if mode == Substitute {
                attempts += 1;
            }
            Ok(HashSet::new())
        })
        .unwrap();
        assert_eq!(attempts, 5);
        assert_eq!(needs.len(), 5);
    }

    #[test]
    fn a_cache_hit_does_not_fetch_its_inputs() {
        let (needs, calls) = run(&chain(), &[], &[], &["c-out", "d-out"]);
        assert_eq!(needs, ["a", "b", "root"]);
        assert_eq!(
            calls,
            [
                "Substitute root-out",
                "Substitute a-out",
                "Valid b-out c-out d-out",
                "Unknown b-out c-out d-out",
                "Substitute c-out",
            ]
        );
    }

    #[test]
    fn the_bulk_probe_skips_ineligible_outputs() {
        let mut drvs = chain();
        drvs.get_mut(&sp("c.drv")).unwrap().structured_attrs =
            Some(r#"{"allowSubstitutes":false}"#.into());
        let (needs, calls) = run(&drvs, &[], &[], &["c-out", "d-out"]);
        assert_eq!(needs, ["a", "b", "c", "root"]);
        assert_eq!(
            calls,
            [
                "Substitute root-out",
                "Substitute a-out",
                "Valid b-out c-out d-out",
                "Unknown b-out d-out",
                "Substitute d-out",
            ]
        );
    }

    #[test]
    fn an_input_below_a_built_one_is_not_built() {
        let (needs, calls) = run(&chain(), &[], &["c-out"], &[]);
        assert_eq!(needs, ["a", "b", "root"]);
        assert_eq!(
            calls,
            [
                "Substitute root-out",
                "Substitute a-out",
                "Valid b-out c-out d-out",
                "Unknown b-out d-out",
            ]
        );
    }

    #[test]
    fn an_input_output_nobody_uses_is_not_wanted() {
        let (needs, calls) = run(&split(), &[], &["dep-out"], &[]);
        assert_eq!(needs, ["root"]);
        assert_eq!(
            calls,
            ["Substitute root-dev root-out", "Substitute dep-out"]
        );
    }

    #[test]
    fn a_root_is_wanted_for_the_requested_outputs_only() {
        let (needs, calls) = run(&split(), &["out".into()], &["root-out"], &[]);
        assert!(needs.is_empty());
        assert_eq!(calls, ["Substitute root-out"]);
    }

    /// `dep^dev` is wanted only through `mid`.
    fn diamond() -> BTreeMap<StorePath, Derivation> {
        [
            drv("root", &["out"], &[("mid", &["out"]), ("dep", &["out"])]),
            drv("mid", &["out"], &[("dep", &["dev"])]),
            drv("dep", &["out", "dev"], &[]),
        ]
        .into()
    }

    #[test]
    fn a_held_drv_wants_nothing_of_its_inputs() {
        let (needs, calls) = run(&diamond(), &[], &["mid-out", "dep-out"], &[]);
        assert_eq!(needs, ["root"]);
        assert_eq!(calls, ["Substitute root-out", "Substitute dep-out mid-out"]);
    }

    #[test]
    fn a_later_want_can_make_a_held_input_missing() {
        let (needs, calls) = run(&diamond(), &[], &["dep-out"], &[]);
        assert_eq!(needs, ["dep", "mid", "root"]);
        assert_eq!(
            calls,
            [
                "Substitute root-out",
                "Substitute dep-out mid-out",
                "Substitute dep-dev",
            ]
        );
    }

    #[test]
    fn an_unknown_output_is_an_error() {
        let drvs = [drv("root", &["out"], &[])].into();
        let root = sp("root.drv");
        let e = missing_drvs(&drvs, &[(&root, &["bin".into()])], &mut |_, _| {
            Ok(HashSet::new())
        })
        .unwrap_err();
        assert!(e.to_string().contains("has no output 'bin'"), "{e}");
    }

    /// `drv`, with outputs that get their paths from the build.
    fn floating(name: &str, inputs: &[(&str, &[&str])]) -> (StorePath, Derivation) {
        let (path, mut d) = drv(name, &["out"], inputs);
        let out = DerivationOutput::CaFloating {
            method: IngestionMethod::Recursive,
            algo: HashAlgo::Sha256,
        };
        d.outputs.insert("out".into(), out);
        (path, d)
    }

    #[test]
    fn a_floating_root_is_built_and_asked_nothing() {
        let drvs = [
            floating("root", &[("a", &["out"])]),
            drv("a", &["out"], &[]),
        ]
        .into();
        let (needs, calls) = run(&drvs, &[], &["a-out"], &[]);
        assert_eq!(needs, ["root"]);
        assert_eq!(calls, ["Substitute a-out"]);
    }

    /// `root` and `a` have paths, `b` floats: the farm cannot say whether it
    /// holds what `b` builds, so `b` is asked of the farm as a build.
    #[test]
    fn a_floating_input_of_a_missing_derivation_is_built() {
        let drvs: BTreeMap<_, _> = [
            drv("root", &["out"], &[("a", &["out"])]),
            drv("a", &["out"], &[("b", &["out"])]),
            floating("b", &[("c", &["out"])]),
            drv("c", &["out"], &[("d", &["out"])]),
            drv("d", &["out"], &[]),
        ]
        .into();
        let (needs, calls) = run(&drvs, &[], &["c-out"], &[]);
        assert_eq!(needs, ["a", "b", "root"]);
        assert_eq!(
            calls,
            [
                "Substitute root-out",
                "Substitute a-out",
                "Valid c-out d-out",
                "Unknown d-out",
            ]
        );
        let (needs, calls) = run(&drvs, &[], &["a-out"], &[]);
        assert_eq!(needs, ["root"]);
        assert_eq!(calls, ["Substitute root-out", "Substitute a-out"]);
        let (needs, _) = run(&drvs, &[], &[], &[]);
        assert_eq!(needs, ["a", "b", "c", "d", "root"]);
    }

    /// The bulk look-ahead below the second level ends the walk when the
    /// store holds every path of the level. A level with a floating
    /// derivation is never held.
    #[test]
    fn a_floating_derivation_deep_in_the_closure_is_still_built() {
        let drvs: BTreeMap<_, _> = [
            drv("root", &["out"], &[("a", &["out"])]),
            drv("a", &["out"], &[("b", &["out"]), ("f", &["out"])]),
            drv("b", &["out"], &[("c", &["out"])]),
            floating("f", &[("c", &["out"])]),
            drv("c", &["out"], &[]),
        ]
        .into();
        let (needs, _) = run(&drvs, &[], &["b-out", "c-out"], &[]);
        assert_eq!(needs, ["a", "f", "root"]);
    }

    /// `root` reads the `out` of the derivation that `maker^out` is.
    fn dynamic() -> BTreeMap<StorePath, Derivation> {
        let (maker_path, maker) = floating("maker", &[]);
        let (root_path, mut root) = drv("root", &["out"], &[("dep", &["out"])]);
        root.outputs
            .insert("out".into(), DerivationOutput::Deferred);
        let child = InputNode::of(["out".to_string()].into());
        let node = InputNode {
            outputs: BTreeSet::new(),
            children: [("out".to_string(), child)].into(),
        };
        root.input_drvs.insert(maker_path.clone(), node);
        [
            (root_path, root),
            (maker_path, maker),
            drv("dep", &["out"], &[]),
        ]
        .into()
    }

    #[test]
    fn the_producer_of_a_dynamic_derivation_is_built() {
        let (needs, calls) = run(&dynamic(), &[], &["dep-out"], &[]);
        assert_eq!(needs, ["maker", "root"]);
        assert_eq!(calls, ["Substitute dep-out"]);
    }

    /// A consumer waits while its producer is still to build. Then the
    /// derivation the producer made is one of its dependencies.
    #[test]
    fn a_consumer_waits_for_its_producer() {
        let mut drvs = dynamic();
        let (root, maker) = (sp("root.drv"), sp("maker.drv"));
        let mut realised = Realised::default();
        let mut todo: BTreeSet<StorePath> = [root.clone(), maker.clone()].into();
        let d = deps(&drvs, &realised, &todo, &root);
        assert!(d.waits);
        assert_eq!(d.all, [sp("dep.drv"), maker.clone()]);
        assert!(!deps(&drvs, &realised, &todo, &maker).waits);

        let (made_path, made) = floating("made", &[]);
        drvs.insert(made_path.clone(), made);
        (realised.0.entry(maker.clone()).or_default()).insert("out".into(), made_path.clone());
        todo.remove(&maker);
        let d = deps(&drvs, &realised, &todo, &root);
        assert!(!d.waits);
        let mut want = vec![sp("dep.drv"), maker.clone(), made_path.clone()];
        want.sort();
        assert_eq!(d.all, want);

        // resolved once `made` is built too: only what it built is an input
        let out = |d: &StorePath, o: &str| output_of(&drvs, &realised, d, o);
        assert!(should_resolve(&drvs[&root], &|d, o| build::output_path(
            &drvs, d, o
        )));
        assert!(resolve(&drvs[&root], &out).is_err());
        (realised.0.entry(made_path).or_default()).insert("out".into(), sp("made-built"));
        let out = |d: &StorePath, o: &str| output_of(&drvs, &realised, d, o);
        let resolved = resolve(&drvs[&root], &out).unwrap();
        let srcs: Vec<&str> = resolved.input_srcs.iter().map(StorePath::name).collect();
        assert_eq!(srcs, ["dep-out", "made-built"]);
    }

    /// A floating output gets the path of the build result, a deferred one
    /// that of the resolved derivation, under the derivation the batch names.
    #[test]
    fn the_paths_a_build_gave_are_recorded() {
        let realised = Mutex::new(Realised::default());
        let (path, f) = floating("f", &[]);
        let mut res = BuildResult::default();
        let e = record(&realised, &path, &f, &f, &res).unwrap_err();
        assert!(
            e.to_string()
                .contains("did not report the path of output 'out'"),
            "{e}"
        );
        res.built_outputs.insert("out".into(), sp("f-built"));
        record(&realised, &path, &f, &f, &res).unwrap();
        assert_eq!(
            realised.lock().unwrap().get(&path, "out"),
            Some(&sp("f-built"))
        );

        let (path, mut deferred) = drv("d", &["out"], &[("f", &["out"])]);
        let (_, resolved) = drv("d", &["out"], &[]);
        deferred
            .outputs
            .insert("out".into(), DerivationOutput::Deferred);
        // 2 = AlreadyValid, as the scheduler's `Cached` is told
        let cached = BuildResult {
            status: 2,
            ..BuildResult::default()
        };
        record(&realised, &path, &deferred, &resolved, &cached).unwrap();
        assert_eq!(
            realised.lock().unwrap().get(&path, "out"),
            Some(&sp("d-out"))
        );

        // a path the derivation names is not the farm's to give
        let (path, plain) = drv("p", &["out"], &[]);
        record(&realised, &path, &plain, &plain, &cached).unwrap();
        assert_eq!(realised.lock().unwrap().get(&path, "out"), None);
    }

    /// The consumer of a producer that failed is not built in a later round,
    /// nor is what needs that consumer.
    #[test]
    fn a_failed_producer_stops_its_consumers() {
        let mut drvs = dynamic();
        let (top_path, top) = drv("top", &["out"], &[("root", &["out"])]);
        drvs.insert(top_path.clone(), top);
        let (root, maker) = (sp("root.drv"), sp("maker.drv"));
        let realised = Mutex::new(Realised::default());
        let mut verdicts = Verdicts {
            out: [(top_path.to_string(), Status::ok())].into(),
            done: HashSet::new(),
            failed: HashSet::new(),
        };
        let mut events = Vec::new();
        let mut on_event = |e: Event| events.push(e);
        let mut todo: BTreeSet<StorePath> = [root.clone(), top_path.clone()].into();
        verdicts.block(&drvs, &realised, &mut todo, &mut on_event);
        assert_eq!(todo.len(), 2);

        let failure = BuildResult {
            status: 3,
            error_msg: "builder failed".into(),
            ..BuildResult::default()
        };
        verdicts.set(maker.clone(), Some(&failure), &mut on_event);
        verdicts.block(&drvs, &realised, &mut todo, &mut on_event);
        assert!(todo.is_empty());
        assert_eq!(
            verdicts.failed,
            [root.clone(), maker.clone(), top_path.clone()].into()
        );
        let top = &verdicts.out[&top_path.to_string()];
        assert!(!top.ok);
        assert_eq!(top.reason, format!("status 10: dependency '{root}' failed"));
        // `maker` and `root` are dependencies: their verdicts go to the renderer
        assert_eq!(events.len(), 2);
    }

    /// The root is asked for all its outputs, and reads `out` of `dep`.
    #[test]
    fn a_job_is_asked_for_the_outputs_that_the_batch_reads() {
        let drvs: BTreeMap<StorePath, Derivation> = [
            drv("root", &["out", "doc"], &[("dep", &["out"])]),
            drv("dep", &["out", "dev"], &[]),
        ]
        .into();
        let (root, dep) = (sp("root.drv"), sp("dep.drv"));
        let roots = [(root.clone(), vec![])];
        let read = outputs_read(&drvs, roots.iter(), [&root].into_iter());
        let asked = |path: &StorePath| -> Vec<String> {
            let paths = known_paths(&drvs[path], read.get(path)).unwrap().unwrap();
            paths.iter().map(|p| p.name().to_string()).collect()
        };
        assert_eq!(asked(&root), ["root-doc", "root-out"]);
        assert_eq!(asked(&dep), ["dep-out"]);

        let (_, pathless) = floating("pathless", &[]);
        assert!(known_paths(&pathless, None).unwrap().is_none());
    }
}
