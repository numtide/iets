//! `--format proto`: the jobs and their derivation graph as length-delimited
//! `iets.eval.v1.EvalEvent` records.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use prost::Message;

use self::pb::eval_event::Event;
use self::pb::source_node::Origin;
use super::Line;
use super::line::Job;
use crate::builtins::derivation::DrvState;
use crate::error::{Error, Result};
use crate::eval::{Evaluator, Known};
use crate::parallel::shared::SharedMap;
use crate::remote::plan::load_drv;
use crate::store::drv::{Derivation, DerivationOutput, DrvHashKind, InputNode};
use crate::store::path::{IngestionMethod, StorePath, store_dir};
use crate::store::source::{Accepted, SourceKind, SourceOrigin, Src, SrcPath};
use crate::syntax::symbol::FxHashMap;
use crate::sys::path_to_internal;

pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/iets.eval.v1.rs"));
}

/// Writes the lines of a walk. Needs `EvalConfig::keep_aterm`.
pub struct ProtoStream<W> {
    out: W,
    buf: Vec<u8>,
    drv: DrvState,
    known: SharedMap<StorePath, Known>,
    /// The handles given out. A `.drv` can be both: built, and read as a file.
    sources: FxHashMap<StorePath, u32>,
    builds: FxHashMap<StorePath, u32>,
    filters: Filters,
    summary: pb::EvalSummary,
    pub fatal: bool,
}

/// A node on the way to the stream, `None` until it is loaded.
struct Pending {
    path: StorePath,
    is_source: bool,
    node: Option<Node>,
}

enum Node {
    Source(Option<Box<SourceOrigin>>),
    Build(Box<Derivation>),
}

impl Pending {
    fn source(path: StorePath) -> Pending {
        Pending {
            path,
            is_source: true,
            node: None,
        }
    }

    fn build(path: StorePath) -> Pending {
        Pending {
            path,
            is_source: false,
            node: None,
        }
    }
}

impl<W: Write> ProtoStream<W> {
    pub fn new(ev: &Evaluator, out: W) -> io::Result<Self> {
        let mut stream = ProtoStream {
            out,
            buf: Vec::new(),
            drv: ev.drv.clone(),
            known: ev.known.clone(),
            sources: FxHashMap::default(),
            builds: FxHashMap::default(),
            filters: Filters::default(),
            summary: pb::EvalSummary::default(),
            fatal: false,
        };
        stream.write(Event::Header(pb::StreamHeader {
            store_dir: store_dir().to_string(),
            iets_version: env!("CARGO_PKG_VERSION").to_string(),
        }))?;
        Ok(stream)
    }

    pub fn summary(&self) -> &pb::EvalSummary {
        &self.summary
    }

    /// A job whose derivation cannot be read is an error of that job.
    pub fn line(&mut self, line: Line) -> io::Result<()> {
        match line {
            Line::Job(job) => match self.send(&job.drv_path)? {
                Ok(handle) => self.target(job, handle),
                Err(e) => self.error(job.attr_path, e.to_string(), false),
            },
            Line::Error(e) => self.error(e.attr_path, e.error, e.fatal),
        }
    }

    fn target(&mut self, mut job: Job, handle: u32) -> io::Result<()> {
        let mut extra = |key| {
            let json = job.extra.remove(key)?;
            Some(String::from_utf8(json).expect("a job line is UTF-8"))
        };
        let meta_json = extra("meta");
        let position = extra("pos").map(|p| serde_json::from_str(&p).expect("a JSON string"));
        self.summary.targets += 1;
        self.write(Event::Target(pb::TargetBinding {
            attr_path: job.attr_path,
            handle,
            meta_json,
            position,
        }))
    }

    pub fn error(
        &mut self,
        attr_path: Vec<String>,
        message: String,
        fatal: bool,
    ) -> io::Result<()> {
        self.summary.errors += 1;
        self.fatal |= fatal;
        self.write(Event::Error(pb::TargetError {
            attr_path,
            message,
            fatal,
        }))
    }

    pub fn finish(&mut self) -> io::Result<()> {
        self.write(Event::Summary(self.summary))?;
        self.out.flush()
    }

    fn write(&mut self, event: Event) -> io::Result<()> {
        self.buf.clear();
        pb::EvalEvent { event: Some(event) }
            .encode_length_delimited(&mut self.buf)
            .expect("a Vec grows");
        self.out.write_all(&self.buf)
    }

