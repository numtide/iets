//! `nix.eval.v1` Protobuf types and lowering helpers for `--submit`.

pub use crate::rpc::nix::eval::v1 as proto;

pub(crate) use inner::{
    BATCH_TARGET_BYTES, ByteSlab, EVENT_OVERHEAD, FilterHint, Filters, HandleMaps,
    INLINE_MAX_BYTES, MAX_FRAME_BYTES, SourceWriter, encode_build_node, encode_error_bounded,
    encode_nar, encode_outputs, encode_source_node, encode_target, frame_size, modulo_bytes,
    offered_outputs, shared_bytes, store_path_digest, store_path_with_digest,
};

mod inner {
    use std::io::{self, Read};
    use std::mem;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use buffa::bytes::{Bytes, BytesMut};
    use buffa::{Message, MessageField};

    use super::proto;
    use super::proto::eval_event::Event;
    use super::proto::output::Kind as OutputKind;
    use super::proto::source_entry::Entry as SourceEntryKind;
    use super::proto::source_node::{ContentAddress, Delivery};
    use crate::error::{Error, Result};
    use crate::jobs::line::Job;
    use crate::store::drv::{Derivation, DerivationOutput, DrvHash, DrvHashKind, InputNode};
    use crate::store::hash::{Hash, HashAlgo, nix32_decode_fixed};
    use crate::store::nar::TreeSink;
    use crate::store::path::{IngestionMethod, StorePath};
    use crate::store::source::{Accepted, SourceKind, SourceOrigin};
    use crate::syntax::symbol::FxHashMap;
    use crate::sys::path_to_internal;

    /// ConnectRPC's default uncompressed message limit (4 MiB).
    pub(crate) const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
    /// Target uncompressed size for `EventBatch` and `SourceData` frames.
    pub(crate) const BATCH_TARGET_BYTES: usize = 256 * 1024;
    /// Maximum `Src::Mem` length carried directly in `SourceNode.inline_content`.
    pub(crate) const INLINE_MAX_BYTES: usize = 64 * 1024;
    /// Upper bound on `SubmitRequest` + `EventBatch` + `EvalEvent` tag/length overhead.
    pub(crate) const EVENT_OVERHEAD: usize = 32;
    const ENTRY_OVERHEAD: usize = 16;
    const MIN_TAIL_CHUNK: usize = 1024;
    const SLAB_BYTES: usize = 64 * 1024;
    const SLAB_MAX_ITEM: usize = 16 * 1024;
    const TRUNCATED_SUFFIX: &str = "... [truncated]";

    /// Bump-allocates small `Bytes` values (digests, relative paths, symlink
    /// targets, small file contents) out of 64 KiB `BytesMut` slabs to avoid
    /// one heap allocation per item.
    #[derive(Default)]
    pub(crate) struct ByteSlab(BytesMut);

    impl ByteSlab {
        fn ensure(&mut self, len: usize) {
            if self.0.capacity() < len {
                self.0 = BytesMut::with_capacity(SLAB_BYTES);
            }
        }

        pub(crate) fn copy(&mut self, data: &[u8]) -> Bytes {
            if data.is_empty() {
                return Bytes::new();
            }
            if data.len() > SLAB_MAX_ITEM {
                return Bytes::copy_from_slice(data);
            }
            self.ensure(data.len());
            self.0.extend_from_slice(data);
            self.0.split().freeze()
        }

