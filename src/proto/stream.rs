//! Iterative, handle-interned bottom-up DAG emission and length-delimited
//! Buffa framing.
//!
//! `EvalEmitter` tracks emitted `SourceNode` and `BuildNode` handles per
//! stream so every shared node appears once, strictly before any node or target
//! that references it. Both source and build traversal use explicit stacks (no
//! recursion), allowing both synchronous stdout emission and incremental async
//! ConnectRPC submission (`TargetStepper`) with constant stack space and zero
//! whole-closure frame buffering.

use std::collections::{VecDeque, btree_map, btree_set};
use std::io::{self, Read, Write};
use std::mem;
use std::sync::Arc;
use std::time::Instant;

use buffa::{DecodeOptions, Message, MessageField, SizeCache, checked_encode_size, encoding};

use crate::error::{Error, Result};
use crate::store::drv::{Derivation, InputNode};
use crate::store::path::StorePath;
use crate::store::source::SourceOrigin;
use crate::syntax::symbol::{FxHashMap, FxHashSet};

use super::lower::{
    FilterIndex, LowerState, lower_build_node_with_digest, lower_derived_input, lower_source_node,
    store_path_to_proto,
};
use super::pb::iets::eval::v1 as pb;

/// Evaluated target handed to `EvalEmitter` without coupling `src/proto` to
/// `crate::jobs` or `crate::api`.
pub struct EvalTarget {
    pub attr_path: Vec<String>,
    pub drv_path: StorePath,
    pub meta_json: Option<String>,
    pub outputs: Vec<String>,
}

/// Non-fatal or fatal evaluation error emitted onto the proto stream.
pub struct EvalError {
    pub attr_path: Vec<String>,
    pub message: String,
    pub fatal: bool,
}

/// Stateful bottom-up DAG emitter over one evaluation stream.
pub struct EvalEmitter {
    next_seq: u64,
    next_handle: u32,
    source_handles: FxHashMap<StorePath, u32>,
    build_handles: FxHashMap<StorePath, u32>,
    filter_index: FilterIndex,
    source_node_count: u64,
    build_node_count: u64,
    pruned_node_count: u64,
    target_count: u64,
    error_count: u64,
    saw_fatal: bool,
    /// `StreamHeader.run_id`; empty for a run that is one stream.
    run_id: Vec<u8>,
    /// One worker's share of a multi-process run (`EvalSummary.run_part`).
    run_part: bool,
    /// The end of a multi-process run whose workers did not all finish.
    run_failed: bool,
    started: Instant,
}

impl Default for EvalEmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl EvalEmitter {
    pub fn new() -> Self {
        Self::with_capacity(0)
    }

    /// Creates an emitter with handle maps pre-sized for roughly `drv_hint`
    /// derivations so large closures avoid repeated hash-table rehashes.
    pub(crate) fn with_capacity(drv_hint: usize) -> Self {
        let mut build_handles = FxHashMap::default();
        let mut source_handles = FxHashMap::default();
        if drv_hint > 0 {
            build_handles.reserve(drv_hint);
            source_handles.reserve(drv_hint / 4);
        }
        Self {
            next_seq: 1,
            next_handle: 1,
            source_handles,
            build_handles,
            filter_index: FilterIndex::default(),
            source_node_count: 0,
            build_node_count: 0,
            pruned_node_count: 0,
            target_count: 0,
            error_count: 0,
            saw_fatal: false,
            run_id: Vec::new(),
            run_part: false,
            run_failed: false,
            started: Instant::now(),
        }
    }

    /// Makes this stream one of a multi-process run: one worker's share
    /// (`part`), or the run's end, which carries no nodes.
    pub(crate) fn set_run(&mut self, run_id: Vec<u8>, part: bool) {
        self.run_id = run_id;
        self.run_part = part;
    }

    /// What this stream carries is not the whole tree: some worker failed,
    /// the queue was not drained, or the caller dropped the submitter
    /// without finishing it.
    pub(crate) fn set_run_failed(&mut self) {
        self.run_failed = true;
    }

    pub fn saw_fatal(&self) -> bool {
        self.saw_fatal
    }

    pub fn has_build(&self, path: &StorePath) -> bool {
        self.build_handles.contains_key(path)
    }

