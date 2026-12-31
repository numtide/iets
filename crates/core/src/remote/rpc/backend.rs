//! `build::backend::Backend` implementation backed by `nix.store.v1.StoreService`
//! and `nix.build.v1.BuildService`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;

use super::MAX_CONCURRENT_RPCS;
use super::build::{BuildClient, PreparedGraph, prunable_outputs};
use super::config::RpcConfig;
use super::store::{FetchMode, StoreClient, StoredInfo};
use super::transport::{connect_h2, io_runtime};
use crate::build::backend::{
    Backend, Batch, Drv, Job, Phase, PruneMode, Status, Timings, add_roots, link_targets, local,
};
use crate::error::{Error, Result};
use crate::log::{self, Activity};
use crate::remote::copy::{Copying, topo_sort};
use crate::remote::event::Event;
use crate::remote::grpc::drvwire::PathInfo;
use crate::remote::plan::{Object, Plan};
use crate::remote::worker::wire::write_u64;
use crate::remote::worker::{Connection, Missing, Options, create_root_symlink};
use crate::store::drv::{Derivation, DrvHash};
use crate::store::hash::{Hash, HashAlgo, Hasher};
use crate::store::nar;
use crate::store::path::StorePath;
use crate::syntax::symbol::{FxHashMap, FxHashSet};
use crate::sys::tmp;

/// Top-down frontier waves before expanding the remaining unseen closure in
/// one batch, keeping warm rebuilds to a few RTTs without parsing cached
/// subgraphs and keeping deep cold DAGs bounded.
const TOP_DOWN_LEVELS: usize = 4;

/// Opens a ConnectRPC `StoreService` + `BuildService` backend.
pub fn open(cfg: &RpcConfig, options: &Options) -> Result<Box<dyn Backend>> {
    let rt = io_runtime("rpc-io", "starting ConnectRPC runtime")?;
    let builder_url = cfg.url();
    let (store, builder) = rt.block_on(async {
        let (store_ep, store_conn, builder_conn) = match &cfg.store {
            Some(ep) => {
                let store_url = cfg.store_url();
                let (bc, sc) = tokio::try_join!(
                    connect_h2(&cfg.builder, MAX_CONCURRENT_RPCS, |e| {
                        Error::Protocol(format!("cannot connect to '{builder_url}': {e}"))
                    }),
                    connect_h2(ep, MAX_CONCURRENT_RPCS, |e| {
                        Error::Protocol(format!("cannot connect to store '{store_url}': {e}"))
                    }),
                )?;
                (ep, sc, bc)
            }
            None => {
                let bc = connect_h2(&cfg.builder, MAX_CONCURRENT_RPCS, |e| {
                    Error::Protocol(format!("cannot connect to '{builder_url}': {e}"))
                })
                .await?;
                (&cfg.builder, bc.clone(), bc)
            }
        };
        tokio::try_join!(
            StoreClient::connect(store_ep, store_conn),
            BuildClient::connect(&cfg.builder, builder_conn),
        )
    })?;
    let timings = Timings {
        trusted: store.caps().accepts_unsigned,
        ..Timings::default()
    };
    Ok(Box::new(RpcBackend {
        store,
        builder,
        options: options.clone(),
        drvs: FxHashMap::default(),
        drv_order: Vec::new(),
        outputs: FxHashMap::default(),
        timings,
        rt: Some(rt),
    }))
}

struct RpcBackend {
    store: StoreClient,
    builder: BuildClient,
    options: Options,
    /// Derivations seen in `add_objects`, kept in memory for `missing`
    /// (`--dry-run`) because `.drv` ATerm files are never uploaded to the store.
    drvs: FxHashMap<StorePath, Arc<Vec<u8>>>,
    drv_order: Vec<StorePath>,
    /// Output paths returned by `BuildService.Build`, keyed by drv path.
    outputs: FxHashMap<String, BTreeMap<String, Option<String>>>,
    timings: Timings,
    // Taken only in `Drop` so shutdown never blocks on a stalled RPC.
    rt: Option<Runtime>,
}