        /// Reads exactly `len` bytes into the slab (for small chunks) or a
        /// dedicated buffer (for large chunks) with no intermediate copy.
        fn read_exact(&mut self, src: &mut dyn Read, len: usize) -> io::Result<Bytes> {
            let map_eof = |e: io::Error| {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    io::Error::other("file ended early while reading contents")
                } else {
                    e
                }
            };
            if len > SLAB_MAX_ITEM {
                let mut buf = vec![0u8; len];
                src.read_exact(&mut buf).map_err(map_eof)?;
                return Ok(Bytes::from(buf));
            }
            self.ensure(len);
            self.0.resize(len, 0);
            if let Err(e) = src.read_exact(&mut self.0[..len]) {
                self.0.clear();
                return Err(map_eof(e));
            }
            Ok(self.0.split().freeze())
        }
    }

    /// Zero-copy `Bytes::from_owner` adapter for in-memory `Src::Mem` buffers.
    struct SharedBytes(Arc<Vec<u8>>);

    impl AsRef<[u8]> for SharedBytes {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }

    pub(crate) fn shared_bytes(buf: Arc<Vec<u8>>) -> Bytes {
        Bytes::from_owner(SharedBytes(buf))
    }

    /// Encoded size of `msg` plus outer framing headroom. Returns `usize::MAX`
    /// if encoding would exceed protobuf's 2 GiB limit instead of panicking.
    pub(crate) fn frame_size<M: Message>(msg: &M, overhead: usize) -> usize {
        msg.try_encoded_len()
            .ok()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(usize::MAX)
            .saturating_add(overhead)
    }

    pub(crate) fn store_path_digest(path: &StorePath) -> Result<[u8; 20]> {
        nix32_decode_fixed::<20>(path.hash_part())
            .map_err(|e| Error::Store(format!("invalid store path digest in '{path}': {e}")))
    }

    pub(crate) fn store_path_with_digest(path: &StorePath, digest: Bytes) -> proto::StorePath {
        proto::StorePath {
            digest: Some(digest),
            name: Some(path.name().to_string()),
        }
    }

    fn encode_store_path(path: &StorePath, slab: &mut ByteSlab) -> Result<proto::StorePath> {
        let digest = store_path_digest(path)?;
        Ok(store_path_with_digest(path, slab.copy(&digest)))
    }

    fn encode_hash_algo(algo: HashAlgo) -> proto::HashAlgorithm {
        match algo {
            HashAlgo::Md5 => proto::HashAlgorithm::HASH_ALGORITHM_MD5,
            HashAlgo::Sha1 => proto::HashAlgorithm::HASH_ALGORITHM_SHA1,
            HashAlgo::Sha256 => proto::HashAlgorithm::HASH_ALGORITHM_SHA256,
            HashAlgo::Sha512 => proto::HashAlgorithm::HASH_ALGORITHM_SHA512,
            HashAlgo::Blake3 => proto::HashAlgorithm::HASH_ALGORITHM_BLAKE3,
        }
    }

    fn encode_method(method: IngestionMethod) -> proto::ContentAddressMethod {
        match method {
            IngestionMethod::Flat => proto::ContentAddressMethod::CONTENT_ADDRESS_METHOD_FLAT,
            IngestionMethod::Recursive => {
                proto::ContentAddressMethod::CONTENT_ADDRESS_METHOD_NIX_ARCHIVE
            }
            IngestionMethod::Text => proto::ContentAddressMethod::CONTENT_ADDRESS_METHOD_TEXT,
        }
    }

    fn encode_digest(hash: &Hash, slab: &mut ByteSlab) -> proto::Digest {
        proto::Digest {
            algorithm: Some(encode_hash_algo(hash.algo).into()),
            value: Some(slab.copy(hash.bytes())),
        }
    }

    pub(crate) fn encode_nar(
        nar: Option<&(Hash, u64)>,
        slab: &mut ByteSlab,
    ) -> Option<proto::NarMetadata> {
        nar.filter(|(hash, _)| hash.algo == HashAlgo::Sha256)
            .map(|(hash, size_bytes)| proto::NarMetadata {
                sha256: Some(slab.copy(hash.bytes())),
                size_bytes: Some(*size_bytes),
            })
    }

    pub(crate) fn modulo_bytes(hash: &DrvHash, slab: &mut ByteSlab) -> Option<Bytes> {
        hash.hashes
            .values()
            .next()
            .filter(|_| hash.kind == DrvHashKind::Regular && hash.hex.is_some())
            .map(|h| slab.copy(h.bytes()))
    }

    /// Encodes all declared outputs of `drv` once so both `OfferedNode` and
    /// `BuildNode`/`PrunedNode` share the same decoded `Bytes` digests.
    pub(crate) fn encode_outputs(
        drv: &Derivation,
        slab: &mut ByteSlab,
    ) -> Result<Vec<proto::Output>> {
        let mut outputs = Vec::with_capacity(drv.outputs.len());
        for (name, output) in &drv.outputs {
            let kind = match output {
                DerivationOutput::InputAddressed(path) => {
                    OutputKind::InputAddressed(proto::InputAddressedOutput {
                        store_path: MessageField::some(encode_store_path(path, slab)?),
                    })
                }
                DerivationOutput::Fixed { method, hash } => {
                    let path = output.path(&drv.name, name)?.ok_or_else(|| {
                        Error::Store(format!("fixed output '{name}' has no store path"))
                    })?;
                    OutputKind::Fixed(proto::FixedOutput {
                        store_path: MessageField::some(encode_store_path(&path, slab)?),
                        method: Some(encode_method(*method).into()),
                        digest: MessageField::some(encode_digest(hash, slab)),
                    })
                }
                DerivationOutput::CaFloating { method, algo } => {
                    OutputKind::FloatingCa(proto::FloatingContentAddressedOutput {
                        method: Some(encode_method(*method).into()),
                        hash_algorithm: Some(encode_hash_algo(*algo).into()),
                    })
                }
                DerivationOutput::Deferred => {
                    OutputKind::Deferred(proto::DeferredOutput::default())
                }
            };
            outputs.push(proto::Output {
                name: Some(name.clone()),
                kind: Some(kind),
            });
        }
        Ok(outputs)
    }

    /// Projects pre-encoded `outputs` to `OfferedOutput`s when every output has
    /// a statically known store path; otherwise returns an empty `Vec`.
    pub(crate) fn offered_outputs(outputs: &[proto::Output]) -> Vec<proto::OfferedOutput> {
        let all_static = outputs.iter().all(|o| {
            matches!(
                o.kind,
                Some(OutputKind::InputAddressed(_) | OutputKind::Fixed(_))
            )
        });
        if !all_static {
            return Vec::new();
        }
        outputs
            .iter()
            .map(|o| {
                let sp = match &o.kind {
                    Some(OutputKind::InputAddressed(ia)) => &ia.store_path,
                    Some(OutputKind::Fixed(f)) => &f.store_path,
                    _ => unreachable!("checked all_static above"),
                };
                proto::OfferedOutput {
                    name: o.name.clone(),
                    digest: sp.digest.clone(),
                }
            })
            .collect()
    }

    pub(crate) fn encode_source_node(
        handle: u32,
        store_path: proto::StorePath,
        nar: Option<proto::NarMetadata>,
        origin: Option<&SourceOrigin>,
        sources: &FxHashMap<StorePath, u32>,
        delivery: Option<Delivery>,
        slab: &mut ByteSlab,
    ) -> proto::SourceNode {
        let delivered = delivery.is_some();
        let content_address = origin.map(|o| match &o.kind {
            SourceKind::Source => ContentAddress::NixArchive(proto::NixArchiveAddress::default()),
            SourceKind::Text { references } => ContentAddress::Text(proto::TextAddress {
                reference_handles: if delivered {
                    references.iter().map(|r| sources[r]).collect()
                } else {
                    Vec::new()
                },
            }),
            SourceKind::Flat { hash } => ContentAddress::Flat(encode_digest(hash, slab)),
        });
        proto::SourceNode {
            handle: Some(handle),
            store_path: MessageField::some(store_path),
            nar: nar.into(),
            content_address,
            delivery,
        }
    }

    pub(crate) struct HandleMaps<'a> {
        pub(crate) sources: &'a FxHashMap<StorePath, u32>,
        pub(crate) builds: &'a FxHashMap<StorePath, u32>,
    }

    pub(crate) fn encode_build_node(
        handle: u32,
        drv_path: proto::StorePath,
        drv: &Derivation,
        outputs: Vec<proto::Output>,
        modulo: Option<Bytes>,
        handles: HandleMaps<'_>,
        slab: &mut ByteSlab,
    ) -> proto::BuildNode {
        let HandleMaps { sources, builds } = handles;
        let sched = drv.scheduling_options();
        let input_builds = drv
            .input_drvs
            .iter()
            .map(|(p, used)| proto::InputBuild {
                handle: Some(builds[p]),
                selection: MessageField::some(selection(used)),
            })
            .collect();
        let options = proto::DerivationOptions {
            required_system_features: sched.required_system_features.into_iter().collect(),
            allow_substitutes: Some(sched.allow_substitutes),
            prefer_local_build: Some(sched.prefer_local_build),
        };
        proto::BuildNode {
            handle: Some(handle),
            drv_path: MessageField::some(drv_path),
            hash_derivation_modulo: modulo,
            outputs,
            input_source_handles: drv.input_srcs.iter().map(|p| sources[p]).collect(),
            input_builds,
            system: Some(drv.platform.clone()),
            builder: Some(slab.copy(drv.builder.as_bytes())),
            args: drv.args.iter().map(|a| slab.copy(a)).collect(),
            env: drv
                .env
                .iter()
                .map(|(name, value)| proto::EnvVar {
                    name: Some(slab.copy(name.as_bytes())),
                    value: Some(slab.copy(value)),
                })
                .collect(),
            structured_attrs_json: drv
                .structured_attrs
                .as_deref()
                .map(|s| slab.copy(s.as_bytes())),
            options: MessageField::some(options),
        }
    }

    /// Takes `meta` and `pos` out of `job.extra` in place so callers keeping
    /// `job` for collector accounting do not clone potentially large `meta` JSON.
    pub(crate) fn encode_target(
        job: &mut Job,
        attr_path: Vec<String>,
        handle: u32,
    ) -> proto::TargetBinding {
        let mut extra = |key| String::from_utf8(job.extra.remove(key)?).ok();
        let meta_json = extra("meta");
        let position = extra("pos").and_then(|p| position(&p));
        proto::TargetBinding {
            attr_path,
            handle: Some(handle),
            meta_json,
            position: position.into(),
        }
    }

    /// Builds a `TargetError` event guaranteed to fit within `MAX_FRAME_BYTES`,
    /// returning the event and its precomputed frame size without cloning on
    /// the common in-bounds path.
    pub(crate) fn encode_error_bounded(
        attr_path: Vec<String>,
        message: String,
        fatal: bool,
    ) -> (proto::EvalEvent, usize) {
        let mut ev = proto::EvalEvent {
            event: Some(Event::Error(Box::new(proto::TargetError {
                attr_path,
                message: Some(message),
                fatal: Some(fatal),
            }))),
        };
        let size = frame_size(&ev, EVENT_OVERHEAD);
        if size <= MAX_FRAME_BYTES {
            return (ev, size);
        }
        // for the message and for the path, less room for the framing of both
        let budget = MAX_FRAME_BYTES / 2 - 64;
        if let Some(Event::Error(err)) = &mut ev.event
            && let Some(msg) = &mut err.message
        {
            truncate_utf8(msg, budget);
        }
        let size = frame_size(&ev, EVENT_OVERHEAD);
        if size <= MAX_FRAME_BYTES {
            return (ev, size);
        }
        if let Some(Event::Error(err)) = &mut ev.event {
            let mut used = 0usize;
            let mut kept = 0usize;
            for seg in &mut err.attr_path {
                if used >= budget {
                    break;
                }
                let rem = budget - used;
                if seg.len() > rem {
                    truncate_utf8(seg, rem);
                }
                used = used.saturating_add(seg.len()).saturating_add(8);
                kept += 1;
            }
            err.attr_path.truncate(kept);
        }
        let size = frame_size(&ev, EVENT_OVERHEAD);
        (ev, size)
    }

    fn truncate_utf8(s: &mut String, max_bytes: usize) {
        if s.len() <= max_bytes {
            return;
        }
        let keep = max_bytes.saturating_sub(TRUNCATED_SUFFIX.len());
        s.truncate(s.floor_char_boundary(keep));
        if s.len() + TRUNCATED_SUFFIX.len() <= max_bytes {
            s.push_str(TRUNCATED_SUFFIX);
        }
    }

    /// Splits the `file:line:column` of a job line.
    fn position(json: &str) -> Option<proto::SourcePosition> {
        let pos: String = serde_json::from_str(json).ok()?;
        let mut parts = pos.rsplitn(3, ':');
        let column = parts.next()?.parse().ok()?;
        let line = parts.next()?.parse().ok()?;
        let file = parts.next()?.to_string();
        Some(proto::SourcePosition {
            file: Some(file),
            line: Some(line),
            column: Some(column),
        })
    }

    fn selection(used: &InputNode) -> proto::OutputSelection {
        proto::OutputSelection {
            outputs: used.outputs.iter().cloned().collect(),
            dynamic: used
                .children
                .iter()
                .map(|(output, node)| proto::DynamicOutputSelection {
                    output: Some(output.clone()),
                    selection: MessageField::some(selection(node)),
                })
                .collect(),
        }
    }

    pub(crate) enum FilterHint {
        Unfiltered,
        Filtered(proto::PathFilter),
        TooLarge,
    }

    /// Sorted copies of the path filters, keyed by the address of the original set.
    /// Sources in a git repository share one set of tracked files, so scanning it
    /// once per source would be slow.
    #[derive(Default)]
    pub(crate) struct Filters(FxHashMap<usize, (Accepted, Vec<PathBuf>)>);

    impl Filters {
        pub(crate) fn below(&mut self, accepted: &Accepted, dir: &Path) -> FilterHint {
            let Some(set) = accepted.as_ref() else {
                return FilterHint::Unfiltered;
            };
            // The clone keeps the set alive, so its address is not reused.
            let (_, sorted) = self.0.entry(Arc::as_ptr(set).addr()).or_insert_with(|| {
                let mut paths: Vec<PathBuf> = set.iter().cloned().collect();
                paths.sort_unstable();
                (accepted.clone(), paths)
            });
            let start = sorted.partition_point(|p| p.as_path() < dir);
            let mut paths = Vec::new();
            let mut total = 0usize;
            for rel in sorted[start..]
                .iter()
                .map_while(|p| p.strip_prefix(dir).ok())
                .filter(|rel| !rel.as_os_str().is_empty())
            {
                let raw = path_to_internal(rel);
                total = total.saturating_add(raw.len()).saturating_add(2);
                if total > MAX_FRAME_BYTES {
                    return FilterHint::TooLarge;
                }
                paths.push(Bytes::from(raw));
            }
            // PathBuf orders component-wise ("a/b" < "a-b"); sort by raw bytes
            // to match the wire contract.
            paths.sort_unstable();
            FilterHint::Filtered(proto::PathFilter { paths })
        }
    }

    /// Streams a `TreeSink` walk as batched `SourceData` frames of roughly
    /// `BATCH_TARGET_BYTES`. Separates transport errors from source read errors
    /// so the caller sends `SourceAbort` only when the RPC stream is still healthy.
    pub(crate) struct SourceWriter<'a, F> {
        handle: u32,
        rel: Vec<u8>,
        marks: Vec<usize>,
        entries: Vec<proto::SourceEntry>,
        buffered: usize,
        slab: &'a mut ByteSlab,
        send: F,
        pub(crate) transport_err: Option<Error>,
    }

    impl<'a, F: FnMut(proto::SourceData) -> Result<()>> SourceWriter<'a, F> {
        pub(crate) fn new(handle: u32, slab: &'a mut ByteSlab, send: F) -> Self {
            Self {
                handle,
                rel: Vec::new(),
                marks: Vec::new(),
                entries: Vec::new(),
                buffered: 0,
                slab,
                send,
                transport_err: None,
            }
        }

        fn cur_path(&mut self) -> Option<Bytes> {
            (!self.rel.is_empty()).then(|| self.slab.copy(&self.rel))
        }

        /// Picks a chunk size that fills the remaining budget of the current
        /// frame, avoiding an orphan `FileEntry`-only frame before large files.
        fn next_chunk_len(&mut self, left: u64) -> io::Result<usize> {
            let mut room = BATCH_TARGET_BYTES
                .saturating_sub(self.buffered)
                .saturating_sub(ENTRY_OVERHEAD);
            if !self.entries.is_empty() && room < MIN_TAIL_CHUNK && left > room as u64 {
                self.flush_io()?;
                room = BATCH_TARGET_BYTES - ENTRY_OVERHEAD;
            }
            Ok(usize::try_from(left).unwrap_or(room).min(room.max(1)))
        }

        fn push(&mut self, kind: SourceEntryKind, approx_bytes: usize) -> io::Result<()> {
            let cost = approx_bytes.saturating_add(ENTRY_OVERHEAD);
            if cost > MAX_FRAME_BYTES - 64 {
                return Err(io::Error::other(
                    "source entry exceeds the 4 MiB frame limit",
                ));
            }
            if !self.entries.is_empty() && self.buffered.saturating_add(cost) > BATCH_TARGET_BYTES {
                self.flush_io()?;
            }
            self.entries.push(proto::SourceEntry { entry: Some(kind) });
            self.buffered = self.buffered.saturating_add(cost);
            if self.buffered >= BATCH_TARGET_BYTES {
                self.flush_io()?;
            }
            Ok(())
        }

        /// Streams an in-memory regular file by slicing `data` without copying.
        pub(crate) fn write_bytes(&mut self, data: Bytes) -> io::Result<()> {
            let len = u64::try_from(data.len())
                .map_err(|_| io::Error::other("in-memory source exceeds u64 length"))?;
            self.push(
                SourceEntryKind::File(proto::FileEntry {
                    path: None,
                    executable: Some(false),
                    size_bytes: Some(len),
                }),
                12,
            )?;
            let mut off = 0usize;
            while off < data.len() {
                let left = u64::try_from(data.len() - off).unwrap_or(u64::MAX);
                let want = self.next_chunk_len(left)?;
                let slice = data.slice(off..off + want);
                self.push(
                    SourceEntryKind::FileChunk(proto::FileChunk { data: Some(slice) }),
                    want,
                )?;
                off += want;
            }
            Ok(())
        }

        fn flush_io(&mut self) -> io::Result<()> {
            if self.entries.is_empty() {
                return Ok(());
            }
            let frame = proto::SourceData {
                handle: Some(self.handle),
                entries: mem::take(&mut self.entries),
            };
            self.buffered = 0;
            if let Err(e) = (self.send)(frame) {
                self.transport_err = Some(e);
                return Err(io::Error::other("submission stream closed"));
            }
            Ok(())
        }

        pub(crate) fn finish(mut self) -> Result<()> {
            self.entries.push(proto::SourceEntry {
                entry: Some(SourceEntryKind::End(proto::SourceEnd::default())),
            });
            (self.send)(proto::SourceData {
                handle: Some(self.handle),
                entries: self.entries,
            })
        }

        pub(crate) fn abort(mut self, mut message: String) -> Result<()> {
            // Drop any buffered partial entries before sending the abort marker.
            self.entries.clear();
            truncate_utf8(&mut message, BATCH_TARGET_BYTES);
            (self.send)(proto::SourceData {
                handle: Some(self.handle),
                entries: vec![proto::SourceEntry {
                    entry: Some(SourceEntryKind::Abort(proto::SourceAbort {
                        message: Some(message),
                    })),
                }],
            })
        }
    }

    impl<F: FnMut(proto::SourceData) -> Result<()>> TreeSink for SourceWriter<'_, F> {
        fn regular(&mut self, executable: bool, len: u64, src: &mut dyn Read) -> io::Result<()> {
            let path = self.cur_path();
            let path_len = path.as_ref().map_or(0, Bytes::len);
            self.push(
                SourceEntryKind::File(proto::FileEntry {
                    path,
                    executable: Some(executable),
                    size_bytes: Some(len),
                }),
                path_len + 12,
            )?;
            let mut left = len;
            while left > 0 {
                let want = self.next_chunk_len(left)?;
                let data = self.slab.read_exact(src, want)?;
                self.push(
                    SourceEntryKind::FileChunk(proto::FileChunk { data: Some(data) }),
                    want,
                )?;
                left -= u64::try_from(want).unwrap_or(left);
            }
            Ok(())
        }

        fn symlink(&mut self, target: &[u8]) -> io::Result<()> {
            let path = self.cur_path();
            let cost = path.as_ref().map_or(0, Bytes::len) + target.len();
            let target = self.slab.copy(target);
            self.push(
                SourceEntryKind::Symlink(proto::SymlinkEntry {
                    path,
                    target: Some(target),
                }),
                cost,
            )
        }

        fn dir(&mut self) -> io::Result<()> {
            let path = self.cur_path();
            let cost = path.as_ref().map_or(0, Bytes::len);
            self.push(
                SourceEntryKind::Directory(proto::DirectoryEntry { path }),
                cost,
            )
        }

        fn entry(&mut self, name: &[u8]) -> io::Result<()> {
            self.marks.push(self.rel.len());
            if !self.rel.is_empty() {
                self.rel.push(b'/');
            }
            self.rel.extend_from_slice(name);
            Ok(())
        }

        fn end_entry(&mut self) -> io::Result<()> {
            if let Some(mark) = self.marks.pop() {
                self.rel.truncate(mark);
            }
            Ok(())
        }

        fn end_dir(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