    fn alloc_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq += 1;
        s
    }

    fn alloc_handle(&mut self) -> Result<u32> {
        let h = self.next_handle;
        self.next_handle = self
            .next_handle
            .checked_add(1)
            .ok_or_else(|| Error::Protocol("eval stream handle space exhausted".into()))?;
        Ok(h)
    }

    /// Builds the mandatory opening `StreamHeader` frame.
    pub fn make_header(
        &mut self,
        store_dir: &str,
        eval_options_fingerprint: Vec<u8>,
    ) -> pb::EvalEvent {
        pb::EvalEvent {
            seq: self.alloc_seq(),
            event: Some(pb::eval_event::Event::Header(Box::new(pb::StreamHeader {
                store_dir: store_dir.to_string(),
                evaluator_version: env!("IETS_VERSION").to_string(),
                eval_options_fingerprint,
                run_id: self.run_id.clone(),
                ..Default::default()
            }))),
            ..Default::default()
        }
    }

    /// Emits the opening `StreamHeader` frame through `emit`.
    pub fn emit_header(
        &mut self,
        store_dir: &str,
        eval_options_fingerprint: Vec<u8>,
        mut emit: impl FnMut(pb::EvalEvent) -> Result<()>,
    ) -> Result<()> {
        let frame = self.make_header(store_dir, eval_options_fingerprint);
        emit(frame)
    }

    /// Starts an iterative, frame-by-frame traversal for one target so callers
    /// (including async ConnectRPC writers) can yield each frame without
    /// buffering an entire closure in memory.
    pub fn start_target(&self, target: EvalTarget) -> TargetStepper {
        TargetStepper::new(target)
    }

    /// Builds a scoped or fatal `TargetError` frame.
    pub fn make_error(&mut self, err: EvalError) -> pb::EvalEvent {
        self.error_count += 1;
        if err.fatal {
            self.saw_fatal = true;
        }
        pb::EvalEvent {
            seq: self.alloc_seq(),
            event: Some(pb::eval_event::Event::TargetError(Box::new(
                pb::TargetError {
                    attr_path: err.attr_path,
                    message: err.message,
                    fatal: err.fatal,
                    ..Default::default()
                },
            ))),
            ..Default::default()
        }
    }

    /// Emits a scoped or fatal `TargetError` frame through `emit`.
    pub fn emit_error(
        &mut self,
        err: EvalError,
        mut emit: impl FnMut(pb::EvalEvent) -> Result<()>,
    ) -> Result<()> {
        let frame = self.make_error(err);
        emit(frame)
    }

    /// Builds the closing `EvalSummary` frame alongside its summary copy.
    pub fn make_summary(&mut self) -> (pb::EvalEvent, pb::EvalSummary) {
        let summary = pb::EvalSummary {
            // a worker's share is never the whole tree
            tree_complete: !self.saw_fatal && !self.run_part && !self.run_failed,
            run_part: self.run_part,
            source_node_count: self.source_node_count,
            build_node_count: self.build_node_count,
            pruned_node_count: self.pruned_node_count,
            target_count: self.target_count,
            error_count: self.error_count,
            wall_ms: self.started.elapsed().as_millis() as u64,
            ..Default::default()
        };
        let frame = pb::EvalEvent {
            seq: self.alloc_seq(),
            event: Some(pb::eval_event::Event::Summary(Box::new(summary.clone()))),
            ..Default::default()
        };
        (frame, summary)
    }

    /// Emits the closing `EvalSummary` frame through `emit`.
    pub fn emit_summary(
        &mut self,
        mut emit: impl FnMut(pb::EvalEvent) -> Result<()>,
    ) -> Result<pb::EvalSummary> {
        let (frame, summary) = self.make_summary();
        emit(frame)?;
        Ok(summary)
    }
}

struct SourceFrame {
    path: StorePath,
    origin: Option<SourceOrigin>,
    pending_refs: VecDeque<StorePath>,
    ref_handles: Vec<u32>,
    external_refs: Vec<StorePath>,
}

struct BuildFrame {
    drv_path: StorePath,
    drv: Derivation,
    hash_derivation_modulo: Option<pb::Digest>,
    pending_srcs: btree_set::IntoIter<StorePath>,
    source_handles: Vec<u32>,
    pending_deps: btree_map::IntoIter<StorePath, InputNode>,
    input_builds: Vec<pb::DerivedInput>,
    active_dep: Option<InputNode>,
}

