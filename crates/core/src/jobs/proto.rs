//! `--format proto`: writes the jobs and their derivations as length-delimited
//! `iets.eval.v1.EvalEvent` messages.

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
use crate::store::drv::{
    Derivation, DerivationOutput, DrvHashKind, InputNode, load_derivation_from_store,
    path_derivation_modulo,
};
use crate::store::hash::{Hash, HashAlgo};
use crate::store::path::{IngestionMethod, StorePath, store_dir};
use crate::store::source::{Accepted, SourceKind, SourceOrigin, Src, SrcPath};
use crate::syntax::symbol::FxHashMap;
use crate::sys::path_to_internal;

pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/iets.eval.v1.rs"));
}

/// Reads derivations from their ATerm, so it needs `EvalConfig::keep_aterm`.
pub struct ProtoStream<W> {
    out: W,
    buf: Vec<u8>,
    drv: DrvState,
    known: SharedMap<StorePath, Known>,
    /// Handles of the nodes sent so far. The maps are separate because a `.drv`
    /// can be both a derivation to build and a plain file that another one reads.
    sources: FxHashMap<StorePath, u32>,
    builds: FxHashMap<StorePath, u32>,
    filters: Filters,
    summary: pb::EvalSummary,
}

/// A node that still has to be sent.
struct Pending {
    path: StorePath,
    is_source: bool,
    /// `None` until its inputs are on the stack too.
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
        };
        stream.write(Event::Header(pb::StreamHeader {
            store_dir: store_dir().to_string(),
        }))?;
        Ok(stream)
    }

    pub fn summary(&self) -> &pb::EvalSummary {
        &self.summary
    }

    /// If the derivation of a job cannot be read, sends an error for that job.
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
        let position = extra("pos").map(|p| position(&p));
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

    /// Sends `drv` and all its inputs that were not sent before. The outer
    /// error is a failed write, the inner one a derivation that cannot be read.
    ///
    /// Not recursive, because dependency chains can be thousands deep.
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

    /// Loads the node and lists its inputs.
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
        let (method, algo, digest) = match &origin.kind {
            SourceKind::Source => (IngestionMethod::Recursive, HashAlgo::Sha256, None),
            SourceKind::Text { .. } => (IngestionMethod::Text, HashAlgo::Sha256, None),
            SourceKind::Flat { hash } => (IngestionMethod::Flat, hash.algo, Some(hash)),
        };
        node.content_address = Some(content_address(method, algo, digest));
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
                    include: self.filters.below(accepted, &path),
                })
            }
            Src::Spool { name, accepted } => Origin::InputStore(pb::LocalPath {
                path: path_to_internal(&Path::new(&name).join(rel)),
                // the filter of a fetched input has paths relative to it, but with a leading `/`
                include: self.filters.below(accepted, &Path::new("/").join(rel)),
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
                    content_address: output_address(output),
                })
            })
            .collect::<Result<_>>()?;
        let input_builds = (drv.input_drvs.iter())
            .map(|(p, used)| pb::InputBuild {
                handle: self.builds[p],
                selection: Some(selection(used)),
            })
            .collect();
        let hash =
            path_derivation_modulo(path, &mut self.drv.hash_cache.lock().unwrap(), &mut |p| {
                self.drv.read_derivation(p, load_derivation_from_store)
            })?;
        let hash_modulo = (hash.hashes.values().next())
            .filter(|_| hash.kind == DrvHashKind::Regular && hash.hex.is_some())
            .map(|h| h.bytes().to_vec());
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

/// Splits the `file:line:column` of a job line.
fn position(json: &str) -> pb::Position {
    let pos: String = serde_json::from_str(json).expect("a JSON string");
    let mut parts = pos.rsplitn(3, ':');
    let mut number = || parts.next().and_then(|n| n.parse().ok());
    let column = number().expect("a column");
    let line = number().expect("a line");
    let file = parts.next().expect("a file").to_string();
    pb::Position { file, line, column }
}

fn text_refs(origin: &SourceOrigin) -> impl Iterator<Item = &StorePath> {
    origin.text_refs().into_iter().flatten()
}

fn content_address(
    method: IngestionMethod,
    algo: HashAlgo,
    digest: Option<&Hash>,
) -> pb::ContentAddress {
    let method = match method {
        IngestionMethod::Flat => pb::ContentAddressMethod::Flat,
        IngestionMethod::Recursive => pb::ContentAddressMethod::Nar,
        IngestionMethod::Text => pb::ContentAddressMethod::Text,
    };
    pb::ContentAddress {
        method: method.into(),
        hash_algorithm: algo.name().to_string(),
        digest: digest.map(|h| h.bytes().to_vec()),
    }
}

fn output_address(output: &DerivationOutput) -> Option<pb::ContentAddress> {
    match output {
        DerivationOutput::InputAddressed(_) | DerivationOutput::Deferred => None,
        DerivationOutput::Fixed { method, hash } => {
            Some(content_address(*method, hash.algo, Some(hash)))
        }
        DerivationOutput::CaFloating { method, algo } => {
            Some(content_address(*method, *algo, None))
        }
    }
}

fn selection(used: &InputNode) -> pb::OutputSelection {
    let children = used.children.iter();
    pb::OutputSelection {
        outputs: used.outputs.iter().cloned().collect(),
        dynamic: children.map(|(o, n)| (o.clone(), selection(n))).collect(),
    }
}

/// Sorted copies of the path filters, by the address of the original set. All
/// sources in a git repository share one set of tracked files, and scanning it
/// for each source would be slow.
#[derive(Default)]
struct Filters(BTreeMap<usize, (Accepted, BTreeSet<PathBuf>)>);

impl Filters {
    fn below(&mut self, accepted: Accepted, dir: &Path) -> Option<pb::FileList> {
        let set = accepted.as_ref()?;
        // the clone keeps the set alive, so its address is not reused
        let (_, sorted) = (self.0.entry(Arc::as_ptr(set) as usize))
            .or_insert_with(|| (accepted.clone(), set.iter().cloned().collect()));
        let paths = (sorted.range(dir.to_path_buf()..))
            .map_while(|p| p.strip_prefix(dir).ok())
            .filter(|rel| !rel.as_os_str().is_empty())
            .map(path_to_internal)
            .collect();
        Some(pb::FileList { paths })
    }
}

/// Ignores a closed pipe. This only happens on Windows; elsewhere SIGPIPE ends
/// the process.
pub fn written(r: io::Result<()>) -> Result<()> {
    match r {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => {
            Err(Error::io("cannot write to stdout", e))
        }
        _ => Ok(()),
    }
}