impl Drop for RpcBackend {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl RpcBackend {
    /// Parses derivations lazily top-down from `jobs`, querying output
    /// existence in up to [`TOP_DOWN_LEVELS`] waves so cached subgraphs are
    /// neither parsed nor queried.
    fn prepare_graph(&mut self, jobs: &[Job], raw: &[Drv]) -> Result<PreparedGraph> {
        let by_path: FxHashMap<&StorePath, &Drv> = raw.iter().map(|d| (&d.path, d)).collect();
        let mut parsed: FxHashMap<StorePath, Arc<Derivation>> = FxHashMap::default();
        let mut modulo: FxHashMap<StorePath, Arc<DrvHash>> = FxHashMap::default();
        let mut pruned: FxHashSet<StorePath> = FxHashSet::default();
        let mut frontier: Vec<StorePath> = jobs.iter().map(|j| j.drv.clone()).collect();
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");

        let load_one = |p: &StorePath| -> Result<(Arc<Derivation>, Option<Arc<DrvHash>>)> {
            let Some(&entry) = by_path.get(p) else {
                return Err(Error::Store(format!(
                    "missing derivation '{p}' in build graph"
                )));
            };
            let drv = match &entry.parsed {
                Some(d) => Arc::clone(d),
                None => {
                    let name = Derivation::name_from_path(p)?;
                    Arc::new(
                        Derivation::parse(&entry.aterm, name)
                            .map_err(|e| Error::Store(format!("cannot parse '{p}': {e}")))?,
                    )
                }
            };
            Ok((drv, entry.modulo.clone()))
        };

        let require_input_drvs = self.builder.caps().requires_input_derivations;
        let mut root_pruned: FxHashSet<StorePath> = FxHashSet::default();
        for level in 0..=TOP_DOWN_LEVELS {
            if frontier.is_empty() {
                break;
            }
            let expand_all = level == TOP_DOWN_LEVELS;
            let need_drv = require_input_drvs && level > 0;
            let mut wave: Vec<(StorePath, Option<Vec<StorePath>>)> = Vec::new();
            let mut stack = frontier;
            while let Some(p) = stack.pop() {
                let drv = if let Some(existing) = parsed.get(&p) {
                    // A root pruned by output alone must be re-checked for its
                    // `.drv` once an unpruned node depends on it.
                    if !(need_drv && root_pruned.remove(&p)) {
                        continue;
                    }
                    pruned.remove(&p);
                    Arc::clone(existing)
                } else {
                    let (drv, hash) = load_one(&p)?;
                    if let Some(h) = hash {
                        modulo.insert(p.clone(), h);
                    }
                    parsed.insert(p.clone(), Arc::clone(&drv));
                    drv
                };
                let outs = prunable_outputs(&drv)?;
                if expand_all {
                    // a dry run has no inputs of a derivation whose outputs are
                    // present, and `stream_graph` reports any other gap
                    for dep in drv.input_drvs.keys() {
                        if by_path.contains_key(dep)
                            && (!parsed.contains_key(dep)
                                || (need_drv && root_pruned.contains(dep)))
                        {
                            stack.push(dep.clone());
                        }
                    }
                }
                wave.push((p, outs));
            }
            let mut refs: Vec<&StorePath> = Vec::new();
            for (p, outs) in &wave {
                if let Some(os) = outs.as_deref() {
                    refs.extend(os.iter());
                    if need_drv {
                        refs.push(p);
                    }
                }
            }
            let valid = self.store.query_valid(rt, &refs)?;
            // Classify the whole wave before expanding so a root that precedes
            // a sibling root it depends on still sees that sibling in `root_pruned`.
            let mut unpruned = Vec::new();
            for (p, outs) in wave {
                let is_pruned = outs.as_deref().is_some_and(|os| {
                    os.iter().all(|o| valid.contains(o.base_name()))
                        && (!need_drv || valid.contains(p.base_name()))
                });
                if is_pruned {
                    if require_input_drvs && !need_drv {
                        root_pruned.insert(p.clone());
                    }
                    pruned.insert(p);
                } else if !expand_all {
                    unpruned.push(p);
                }
            }
            let mut next = Vec::new();
            for p in unpruned {
                for dep in parsed[&p].input_drvs.keys() {
                    if !parsed.contains_key(dep)
                        || (require_input_drvs && root_pruned.contains(dep))
                    {
                        next.push(dep.clone());
                    }
                }
            }
            frontier = next;
        }
        Ok(PreparedGraph {
            parsed,
            modulo,
            pruned,
        })
    }

    fn copy_to_local(&mut self, paths: &[StorePath], to: &mut Connection) -> Result<usize> {
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
        let closure = self.store.query_closure(rt, paths)?;
        let by_path: HashMap<StorePath, PathInfo> = closure
            .into_iter()
            .map(|i| {
                let key = i.path.clone();
                (key, to_path_info(i, None))
            })
            .collect();
        for p in paths {
            if !by_path.contains_key(p) {
                return Err(Error::Protocol(format!(
                    "'{p}' is not valid on store '{}', so it cannot be copied back",
                    self.store.url()
                )));
            }
        }
        let all: Vec<String> = by_path.keys().map(StorePath::to_string).collect();
        let valid: HashSet<String> = to
            .query_valid_paths(&all, &mut |_| {})?
            .into_iter()
            .collect();
        let missing: Vec<StorePath> = topo_sort(&by_path)
            .into_iter()
            .filter(|p| !valid.contains(&p.to_string()))
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }

