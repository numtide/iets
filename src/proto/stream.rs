//! Iterative, handle-interned bottom-up DAG emission and length-delimited
//! Buffa framing.
//!
//! `EvalEmitter` tracks emitted `SourceNode` and `BuildNode` handles per
//! stream so every shared node appears once, strictly before any node or target
//! that references it. Both source and build traversal use explicit stacks (no
//! recursion), allowing both synchronous stdout emission and incremental async
//! ConnectRPC submission (`TargetStepper`) with constant stack space and zero
//! whole-closure frame buffering.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::ops::Bound;
use std::sync::Arc;
use std::time::Instant;

use buffa::{DecodeOptions, Message, MessageField, SizeCache, checked_encode_size, encoding};

use crate::error::{Error, Result};
use crate::store::drv::{Derivation, InputNode};
use crate::store::path::StorePath;
use crate::store::source::{SourceKind, SourceOrigin, SrcPath};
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

/// Run-level metadata placed on every `StreamHeader` in an evaluation run.
#[derive(Clone, Debug, Default)]
pub struct StreamMeta {
    pub eval_options_fingerprint: Vec<u8>,
    pub source_root: Vec<u8>,
}

/// Precomputed metadata carried onto a [`pb::PrunedNode`] so receivers can
/// mount outputs and key action caches without fetching the pruned `.drv`.
#[derive(Clone, Debug)]
pub struct PrunedInfo {
    pub hash_derivation_modulo: Option<Vec<u8>>,
    pub outputs: Vec<pb::OutputSpec>,
}

/// Retained derivation and pre-resolved modulo digest for one missing node
/// negotiated by [`super::client`], avoiding duplicate lookups during emission.
pub struct PendingDrv {
    pub drv: Arc<Derivation>,
    pub hash_derivation_modulo: Option<Vec<u8>>,
}

/// Optional pre-negotiated cache state supplied during `--submit` runs.
pub struct NegotiationCache<'a> {
    pub pruned_builds: &'a mut FxHashMap<StorePath, PrunedInfo>,
    pub pruned_sources: &'a FxHashSet<StorePath>,
    pub pending_drvs: &'a mut FxHashMap<StorePath, PendingDrv>,
}