    fn handle(&self, p: &Pending) -> Option<u32> {
        let sent = if p.is_source {
            &self.sources
        } else {
            &self.builds
        };
        sent.get(&p.path).copied()
    }

    /// Sends what is new of the closure of `drv`. The outer error is a failed
    /// write. The stack is explicit because a chain can be thousands deep.
    fn send(&mut self, drv: &StorePath) -> io::Result<Result<u32>> {
        let mut stack = vec![Pending::build(drv.clone())];
        while let Some(top) = stack.last_mut() {
            if self.handle(top).is_some() {
                stack.pop();
            } else if top.node.is_none() {
                let (node, inputs) = match self.load(top) {
                    Ok(loaded) => loaded,
                    Err(e) => return Ok(Err(e)),
                };
                top.node = Some(node);
                stack.extend(inputs);
            } else {
                let Pending { path, node, .. } = stack.pop().expect("the top");
                let handle = (self.sources.len() + self.builds.len() + 1) as u32;
                let event = match node.expect("just loaded") {
                    Node::Source(origin) => {
                        let node = self.source_node(handle, &path, origin);
                        self.sources.insert(path, handle);
                        Event::Source(node)
                    }
                    Node::Build(drv) => {
                        let node = match self.build_node(handle, &path, *drv) {
                            Ok(node) => node,
                            Err(e) => return Ok(Err(e)),
                        };
                        self.builds.insert(path, handle);
                        Event::Build(node)
                    }
                };
                self.write(event)?;
            }
        }
        Ok(Ok(self.builds[drv]))
    }

    /// The node `p` stands for, and the nodes it refers to.
    fn load(&self, p: &Pending) -> Result<(Node, Vec<Pending>)> {
        if p.is_source {
            let origin = match self.known.origin(&p.path) {
                None if p.path.is_derivation() => {
                    let (text, references, _) = load_drv(&p.path, &|p| self.drv.drvs.get(p))?;
                    Some(SourceOrigin {
                        at: SrcPath::mem(text),
                        kind: SourceKind::Text { references },
                        nar: None,
                    })
                }
                origin => origin,
            };
            let refs = origin.iter().flat_map(text_refs);
            let inputs = refs.cloned().map(Pending::source).collect();
            return Ok((Node::Source(origin.map(Box::new)), inputs));
        }
        let (text, ..) = load_drv(&p.path, &|p| self.drv.drvs.get(p))?;
        let drv = Derivation::parse(&text, Derivation::name_from_path(&p.path)?)?;
        let sources = drv.input_srcs.iter().cloned().map(Pending::source);
        let builds = drv.input_drvs.keys().cloned().map(Pending::build);
        let inputs = sources.chain(builds).collect();
        Ok((Node::Build(Box::new(drv)), inputs))
    }

    fn source_node(
        &mut self,
        handle: u32,
        path: &StorePath,
        origin: Option<Box<SourceOrigin>>,
    ) -> pb::SourceNode {
        let mut node = pb::SourceNode {
            handle,
            store_path: path.base_name().to_string(),
            ..Default::default()
        };
        let Some(origin) = origin else {
            return node;
        };
        let origin = *origin;
        node.references = text_refs(&origin).map(|r| self.sources[r]).collect();
        node.set_method(match origin.kind {
            SourceKind::Source => pb::ContentAddressMethod::Nar,
            SourceKind::Flat { .. } => pb::ContentAddressMethod::Flat,
            SourceKind::Text { .. } => pb::ContentAddressMethod::Text,
        });
        if let Some((hash, size)) = origin.nar {
            node.nar_sha256 = Some(hash.bytes().to_vec());
            node.nar_size = Some(size);
        }
        let SrcPath { src, rel } = origin.at;
        let rel = Path::new(<std::ffi::OsStr as crate::sys::OsStrExt>::from_bytes(&rel));
        node.origin = Some(match src {
            Src::Fs { root, accepted } => {
                let path = root.join(rel);
                Origin::Local(pb::LocalPath {
                    path: path_to_internal(&path),
                    filter: self.filters.below(accepted, &path),
                })
            }
            Src::Spool { name, accepted } => Origin::InputStore(pb::LocalPath {
                path: path_to_internal(&Path::new(&name).join(rel)),
                // a member is named by its path in the entry, under `/`
                filter: self.filters.below(accepted, &Path::new("/").join(rel)),
            }),
            Src::Mem(text) => Origin::Text(text.to_vec()),
        });
        node
    }