        let tmp_dir = tmp::private_tempdir("iets-rpc-copy-")
            .map_err(|e| Error::io("creating temp dir for store copy", e))?;
        let mut fetched =
            self.store
                .get_objects(rt, &missing, tmp_dir.path(), FetchMode::PreferLocalRef)?;

        let mut infos = Vec::with_capacity(missing.len());
        for p in &missing {
            let obj = fetched
                .remove(p)
                .ok_or_else(|| Error::Protocol(format!("missing fetched object '{p}'")))?;
            let nar = match obj.info.nar {
                Some(pair) => pair,
                None => hash_nar(&obj.location)?,
            };
            infos.push((to_path_info(obj.info, Some(nar)), obj.location));
        }

        let n = infos.len();
        let mut copying = Copying::new(n, self.store.url(), "daemon");
        let mut body = |w: &mut dyn Write| -> io::Result<()> {
            write_u64(w, n as u64)?;
            for (info, loc) in &infos {
                let _act = copying.path(&info.path.to_string());
                info.write(w)?;
                nar::dump_path(loc, w, &mut |_, _| true)?;
            }
            Ok(())
        };
        to.add_multiple_to_store(true, &mut body, &mut |_| {})?;
        Ok(n)
    }
}

impl Backend for RpcBackend {
    fn prune_mode(&self) -> PruneMode {
        if self.builder.caps().requires_input_derivations {
            PruneMode::OutputsAndInputDrvs
        } else {
            PruneMode::Outputs
        }
    }

    fn query_valid(
        &mut self,
        paths: &[&StorePath],
        _on_event: &mut dyn FnMut(Event),
    ) -> Result<HashSet<String>> {
        let t0 = Instant::now();
        // Query `.drv` paths only when the builder needs them present in the
        // store to prune input derivations.
        let include_drvs = self.builder.caps().requires_input_derivations;
        let objects: Vec<&StorePath> = paths
            .iter()
            .copied()
            .filter(|p| include_drvs || !p.is_derivation())
            .collect();
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
        let valid = self.store.query_valid(rt, &objects)?;
        self.timings.query += t0.elapsed();
        self.timings.query_paths += paths.len();
        Ok(valid)
    }