/// Stateful bottom-up DAG emitter over one evaluation stream.
pub struct EvalEmitter {
    next_seq: u64,
    next_handle: u32,
    source_handles: FxHashMap<StorePath, u32>,
    build_handles: FxHashMap<StorePath, u32>,
    /// Derivations whose own node failed to lower or to fit one event, with
    /// the message: the attempt consumed the typed payload, so a later target
    /// that reaches one fails with this instead of reading the `.drv`.
    failed_builds: FxHashMap<StorePath, String>,
    filter_index: FilterIndex,
    source_node_count: u64,
    build_node_count: u64,
    pruned_node_count: u64,
    target_count: u64,
    error_count: u64,
    saw_fatal: bool,
    /// `StreamHeader.run_id`; empty for a run that is one stream.
    run_id: Vec<u8>,
    /// This stream's role in a multi-process run (`EvalSummary.run`).
    run: Option<pb::eval_summary::Run>,
    /// The end of a multi-process run whose workers did not all finish.
    run_failed: bool,
    /// The largest event one message may carry ([`Self::limit_event_bytes`]).
    max_event_bytes: Option<usize>,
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
            failed_builds: FxHashMap::default(),
            filter_index: FilterIndex::default(),
            source_node_count: 0,
            build_node_count: 0,
            pruned_node_count: 0,
            target_count: 0,
            error_count: 0,
            saw_fatal: false,
            run_id: Vec::new(),
            run: None,
            run_failed: false,
            max_event_bytes: None,
            started: Instant::now(),
        }
    }

    /// Makes every node this stream sends fit one message of at most `max`
    /// bytes, such as a `SubmitRequest`: a node whose event alone is larger
    /// is an error of the target being lowered, and is not sent.
    pub(crate) fn limit_event_bytes(&mut self, max: usize) {
        self.max_event_bytes = Some(max);
    }

    /// `event` as the next frame. Above [`Self::limit_event_bytes`] it is an
    /// error instead, and `handle`, the last one given out, is given back,
    /// so the handles stay dense and nothing can name the node.
    fn node_frame(
        &mut self,
        event: pb::eval_event::Event,
        handle: Option<u32>,
        what: &str,
        path: &StorePath,
    ) -> Result<pb::EvalEvent> {
        let mut frame = pb::EvalEvent {
            seq: self.next_seq,
            event: Some(event),
            ..Default::default()
        };
        if let Some(max) = self.max_event_bytes {
            let len = field_len(&frame);
            if len > max {
                if let Some(h) = handle
                    && h.checked_add(1) == Some(self.next_handle)
                {
                    self.next_handle = h;
                }
                return Err(Error::Protocol(format!(
                    "the {what} of '{path}' is {len} bytes as one event, more than the {max} one message carries; it is not sent"
                )));
            }
        }
        frame.seq = self.alloc_seq();
        Ok(frame)
    }

    /// Makes this stream one worker's share of the multi-process run `run_id`.
    pub(crate) fn set_run_part(&mut self, run_id: Vec<u8>) {
        self.run_id = run_id;
        self.run = Some(pb::eval_summary::Run::Part(Box::default()));
    }

    /// Makes this stream the end of the multi-process run `run_id`, which
    /// carries no nodes, after `expected_part_count` worker part streams
    /// completed.
    pub(crate) fn set_run_close(&mut self, run_id: Vec<u8>, expected_part_count: u32) {
        self.run_id = run_id;
        self.run = Some(pb::eval_summary::Run::Close(Box::new(pb::RunClose {
            expected_part_count,
            ..Default::default()
        })));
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

    pub fn has_source(&self, path: &StorePath) -> bool {
        self.source_handles.contains_key(path)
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
    pub fn make_header(&mut self, store_dir: &str, meta: StreamMeta) -> pb::EvalEvent {
        pb::EvalEvent {
            seq: self.alloc_seq(),
            event: Some(pb::eval_event::Event::Header(Box::new(pb::StreamHeader {
                store_dir: store_dir.to_string(),
                evaluator_version: env!("IETS_VERSION").to_string(),
                eval_options_fingerprint: meta.eval_options_fingerprint,
                run_id: self.run_id.clone(),
                source_root: meta.source_root,
                ..Default::default()
            }))),
            ..Default::default()
        }
    }

    /// Emits the opening `StreamHeader` frame through `emit`.
    pub fn emit_header(
        &mut self,
        store_dir: &str,
        meta: StreamMeta,
        mut emit: impl FnMut(pb::EvalEvent) -> Result<()>,
    ) -> Result<()> {
        let frame = self.make_header(store_dir, meta);
        emit(frame)
    }

    /// Starts an iterative, frame-by-frame traversal for one target so callers
    /// (including async ConnectRPC writers) can yield each frame without
    /// buffering an entire closure in memory.
    pub fn start_target(&self, target: EvalTarget) -> TargetStepper {
        TargetStepper::new(target)
    }

    /// Builds a scoped or fatal `TargetError` frame. Under
    /// `limit_event_bytes` it is cut to fit one message (`fit_error`), so a
    /// huge `throw` cannot fail the whole stream.
    pub fn make_error(&mut self, err: EvalError) -> pb::EvalEvent {
        self.error_count += 1;
        if err.fatal {
            self.saw_fatal = true;
        }
        let EvalError {
            mut attr_path,
            mut message,
            fatal,
        } = err;
        if let Some(max) = self.max_event_bytes {
            fit_error(&mut attr_path, &mut message, fatal, max);
        }
        pb::EvalEvent {
            seq: self.alloc_seq(),
            event: Some(pb::eval_event::Event::TargetError(Box::new(
                pb::TargetError {
                    attr_path,
                    message,
                    fatal,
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
            tree_complete: !self.saw_fatal
                && !matches!(self.run, Some(pb::eval_summary::Run::Part(_)))
                && !self.run_failed,
            run: self.run.clone(),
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

/// The origin of the source `path` and the paths its text refers to: those
/// that are sources of this stream themselves (recorded, or a `.drv`), then
/// those outside it. What this evaluation recorded comes first: a `toFile`
/// text can be named `*.drv`. A `.drv` taken as an `inputSrc` travels as its
/// text, which the evaluator keeps (`builtins::derivation`); a `BuildNode`
/// does not put the file at the receiver, so a missing text is an error
/// rather than a `StoreReference`.
pub(crate) fn source_refs(
    state: &LowerState,
    path: &StorePath,
) -> Result<(Option<SourceOrigin>, Vec<StorePath>, Vec<StorePath>)> {
    let origin = match state.origin(path) {
        Some(o) => Some(o),
        None if path.is_derivation() => {
            // the text the table keeps, shared: a negotiation reads only its
            // references, and a stream that sends it sends the same bytes
            let (aterm, references) = state.load_drv_source(path)?;
            Some(SourceOrigin {
                at: SrcPath::mem(aterm),
                kind: SourceKind::Text { references },
                nar: None,
            })
        }
        None => None,
    };
    let mut pending = Vec::new();
    let mut external = Vec::new();
    for r in origin
        .iter()
        .flat_map(|o| o.text_refs().into_iter().flatten())
    {
        if r == path {
            continue;
        }
        if r.is_derivation() || state.has_origin(r) {
            pending.push(r.clone());
        } else {
            external.push(r.clone());
        }
    }
    Ok((origin, pending, external))
}

/// What `message` adds as one field of another message: its encoded size and
/// the field tag and length in front of it (one tag byte: fields below 16).
pub(crate) fn field_len(message: &impl Message) -> usize {
    let len = message.encoded_len() as usize;
    len + 1 + encoding::varint_len(len as u64)
}

/// Cuts a `TargetError` to fit one message of `max` bytes, the field tag and
/// length that put it in a `SubmitRequest` included: the tail of the message
/// first, then trailing components of the attribute path, each noted at the
/// end of the message. `fatal` is kept.
fn fit_error(attr_path: &mut Vec<String>, message: &mut String, fatal: bool, max: usize) {
    let len = |attr_path: &[String], message: &str| {
        let frame = pb::EvalEvent {
            // the widest sequence number
            seq: u64::MAX,
            event: Some(pb::eval_event::Event::TargetError(Box::new(
                pb::TargetError {
                    attr_path: attr_path.to_vec(),
                    message: message.to_owned(),
                    fatal,
                    ..Default::default()
                },
            ))),
            ..Default::default()
        };
        field_len(&frame)
    };
    if len(attr_path, message) <= max {
        return;
    }
    // room for the notes added below
    const NOTES: usize = 128;
    // each component takes its bytes, its length and its tag off the frame,
    // whose own lengths only shrink with it: sized once, not per component
    let mut kept = attr_path.len();
    let mut kept_len = len(attr_path, "");
    while kept > 0 && kept_len + NOTES > max {
        kept -= 1;
        let c = attr_path[kept].len();
        kept_len -= 1 + encoding::varint_len(c as u64) + c;
    }
    let cut_components = attr_path.len() - kept;
    attr_path.truncate(kept);
    let mut end = max
        .saturating_sub(len(attr_path, "") + NOTES)
        .min(message.len());
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    let cut = message.len() - end;
    message.truncate(end);
    if cut > 0 {
        message.push_str(&format!(" [{cut} more bytes not sent]"));
    }
    if cut_components > 0 {
        message.push_str(&format!(
            " [{cut_components} trailing attribute path components not sent]"
        ));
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
    /// Taken from the evaluator's table when the text can be rendered again,
    /// so this frame owns it and lowering moves it out; given back if the
    /// target fails first ([`TargetStepper::give_back`]).
    drv: Arc<Derivation>,
    hash_derivation_modulo: Option<Vec<u8>>,
    /// The input source and input derivation walked last.
    last_src: Option<StorePath>,
    last_dep: Option<StorePath>,
    source_handles: Vec<u32>,
    input_builds: Vec<pb::DerivedInput>,
    active_dep: Option<InputNode>,
}

impl BuildFrame {
    fn next_src(&mut self) -> Option<StorePath> {
        let next = match &self.last_src {
            None => self.drv.input_srcs.iter().next(),
            Some(last) => (self.drv.input_srcs)
                .range::<StorePath, _>((Bound::Excluded(last), Bound::Unbounded))
                .next(),
        }?
        .clone();
        self.last_src = Some(next.clone());
        Some(next)
    }

    fn next_dep(&mut self) -> Option<(StorePath, InputNode)> {
        let (path, node) = match &self.last_dep {
            None => self.drv.input_drvs.iter().next(),
            Some(last) => (self.drv.input_drvs)
                .range::<StorePath, _>((Bound::Excluded(last), Bound::Unbounded))
                .next(),
        }?;
        let (path, node) = (path.clone(), node.clone());
        self.last_dep = Some(path.clone());
        Some((path, node))
    }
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
    /// `Ok(None)` once the target's `TargetBinding` has been emitted. After
    /// an error the target is over, and its unfinished derivations are given
    /// back to the evaluator's table; one whose own node failed is not, and
    /// fails a later target with the same error.
    pub fn next_frame(
        &mut self,
        emitter: &mut EvalEmitter,
        state: &LowerState,
        include_locations: bool,
        cache: Option<NegotiationCache<'_>>,
    ) -> Result<Option<pb::EvalEvent>> {
        let frame = self.step(emitter, state, include_locations, cache);
        if frame.is_err() {
            self.give_back(state);
        }
        frame
    }

    /// The derivations this failed target took and did not emit go back to
    /// the evaluator's table, as they were: a later target that reaches one
    /// lowers it, and a later read of its `.drv` finds it. Nothing is left
    /// to walk, so the next call is the end.
    fn give_back(&mut self, state: &LowerState) {
        for bf in self.build_stack.drain(..) {
            state.give_back_drv(&bf.drv_path, bf.drv);
        }
        self.active_builds.clear();
        self.target = None;
        self.source_stack.clear();
        self.active_sources.clear();
    }

    fn step(
        &mut self,
        emitter: &mut EvalEmitter,
        state: &LowerState,
        include_locations: bool,
        mut cache: Option<NegotiationCache<'_>>,
    ) -> Result<Option<pb::EvalEvent>> {
        let pruned_sources = cache.as_ref().map(|c| c.pruned_sources);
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
                        self.push_source(state, next_ref, pruned_sources)?;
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
                let frame = emitter.node_frame(
                    pb::eval_event::Event::SourceNode(Box::new(node)),
                    Some(handle),
                    "source",
                    &sf.path,
                )?;
                self.active_sources.remove(&sf.path);
                emitter.source_handles.insert(sf.path, handle);
                emitter.source_node_count += 1;
                self.record_source_handle(handle);
                return Ok(Some(frame));
            }

            // 2. Advance the active build stack frame.
            if let Some(mut bf) = self.build_stack.pop() {
                if let Some(&existing) = emitter.build_handles.get(&bf.drv_path) {
                    self.active_builds.remove(&bf.drv_path);
                    self.record_build_handle(existing);
                    continue;
                }
                if let Some(src) = bf.next_src() {
                    if let Some(&h) = emitter.source_handles.get(&src) {
                        bf.source_handles.push(h);
                        self.build_stack.push(bf);
                    } else {
                        self.build_stack.push(bf);
                        self.push_source(state, src, pruned_sources)?;
                    }
                    continue;
                }
                if let Some((dep_drv, input_node)) = bf.next_dep() {
                    if let Some(&h) = emitter.build_handles.get(&dep_drv) {
                        bf.input_builds.push(lower_derived_input(h, input_node));
                        self.build_stack.push(bf);
                        continue;
                    }
                    if self.active_builds.contains(&dep_drv) {
                        self.build_stack.push(bf);
                        return Err(Error::Protocol(format!(
                            "cyclic derivation dependency involving '{dep_drv}'"
                        )));
                    }
                    bf.active_dep = Some(input_node);
                    self.build_stack.push(bf);
                    if let Some(pruned_frame) =
                        self.push_or_prune_build(emitter, state, dep_drv, cache.as_mut())?
                    {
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
                let handle = match emitter.alloc_handle() {
                    Ok(h) => h,
                    Err(e) => {
                        self.build_stack.push(bf);
                        return Err(e);
                    }
                };
                // the only owner unless the table keeps it (it cannot be
                // rendered again), so lowering moves its fields out
                let drv = Arc::try_unwrap(bf.drv).unwrap_or_else(|arc| (*arc).clone());
                let frame = lower_build_node_with_digest(
                    handle,
                    &bf.drv_path,
                    drv,
                    bf.hash_derivation_modulo,
                    bf.source_handles,
                    bf.input_builds,
                    location,
                )
                .and_then(|node| {
                    emitter.node_frame(
                        pb::eval_event::Event::BuildNode(Box::new(node)),
                        Some(handle),
                        "derivation",
                        &bf.drv_path,
                    )
                });
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(e) => {
                        emitter.failed_builds.insert(bf.drv_path, e.to_string());
                        return Err(e);
                    }
                };
                self.active_builds.remove(&bf.drv_path);
                emitter.build_handles.insert(bf.drv_path, handle);
                emitter.build_node_count += 1;
                self.record_build_handle(handle);
                return Ok(Some(frame));
            }

            // 3. No work on either stack: either seed the root build or emit TargetBinding.
            let Some(target) = self.target.take() else {
                return Ok(None);
            };
            if let Some(&root_handle) = emitter.build_handles.get(&target.drv_path) {
                let frame = emitter.node_frame(
                    pb::eval_event::Event::TargetBinding(Box::new(pb::TargetBinding {
                        attr_path: target.attr_path,
                        root_handle,
                        meta_json: target.meta_json,
                        outputs: target.outputs,
                        ..Default::default()
                    })),
                    None,
                    "binding",
                    &target.drv_path,
                )?;
                emitter.target_count += 1;
                return Ok(Some(frame));
            }
            let root_drv = target.drv_path.clone();
            self.target = Some(target);
            if let Some(pruned_frame) =
                self.push_or_prune_build(emitter, state, root_drv, cache.as_mut())?
            {
                return Ok(Some(pruned_frame));
            }
        }
    }

    fn push_source(
        &mut self,
        state: &LowerState,
        path: StorePath,
        pruned_sources: Option<&FxHashSet<StorePath>>,
    ) -> Result<()> {
        // The server already has a pruned source: a zero-byte StoreReference
        // stub, without reading local metadata, sorting PathFilter sets, or
        // walking transitive InlineContent refs.
        let (origin, pending_refs, external_refs) =
            if pruned_sources.is_some_and(|set| set.contains(&path)) {
                (None, Vec::new(), Vec::new())
            } else {
                source_refs(state, &path)?
            };
        self.active_sources.insert(path.clone());
        self.source_stack.push(SourceFrame {
            path,
            origin,
            pending_refs: pending_refs.into(),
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
        cache: Option<&mut NegotiationCache<'_>>,
    ) -> Result<Option<pb::EvalEvent>> {
        let mut pending = None;
        if let Some(cache) = cache {
            if let Some(info) = cache.pruned_builds.remove(&drv_path) {
                let pb_drv_path = store_path_to_proto(&drv_path)?;
                let handle = emitter.alloc_handle()?;
                let stub = pb::PrunedNode {
                    handle,
                    drv_path: MessageField::some(pb_drv_path),
                    hash_derivation_modulo: info.hash_derivation_modulo.unwrap_or_default(),
                    outputs: info.outputs,
                    ..Default::default()
                };
                let frame = emitter.node_frame(
                    pb::eval_event::Event::PrunedNode(Box::new(stub)),
                    Some(handle),
                    "pruned derivation",
                    &drv_path,
                )?;
                emitter.build_handles.insert(drv_path, handle);
                emitter.pruned_node_count += 1;
                self.record_build_handle(handle);
                return Ok(Some(frame));
            }
            pending = cache.pending_drvs.remove(&drv_path);
        }
        if let Some(message) = emitter.failed_builds.get(&drv_path) {
            return Err(Error::Protocol(message.clone()));
        }

        let (drv, hash_derivation_modulo) = match pending {
            Some(pending) => {
                // Drop `DrvInfo`'s retained payload so single-owner
                // `Arc::try_unwrap` moves fields without cloning. If this
                // target fails before emitting it, `give_back` returns it.
                state.evict_drv_payload(&drv_path);
                (pending.drv, pending.hash_derivation_modulo)
            }
            None => {
                let drv = state.take_derivation_arc(&drv_path)?;
                let hdm = state.uniform_modulo_digest(&drv_path, &drv);
                (drv, hdm)
            }
        };
        let src_len = drv.input_srcs.len();
        let dep_len = drv.input_drvs.len();
        self.active_builds.insert(drv_path.clone());
        self.build_stack.push(BuildFrame {
            drv_path,
            drv,
            hash_derivation_modulo,
            last_src: None,
            last_dep: None,
            source_handles: Vec::with_capacity(src_len),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::Evaluator;

    /// An attribute path far larger than a message keeps the components
    /// that fit, and says how many it left out.
    #[test]
    fn a_long_error_path_is_cut_to_fit() {
        let max = 4 * 1024 * 1024;
        let mut attr_path: Vec<String> = (0..8192)
            .map(|i| format!("{i:04}{}", "x".repeat(1020)))
            .collect();
        let mut message = "boom".to_string();
        fit_error(&mut attr_path, &mut message, false, max);
        let frame = pb::EvalEvent {
            seq: u64::MAX,
            event: Some(pb::eval_event::Event::TargetError(Box::new(
                pb::TargetError {
                    attr_path: attr_path.clone(),
                    message: message.clone(),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        };
        assert!(field_len(&frame) <= max, "{}", field_len(&frame));
        assert!(
            (4000..8192).contains(&attr_path.len()),
            "{}",
            attr_path.len()
        );
        assert!(attr_path[0].starts_with("0000"));
        let cut = 8192 - attr_path.len();
        assert!(
            message.ends_with(&format!(
                " [{cut} trailing attribute path components not sent]"
            )),
            "{message}"
        );
    }

    /// A target whose root cannot be read is over after its error: the next
    /// call ends it instead of trying the root again.
    #[test]
    fn a_target_is_over_after_its_error() {
        let ev = Evaluator::new();
        let state = LowerState::from_evaluator(&ev);
        let mut emitter = EvalEmitter::new();
        let drv_path =
            StorePath::from_base_name("00000000000000000000000000000000-proto-missing.drv")
                .unwrap();
        let mut stepper = emitter.start_target(EvalTarget {
            attr_path: vec!["missing".into()],
            drv_path,
            meta_json: None,
            outputs: Vec::new(),
        });
        assert!(
            stepper
                .next_frame(&mut emitter, &state, false, None)
                .is_err()
        );
        assert!(matches!(
            stepper.next_frame(&mut emitter, &state, false, None),
            Ok(None)
        ));
    }
}