    fn build_node(&self, handle: u32, path: &StorePath, drv: Derivation) -> Result<pb::BuildNode> {
        let outputs = (drv.outputs.iter())
            .map(|(name, output)| {
                Ok(pb::Output {
                    name: name.clone(),
                    store_path: (output.path(&drv.name, name)?).map(|p| p.base_name().to_string()),
                    content_address: content_address(output),
                })
            })
            .collect::<Result<_>>()?;
        let input_builds = (drv.input_drvs.iter())
            .map(|(p, used)| pb::InputBuild {
                handle: self.builds[p],
                selection: Some(selection(used)),
            })
            .collect();
        let hash_modulo = (self.drv.hash_cache.lock().unwrap().get(path))
            .filter(|h| h.kind == DrvHashKind::Regular && h.hex.is_some())
            .and_then(|h| Some(h.hashes.values().next()?.bytes().to_vec()));
        Ok(pb::BuildNode {
            handle,
            drv_path: path.base_name().to_string(),
            hash_modulo,
            outputs,
            input_sources: drv.input_srcs.iter().map(|p| self.sources[p]).collect(),
            input_builds,
            required_system_features: drv.required_system_features().into_iter().collect(),
            system: drv.platform,
            builder: drv.builder.into_bytes(),
            args: drv.args,
            env: (drv.env.into_iter())
                .map(|(name, value)| pb::EnvVar { name, value })
                .collect(),
            structured_attrs: drv.structured_attrs,
        })
    }
}

fn text_refs(origin: &SourceOrigin) -> impl Iterator<Item = &StorePath> {
    origin.text_refs().into_iter().flatten()
}

fn method(m: IngestionMethod) -> i32 {
    match m {
        IngestionMethod::Flat => pb::ContentAddressMethod::Flat,
        IngestionMethod::Recursive => pb::ContentAddressMethod::Nar,
        IngestionMethod::Text => pb::ContentAddressMethod::Text,
    }
    .into()
}

fn content_address(output: &DerivationOutput) -> Option<pb::ContentAddress> {
    match output {
        DerivationOutput::InputAddressed(_) | DerivationOutput::Deferred => None,
        DerivationOutput::Fixed { method: m, hash } => Some(pb::ContentAddress {
            method: method(*m),
            hash_algorithm: hash.algo.name().to_string(),
            digest: Some(hash.bytes().to_vec()),
        }),
        DerivationOutput::CaFloating { method: m, algo } => Some(pb::ContentAddress {
            method: method(*m),
            hash_algorithm: algo.name().to_string(),
            digest: None,
        }),
    }
}

fn selection(used: &InputNode) -> pb::OutputSelection {
    let children = used.children.iter();
    pb::OutputSelection {
        outputs: used.outputs.iter().cloned().collect(),
        dynamic: children.map(|(o, n)| (o.clone(), selection(n))).collect(),
    }
}

/// The filters of the source trees, sorted. Every source below a git tree
/// shares the set of its tracked files, too many to scan for each of them.
#[derive(Default)]
struct Filters(BTreeMap<usize, (Accepted, BTreeSet<PathBuf>)>);

impl Filters {
    fn below(&mut self, accepted: Accepted, dir: &Path) -> Option<pb::PathFilter> {
        let set = accepted.as_ref()?;
        // the entry holds the set, so its address stays its own
        let (_, sorted) = (self.0.entry(Arc::as_ptr(set) as usize))
            .or_insert_with(|| (accepted.clone(), set.iter().cloned().collect()));
        let accepted = (sorted.range(dir.to_path_buf()..))
            .map_while(|p| p.strip_prefix(dir).ok())
            .filter(|rel| !rel.as_os_str().is_empty())
            .map(path_to_internal)
            .collect();
        Some(pb::PathFilter { accepted })
    }
}

/// A write that failed because the reader is gone, as in `| head`, is no error.
pub fn written(r: io::Result<()>) -> Result<()> {
    match r {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => {
            Err(Error::io("cannot write to stdout", e))
        }
        _ => Ok(()),
    }
}