    fn substitute(&mut self, paths: &[StorePath], _on_event: &mut dyn FnMut(Event)) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let t0 = Instant::now();
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
        self.store.ensure_objects(rt, paths)?;
        self.timings.substitute += t0.elapsed();
        self.timings.substitute_paths += paths.len();
        Ok(())
    }

    fn add_objects(
        &mut self,
        objects: &[&Object],
        _on_event: &mut dyn FnMut(Event),
    ) -> Result<u64> {
        let mut upload = Vec::new();
        for &obj in objects {
            if let Object::Drv { path, aterm, .. } = obj {
                if self.drvs.insert(path.clone(), Arc::clone(aterm)).is_none() {
                    self.drv_order.push(path.clone());
                }
            } else {
                upload.push(obj);
            }
        }
        if upload.is_empty() {
            return Ok(0);
        }
        let t0 = Instant::now();
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
        let bytes = self.store.put_objects(rt, &upload)?;
        self.timings.add += t0.elapsed();
        self.timings.add_paths += upload.len();
        self.timings.add_bytes += bytes;
        Ok(bytes)
    }

    fn submit(
        &mut self,
        batch: &Batch<'_>,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<HashMap<String, Status>> {
        let t0 = Instant::now();
        let raw = (batch.drvs)(true)?;
        let graph = self.prepare_graph(batch.jobs, &raw)?;
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
        let outcome = self
            .builder
            .build(rt, batch.jobs, &raw, &graph, &self.options, on_event)?;
        self.outputs.extend(outcome.outputs);
        // Fill statically known target outputs when the server omitted them on
        // an `ALREADY_PRESENT` or input-addressed response.
        for job in batch.jobs {
            let key = job.drv.to_string();
            if self.outputs.contains_key(&key) {
                continue;
            }
            let Some(drv) = graph.parsed.get(&job.drv) else {
                continue;
            };
            let mut map = BTreeMap::new();
            for (name, out) in &drv.outputs {
                let p = out.path(&drv.name, name)?.map(|s| s.to_string());
                map.insert(name.clone(), p);
            }
            self.outputs.insert(key, map);
        }
        self.timings.build += t0.elapsed();
        Ok(outcome.statuses)
    }

    fn missing(&mut self, jobs: &[Job], _on_event: &mut dyn FnMut(Event)) -> Result<Missing> {
        let raw: Vec<Drv> = self
            .drv_order
            .iter()
            .filter_map(|p| {
                self.drvs.get(p).map(|aterm| Drv {
                    path: p.clone(),
                    aterm: Arc::clone(aterm),
                    parsed: None,
                    modulo: None,
                })
            })
            .collect();
        let graph = self.prepare_graph(jobs, &raw)?;
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
        self.builder.plan(rt, jobs, &raw, &graph, &self.options)
    }

    fn outputs(
        &mut self,
        drv: &str,
        _on_event: &mut dyn FnMut(Event),
    ) -> Result<BTreeMap<String, Option<String>>> {
        self.outputs
            .get(drv)
            .cloned()
            .ok_or_else(|| Error::Store(format!("no recorded outputs for '{drv}'")))
    }

    fn fetch(&mut self, store_path: &str, dir: &Path) -> Result<()> {
        let t0 = Instant::now();
        let what = format!("copying path '{store_path}' from '{}'", self.store.url());
        let _act = Activity::new(
            log::LVL_INFO,
            log::ACT_COPY_PATH,
            &what,
            vec![store_path.into()],
        );
        let sp = StorePath::parse(store_path)?;
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
        self.store
            .get_objects(rt, slice::from_ref(&sp), dir, FetchMode::Materialize)?;
        self.timings.fetch += t0.elapsed();
        self.timings.fetched += 1;
        Ok(())
    }

    fn references(&mut self, store_path: &str) -> Result<BTreeSet<StorePath>> {
        let sp = StorePath::parse(store_path)?;
        let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
        let infos = self.store.query_info(rt, slice::from_ref(&sp))?;
        let info = infos.into_iter().find(|i| i.path == sp).ok_or_else(|| {
            Error::Store(format!(
                "store '{}' has no '{store_path}'",
                self.store.url()
            ))
            .local()
        })?;
        Ok(info.references)
    }

    fn add_root(&mut self, store_path: &str, link: &Path) -> Result<()> {
        self.out_links(&[(store_path.to_string(), Some(link.to_owned()))])
    }

    fn out_links(&mut self, links: &[(String, Option<PathBuf>)]) -> Result<()> {
        if links.is_empty() {
            return Ok(());
        }
        let t0 = Instant::now();
        self.timings.links += links.len();
        let paths = link_targets(links)?;
        let r = if self.store.is_unix() && self.store.caps().supports_roots {
            let rt = self.rt.as_ref().expect("runtime is only taken in Drop");
            let mut res = Ok(());
            for ((path, link), sp) in links.iter().zip(&paths) {
                if let Some(link) = link
                    && let Err(e) = create_root_symlink(path, link)
                        .and_then(|()| self.store.add_root(rt, sp, link))
                {
                    res = Err(e);
                    break;
                }
            }
            res
        } else {
            let mut conn = Connection::open(&local(), &mut |_| {})?;
            self.timings.link_copied += self.copy_to_local(&paths, &mut conn)?;
            add_roots(&mut conn, links)
        };
        self.timings.link += t0.elapsed();
        r
    }

    fn note_connect(&mut self, d: Duration) {
        self.timings.connect = d;
    }

    fn note_upload(&mut self, p: Phase) {
        self.timings.note_upload(p);
    }

    fn report(&self, plan: &Plan, plan_time: Duration) -> String {
        self.timings
            .report(plan, plan_time, "connectrpc", "store", "")
    }
}

fn to_path_info(info: StoredInfo, nar: Option<(Hash, u64)>) -> PathInfo {
    let (nar_hash, nar_size) = match nar.or(info.nar) {
        Some((h, s)) => (h.to_base16(), s),
        None => (String::new(), 0),
    };
    PathInfo {
        path: info.path,
        deriver: info
            .deriver
            .as_ref()
            .map(StorePath::to_string)
            .unwrap_or_default(),
        nar_hash,
        references: info.references.iter().map(StorePath::to_string).collect(),
        registration_time: 0,
        nar_size,
        ultimate: false,
        sigs: info.signatures,
        ca: info.ca,
    }
}

fn hash_nar(path: &Path) -> Result<(Hash, u64)> {
    let mut h = Hasher::new(HashAlgo::Sha256);
    nar::dump_path(path, &mut h, &mut |_, _| true)
        .map_err(|e| Error::io(format!("hashing NAR of '{}'", path.display()), e))?;
    let size = h.bytes_written();
    Ok((h.finish(), size))
}