/// Iterative post-order DAG walker producing one `EvalEvent` per call to
/// [`TargetStepper::next_frame`].
pub struct TargetStepper {
    target: Option<EvalTarget>,
    build_stack: Vec<BuildFrame>,
    /// The derivations of `build_stack`, the one being advanced included,
    /// for the cycle check: a deep chain would rescan the stack per input.
    active_builds: FxHashSet<StorePath>,
    source_stack: Vec<SourceFrame>,
    /// The paths of `source_stack`, the frame being advanced included: the
    /// cycle check for a long reference chain, as for builds.
    active_sources: FxHashSet<StorePath>,
}

impl TargetStepper {
    fn new(target: EvalTarget) -> Self {
        Self {
            target: Some(target),
            build_stack: Vec::new(),
            active_builds: FxHashSet::default(),
            source_stack: Vec::new(),
            active_sources: FxHashSet::default(),
        }
    }

    /// Advances the traversal until the next `EvalEvent` is ready, or returns
    /// `Ok(None)` once the target's `TargetBinding` has been emitted.
    pub fn next_frame(
        &mut self,
        emitter: &mut EvalEmitter,
        state: &LowerState,
        include_locations: bool,
        pruned: Option<&FxHashSet<StorePath>>,
        mut pending_drvs: Option<&mut FxHashMap<StorePath, Arc<Derivation>>>,
    ) -> Result<Option<pb::EvalEvent>> {
        loop {
            // 1. Drain any in-progress source reference stack first.
            if let Some(mut sf) = self.source_stack.pop() {
                if let Some(&existing) = emitter.source_handles.get(&sf.path) {
                    self.active_sources.remove(&sf.path);
                    self.record_source_handle(existing);
                    continue;
                }
                if let Some(next_ref) = sf.pending_refs.pop_front() {
                    if let Some(&h) = emitter.source_handles.get(&next_ref) {
                        sf.ref_handles.push(h);
                        self.source_stack.push(sf);
                    } else {
                        if self.active_sources.contains(&next_ref) {
                            return Err(Error::Protocol(format!(
                                "cyclic source reference involving '{next_ref}'"
                            )));
                        }
                        self.source_stack.push(sf);
                        self.push_source(state, next_ref)?;
                    }
                    continue;
                }

                sf.ref_handles.sort_unstable();
                sf.ref_handles.dedup();
                let handle = emitter.alloc_handle()?;
                let node = lower_source_node(
                    handle,
                    &sf.path,
                    sf.origin.as_ref(),
                    sf.ref_handles,
                    sf.external_refs,
                    &mut emitter.filter_index,
                )?;
                self.active_sources.remove(&sf.path);
                emitter.source_handles.insert(sf.path, handle);
                emitter.source_node_count += 1;
                self.record_source_handle(handle);
                return Ok(Some(pb::EvalEvent {
                    seq: emitter.alloc_seq(),
                    event: Some(pb::eval_event::Event::SourceNode(Box::new(node))),
                    ..Default::default()
                }));
            }

            // 2. Advance the active build stack frame.
            if let Some(mut bf) = self.build_stack.pop() {
                if let Some(&existing) = emitter.build_handles.get(&bf.drv_path) {
                    self.active_builds.remove(&bf.drv_path);
                    self.record_build_handle(existing);
                    continue;
                }
                if let Some(src) = bf.pending_srcs.next() {
                    if let Some(&h) = emitter.source_handles.get(&src) {
                        bf.source_handles.push(h);
                        self.build_stack.push(bf);
                    } else {
                        self.build_stack.push(bf);
                        self.push_source(state, src)?;
                    }
                    continue;
                }
                if let Some((dep_drv, input_node)) = bf.pending_deps.next() {
                    if let Some(&h) = emitter.build_handles.get(&dep_drv) {
                        bf.input_builds.push(lower_derived_input(h, input_node));
                        self.build_stack.push(bf);
                        continue;
                    }
                    if self.active_builds.contains(&dep_drv) {
                        return Err(Error::Protocol(format!(
                            "cyclic derivation dependency involving '{dep_drv}'"
                        )));
                    }
                    bf.active_dep = Some(input_node);
                    self.build_stack.push(bf);
                    if let Some(pruned_frame) = self.push_or_prune_build(
                        emitter,
                        state,
                        dep_drv,
                        pruned,
                        pending_drvs.as_deref_mut(),
                    )? {
                        return Ok(Some(pruned_frame));
                    }
                    continue;
                }

                bf.source_handles.sort_unstable();
                bf.source_handles.dedup();
                let location = if include_locations {
                    state.resolve_location(&bf.drv_path)
                } else {
                    None
                };
                let handle = emitter.alloc_handle()?;
                let node = lower_build_node_with_digest(
                    handle,
                    &bf.drv_path,
                    bf.drv,
                    bf.hash_derivation_modulo,
                    bf.source_handles,
                    bf.input_builds,
                    location,
                )?;
                self.active_builds.remove(&bf.drv_path);
                emitter.build_handles.insert(bf.drv_path, handle);
                emitter.build_node_count += 1;
                self.record_build_handle(handle);
                return Ok(Some(pb::EvalEvent {
                    seq: emitter.alloc_seq(),
                    event: Some(pb::eval_event::Event::BuildNode(Box::new(node))),
                    ..Default::default()
                }));
            }

            // 3. No work on either stack: either seed the root build or emit TargetBinding.
            let Some(target) = self.target.take() else {
                return Ok(None);
            };
            if let Some(&root_handle) = emitter.build_handles.get(&target.drv_path) {
                emitter.target_count += 1;
                return Ok(Some(pb::EvalEvent {
                    seq: emitter.alloc_seq(),
                    event: Some(pb::eval_event::Event::TargetBinding(Box::new(
                        pb::TargetBinding {
                            attr_path: target.attr_path,
                            root_handle,
                            meta_json: target.meta_json,
                            outputs: target.outputs,
                            ..Default::default()
                        },
                    ))),
                    ..Default::default()
                }));
            }
            let root_drv = target.drv_path.clone();
            self.target = Some(target);
            if let Some(pruned_frame) = self.push_or_prune_build(
                emitter,
                state,
                root_drv,
                pruned,
                pending_drvs.as_deref_mut(),
            )? {
                return Ok(Some(pruned_frame));
            }
        }
    }

    fn push_source(&mut self, state: &LowerState, path: StorePath) -> Result<()> {
        // What this evaluation recorded comes first: a `toFile` text can be
        // named `*.drv`. A `.drv` taken as an `inputSrc` travels as its text,
        // which the evaluator keeps (`builtins::derivation`); a `BuildNode`
        // does not put the file at the receiver, so a missing text is an
        // error rather than a `StoreReference`.
        let origin = match state.origin(&path) {
            Some(o) => Some(o),
            None if path.is_derivation() => {
                let (aterm, refs) = state.load_drv_source(&path)?;
                Some(SourceOrigin::text(aterm.as_ref().clone(), refs))
            }
            None => None,
        };
        let mut pending_refs = VecDeque::new();
        let mut external_refs = Vec::new();
        if let Some(orig) = origin.as_ref() {
            for r in orig.text_refs().into_iter().flatten() {
                if r == &path {
                    continue;
                }
                if state.has_origin(r) || r.is_derivation() {
                    pending_refs.push_back(r.clone());
                } else {
                    external_refs.push(r.clone());
                }
            }
        }
        self.active_sources.insert(path.clone());
        self.source_stack.push(SourceFrame {
            path,
            origin,
            pending_refs,
            ref_handles: Vec::new(),
            external_refs,
        });
        Ok(())
    }

    fn push_or_prune_build(
        &mut self,
        emitter: &mut EvalEmitter,
        state: &LowerState,
        drv_path: StorePath,
        pruned: Option<&FxHashSet<StorePath>>,
        pending_drvs: Option<&mut FxHashMap<StorePath, Arc<Derivation>>>,
    ) -> Result<Option<pb::EvalEvent>> {
        if pruned.is_some_and(|set| set.contains(&drv_path)) {
            state.evict_drv_payload(&drv_path);
            let handle = emitter.alloc_handle()?;
            let stub = pb::PrunedNode {
                handle,
                drv_path: MessageField::some(store_path_to_proto(&drv_path)?),
                ..Default::default()
            };
            emitter.build_handles.insert(drv_path, handle);
            emitter.pruned_node_count += 1;
            self.record_build_handle(handle);
            return Ok(Some(pb::EvalEvent {
                seq: emitter.alloc_seq(),
                event: Some(pb::eval_event::Event::PrunedNode(Box::new(stub))),
                ..Default::default()
            }));
        }

        let drv = match pending_drvs.and_then(|m| m.remove(&drv_path)) {
            Some(cached) => {
                // Drop `DrvInfo`'s retained payload so single-owner
                // `Arc::try_unwrap` moves fields without cloning.
                state.evict_drv_payload(&drv_path);
                cached
            }
            None => state.take_derivation_arc(&drv_path)?,
        };
        // Resolve hash_derivation_modulo before taking ownership and moving
        // input_srcs/input_drvs out of `drv`, so store-loaded derivations that
        // missed `hash_cache` still see their full inputs.
        let hash_derivation_modulo = state.uniform_modulo_digest(&drv_path, &drv);
        let mut owned_drv = Arc::try_unwrap(drv).unwrap_or_else(|arc| (*arc).clone());
        let src_len = owned_drv.input_srcs.len();
        let dep_len = owned_drv.input_drvs.len();
        let pending_srcs = mem::take(&mut owned_drv.input_srcs).into_iter();
        let pending_deps = mem::take(&mut owned_drv.input_drvs).into_iter();
        self.active_builds.insert(drv_path.clone());
        self.build_stack.push(BuildFrame {
            drv_path,
            drv: owned_drv,
            hash_derivation_modulo,
            pending_srcs,
            source_handles: Vec::with_capacity(src_len),
            pending_deps,
            input_builds: Vec::with_capacity(dep_len),
            active_dep: None,
        });
        Ok(None)
    }

    fn record_source_handle(&mut self, handle: u32) {
        if let Some(parent) = self.source_stack.last_mut() {
            parent.ref_handles.push(handle);
        } else if let Some(parent) = self.build_stack.last_mut() {
            parent.source_handles.push(handle);
        }
    }

    fn record_build_handle(&mut self, handle: u32) {
        if let Some(parent) = self.build_stack.last_mut()
            && let Some(input_node) = parent.active_dep.take()
        {
            parent
                .input_builds
                .push(lower_derived_input(handle, input_node));
        }
    }
}

/// Reusable encoder for varint length-delimited binary `EvalEvent` streams.
/// Keeps one `SizeCache` and byte buffer across frames so large `BuildNode`s do
/// not reallocate on every record.
pub struct ProtoFrameWriter {
    cache: SizeCache,
    buf: Vec<u8>,
}

impl Default for ProtoFrameWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl ProtoFrameWriter {
    pub fn new() -> Self {
        Self {
            cache: SizeCache::new(),
            buf: Vec::with_capacity(4096),
        }
    }

    pub fn write_frame<W: Write>(&mut self, out: &mut W, frame: &pb::EvalEvent) -> io::Result<()> {
        self.cache.clear();
        self.buf.clear();
        let len = frame.compute_size(&mut self.cache);
        checked_encode_size(len).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        encoding::encode_varint(len as u64, &mut self.buf);
        frame.write_to(&mut self.cache, &mut self.buf);
        out.write_all(&self.buf)
    }

    /// Encodes one `EvalEvent` as a single Proto3 JSON line (NDJSON) into the
    /// reusable buffer before writing to `out`, avoiding per-field `Write`
    /// dispatch on large `BuildNode`s.
    pub fn write_json_frame<W: Write>(
        &mut self,
        out: &mut W,
        frame: &pb::EvalEvent,
    ) -> io::Result<()> {
        self.buf.clear();
        serde_json::to_writer(&mut self.buf, frame)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.buf.push(b'\n');
        out.write_all(&self.buf)
    }
}

/// Reads one varint length-delimited `EvalEvent` from `input`, returning
/// `Ok(None)` on clean EOF at a frame boundary.
pub fn read_proto_frame<R: Read>(input: &mut R) -> io::Result<Option<pb::EvalEvent>> {
    let mut first = [0u8; 1];
    match input.read(&mut first)? {
        0 => Ok(None),
        _ => {
            let mut chained = first.as_slice().chain(input);
            let frame = DecodeOptions::new().decode_length_delimited_reader(&mut chained)?;
            Ok(Some(frame))
        }
    }
}

/// Writes one `EvalEvent` as a single Proto3 JSON line (NDJSON).
/// Buffa base64-encodes `bytes` fields so non-UTF-8 paths and env values
/// round-trip without loss.
pub fn write_json_frame<W: Write>(out: &mut W, frame: &pb::EvalEvent) -> io::Result<()> {
    serde_json::to_writer(&mut *out, frame)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    out.write_all(b"\n")
}
