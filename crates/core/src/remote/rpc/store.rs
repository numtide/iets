//! Typed client for `nix.store.v1.StoreService`.

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf, absolute};
use std::sync::Arc;

use buffa::MessageField;
use buffa::bytes::Bytes;
use connectrpc::client::SharedHttp2Connection;
use connectrpc::{ConnectError, StreamMessage};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;

use super::restore::{Restorer, copy_local, write_inline};
use super::store_proto::__buffa::view::oneof::ensure_objects_response::Message as EnsureMsgView;
use super::store_proto::__buffa::view::oneof::ensure_result::Outcome as EnsureOutcomeView;
use super::store_proto::__buffa::view::oneof::get_objects_response::Message as GetMsgView;
use super::store_proto::__buffa::view::oneof::object_header::Delivery as DeliveryView;
use super::store_proto::object_header::Delivery;
use super::store_proto::put_objects_request::Message as PutMsg;
use super::store_proto::{
    self as sp, AddRootRequest, BatchGetObjectInfoRequest, ContentAddress, EnsureObjectsRequest,
    GetClosureRequest, GetObjectsRequest, GetStoreInfoRequest, ObjectHeader, ObjectInfo,
    ObjectInfoView, PutObjectsRequest, Signature, StoreServiceClient,
};
use super::transport::Endpoint;
use super::{
    MAX_CONCURRENT_RPCS, REPLY_TIMEOUT, SEND_QUEUE_CAPACITY, block_timeout, frame_limit,
    rpc_err as fmt_rpc_err, timeout_err as fmt_timeout_err,
};
use crate::error::{Error, Result};
use crate::fetch::http::Compression;
use crate::jobs::lower::{
    ByteSlab, EVENT_OVERHEAD, FilterHint, Filters, INLINE_MAX_BYTES, MAX_FRAME_BYTES, SourceWriter,
    decode_store_path, encode_digest, encode_method, encode_nar, encode_store_path, frame_size,
    shared_bytes, store_path_digest,
};
use crate::remote::plan::Object;
use crate::store::hash::{
    Hash, HashAlgo, Hasher, base64_decode, base64_encode, hash_bytes, nix32_encode_into,
    nix32_encoded_len,
};
use crate::store::nar::{self, TreeSink};
use crate::store::path::{IngestionMethod, StorePath, store_dir};
use crate::store::source::{SourceKind, Src, SrcPath};
use crate::syntax::symbol::{FxHashMap, FxHashSet};
use crate::sys::{path_from_internal, path_to_internal, tmp};

const MAX_VALID_BATCH: usize = 4096;
const MAX_META_BATCH: usize = 512;

/// Capabilities reported by `StoreService.GetStoreInfo`.
#[derive(Clone, Debug)]
pub(crate) struct StoreCaps {
    pub(crate) writable: bool,
    pub(crate) accepts_local_paths: bool,
    pub(crate) accepts_local_path_filter: bool,
    pub(crate) serves_local_paths: bool,
    pub(crate) supports_ensure: bool,
    pub(crate) accepts_unsigned: Option<bool>,
    pub(crate) supports_roots: bool,
    pub(crate) max_frame_bytes: usize,
    pub(crate) max_batch_digests: Option<usize>,
}

/// Decoded store object metadata returned by `StoreService`.
#[derive(Clone, Debug)]
pub(crate) struct StoredInfo {
    pub(crate) path: StorePath,
    pub(crate) nar: Option<(Hash, u64)>,
    pub(crate) references: BTreeSet<StorePath>,
    pub(crate) deriver: Option<StorePath>,
    pub(crate) signatures: Vec<String>,
    pub(crate) ca: String,
}

/// How [`StoreClient::get_objects`] handles a `local_hint` on Unix sockets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchMode {
    /// Always materialize a copy at `dir/<base_name>`.
    Materialize,
    /// Return the server's `local_hint` path directly without copying.
    PreferLocalRef,
}

/// One object fetched by [`StoreClient::get_objects`].
pub(crate) struct FetchedObject {
    pub(crate) info: StoredInfo,
    pub(crate) location: PathBuf,
}

/// Typed `StoreService` client over a shared HTTP/2 connection.
pub(crate) struct StoreClient {
    client: StoreServiceClient<SharedHttp2Connection>,
    url: String,
    is_unix: bool,
    caps: StoreCaps,
    slab: ByteSlab,
    filters: Filters,
}

impl StoreClient {
    pub(crate) async fn connect(
        endpoint: &Endpoint,
        transport: SharedHttp2Connection,
    ) -> Result<Self> {
        let url = format!("connect+{}", endpoint.display());
        let client = StoreServiceClient::new(transport, endpoint.client_config(MAX_FRAME_BYTES));
        let resp = timeout(
            REPLY_TIMEOUT,
            client.get_store_info(GetStoreInfoRequest::default()),
        )
        .await
        .map_err(|_| timeout_err(&url, "GetStoreInfo"))?
        .map_err(|e| rpc_err(&url, "GetStoreInfo", &e))?;
        let v = resp.view();
        let remote_dir = v.store_dir.unwrap_or_default();
        if remote_dir != store_dir() {
            return Err(Error::Usage(format!(
                "store '{url}' uses store directory '{remote_dir}', expected '{}'",
                store_dir()
            )));
        }
        let caps = StoreCaps {
            writable: v.writable.unwrap_or(false),
            accepts_local_paths: v.accepts_local_paths.unwrap_or(false),
            accepts_local_path_filter: v.accepts_local_path_filter.unwrap_or(false),
            serves_local_paths: v.serves_local_paths.unwrap_or(false),
            supports_ensure: v.supports_ensure.unwrap_or(false),
            accepts_unsigned: v.accepts_unsigned,
            supports_roots: v.supports_roots.unwrap_or(false),
            max_frame_bytes: frame_limit("store", &url, v.max_frame_bytes)?,
            max_batch_digests: v.max_batch_digests.filter(|&n| n > 0).map(|n| n as usize),
        };
        Ok(Self {
            client,
            url,
            is_unix: endpoint.is_unix(),
            caps,
            slab: ByteSlab::default(),
            filters: Filters::default(),
        })
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn caps(&self) -> &StoreCaps {
        &self.caps
    }

    pub(crate) fn is_unix(&self) -> bool {
        self.is_unix
    }

    /// Returns the base names of the subset of `paths` present in the store.
    pub(crate) fn query_valid(
        &mut self,
        rt: &Runtime,
        paths: &[&StorePath],
    ) -> Result<HashSet<String>> {
        let mut valid = HashSet::new();
        self.batch_query(rt, paths, MAX_VALID_BATCH, false, &mut |obj| {
            let sp = decode_info_path(obj)?;
            valid.insert(sp.base_name().to_string());
            Ok(())
        })?;
        Ok(valid)
    }

    /// Queries full metadata for `paths` (without transitive references).
    pub(crate) fn query_info(
        &mut self,
        rt: &Runtime,
        paths: &[StorePath],
    ) -> Result<Vec<StoredInfo>> {
        let refs: Vec<&StorePath> = paths.iter().collect();
        let mut out = Vec::new();
        let mut seen = FxHashSet::default();
        self.batch_query(rt, &refs, MAX_META_BATCH, true, &mut |obj| {
            let info = decode_object_info(obj)?;
            if seen.insert(info.path.clone()) {
                out.push(info);
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Streams full metadata for the transitive reference closure of `paths`,
    /// deduplicated with references before referrers.
    pub(crate) fn query_closure(
        &mut self,
        rt: &Runtime,
        paths: &[StorePath],
    ) -> Result<Vec<StoredInfo>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut seen = FxHashSet::default();
        let chunk_size = self
            .caps
            .max_batch_digests
            .map_or(MAX_VALID_BATCH, |n| n.min(MAX_VALID_BATCH));
        for chunk in paths.chunks(chunk_size) {
            let mut digests = Vec::with_capacity(chunk.len());
            for p in chunk {
                let d = store_path_digest(p)?;
                digests.push(self.slab.copy(&d));
            }
            let mut stream = block_timeout(
                rt,
                "store",
                &self.url,
                "GetClosure",
                self.client.get_closure(GetClosureRequest {
                    digests,
                    include_metadata: Some(true),
                }),
            )?
            .map_err(|e| rpc_err(&self.url, "GetClosure", &e))?;
            while let Some(msg) = block_timeout(
                rt,
                "store",
                &self.url,
                "GetClosure",
                stream.message::<sp::GetClosureResponse>(),
            )?
            .map_err(|e| rpc_err(&self.url, "GetClosure", &e))?
            {
                for obj in &msg.view().objects {
                    let info = decode_object_info(obj)?;
                    if seen.insert(info.path.clone()) {
                        out.push(info);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Registers an existing same-host symlink `link` as an indirect GC root
    /// for `path`.
    pub(crate) fn add_root(&mut self, rt: &Runtime, path: &StorePath, link: &Path) -> Result<()> {
        let full;
        let abs = if link.is_relative() {
            full = absolute(link)
                .map_err(|e| Error::io(format!("resolving root '{}'", link.display()), e))?;
            full.as_path()
        } else {
            link
        };
        let req = AddRootRequest {
            store_path: MessageField::some(encode_store_path(path, &mut self.slab)?),
            link_path: Some(self.slab.copy(&path_to_internal(abs))),
        };
        block_timeout(rt, "store", &self.url, "AddRoot", self.client.add_root(req))?
            .map_err(|e| rpc_err(&self.url, "AddRoot", &e))?;
        Ok(())
    }

    /// Runs chunked `BatchGetObjectInfo` calls, overlapping up to
    /// [`MAX_CONCURRENT_RPCS`] chunks when a query spans multiple batches.
    fn batch_query(
        &mut self,
        rt: &Runtime,
        paths: &[&StorePath],
        chunk_size: usize,
        include_metadata: bool,
        on_obj: &mut dyn FnMut(&ObjectInfoView<'_>) -> Result<()>,
    ) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let chunk_size = self
            .caps
            .max_batch_digests
            .map_or(chunk_size, |n| n.min(chunk_size));
        let mut reqs = Vec::with_capacity(paths.len().div_ceil(chunk_size));
        for chunk in paths.chunks(chunk_size) {
            let mut digests = Vec::with_capacity(chunk.len());
            for p in chunk {
                let d = store_path_digest(p)?;
                digests.push(self.slab.copy(&d));
            }
            reqs.push(BatchGetObjectInfoRequest {
                digests,
                include_metadata: Some(include_metadata),
                local_only: Some(true),
            });
        }
        if reqs.len() == 1 {
            let req = reqs.pop().expect("len == 1");
            let resp = block_timeout(
                rt,
                "store",
                &self.url,
                "BatchGetObjectInfo",
                self.client.batch_get_object_info(req),
            )?
            .map_err(|e| rpc_err(&self.url, "BatchGetObjectInfo", &e))?;
            let view = resp.view();
            check_object_errors(&self.url, &view.errors)?;
            for obj in &view.objects {
                on_obj(obj)?;
            }
            return Ok(());
        }
        let url = &self.url;
        let client = &self.client;
        rt.block_on(async {
            let mut set = JoinSet::new();
            let mut iter = reqs.into_iter();
            loop {
                while set.len() < MAX_CONCURRENT_RPCS
                    && let Some(req) = iter.next()
                {
                    let c = client.clone();
                    set.spawn(
                        async move { timeout(REPLY_TIMEOUT, c.batch_get_object_info(req)).await },
                    );
                }
                let Some(joined) = set.join_next().await else {
                    break;
                };
                let resp = joined
                    .map_err(|e| Error::Protocol(format!("BatchGetObjectInfo task failed: {e}")))?
                    .map_err(|_| timeout_err(url, "BatchGetObjectInfo"))?
                    .map_err(|e| rpc_err(url, "BatchGetObjectInfo", &e))?;
                let view = resp.view();
                check_object_errors(url, &view.errors)?;
                for obj in &view.objects {
                    on_obj(obj)?;
                }
            }
            Ok(())
        })
    }

    /// Asks the store to fetch `paths` from its upstream stores.
    pub(crate) fn ensure_objects(&mut self, rt: &Runtime, paths: &[StorePath]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        if !self.caps.supports_ensure {
            return Err(Error::Store(format!(
                "store '{}' cannot fetch '{}' (supports_ensure is false)",
                self.url, paths[0]
            )));
        }
        for batch in paths.chunks(MAX_VALID_BATCH) {
            self.ensure_batch(rt, batch)?;
        }
        Ok(())
    }

    fn ensure_batch(&mut self, rt: &Runtime, paths: &[StorePath]) -> Result<()> {
        let mut pending: FxHashMap<[u8; 20], &StorePath> = FxHashMap::default();
        pending.reserve(paths.len());
        let mut store_paths = Vec::with_capacity(paths.len());
        for p in paths {
            let d = store_path_digest(p)?;
            pending.insert(d, p);
            store_paths.push(encode_store_path(p, &mut self.slab)?);
        }
        let mut stream = block_timeout(
            rt,
            "store",
            &self.url,
            "EnsureObjects",
            self.client
                .ensure_objects(EnsureObjectsRequest { store_paths }),
        )?
        .map_err(|e| rpc_err(&self.url, "EnsureObjects", &e))?;

        while let Some(msg) = block_timeout(
            rt,
            "store",
            &self.url,
            "EnsureObjects",
            stream.message::<sp::EnsureObjectsResponse>(),
        )?
        .map_err(|e| rpc_err(&self.url, "EnsureObjects", &e))?
        {
            let view = msg.view();
            match &view.message {
                Some(EnsureMsgView::Result(res)) => {
                    let digest = parse_digest20(res.digest)?;
                    let Some(path) = pending.remove(&digest) else {
                        return Err(Error::Protocol(format!(
                            "store '{}' returned EnsureResult for unrequested digest",
                            self.url
                        )));
                    };
                    match &res.outcome {
                        Some(EnsureOutcomeView::Ready(_)) => {}
                        Some(EnsureOutcomeView::Error(msg)) => {
                            return Err(Error::Store(format!(
                                "cannot substitute '{path}' on '{}': {msg}",
                                self.url
                            )));
                        }
                        None => {
                            return Err(Error::Protocol(format!(
                                "store '{}' returned EnsureResult without outcome for '{path}'",
                                self.url
                            )));
                        }
                    }
                }
                Some(EnsureMsgView::Progress(_) | EnsureMsgView::Heartbeat(_)) | None => {}
            }
        }
        if let Some((_, missing)) = pending.into_iter().next() {
            return Err(Error::Protocol(format!(
                "store '{}' ended EnsureObjects without a result for '{missing}'",
                self.url
            )));
        }
        Ok(())
    }

    /// Uploads non-derivation `objects` (`Source` and `Closure`) in order.
    /// Returns the number of logical payload bytes sent.
    pub(crate) fn put_objects(&mut self, rt: &Runtime, objects: &[&Object]) -> Result<u64> {
        if objects.is_empty() {
            return Ok(0);
        }
        if !self.caps.writable {
            return Err(Error::Usage(format!(
                "store '{}' is read-only and cannot accept uploads",
                self.url
            )));
        }
        let (tx, rx) = mpsc::channel::<PutObjectsRequest>(SEND_QUEUE_CAPACITY);
        let client = self.client.clone();
        let task = rt.spawn(async move { client.put_objects(ReceiverStream::new(rx)).await });

        let url = self.url.clone();
        let send = |msg: PutMsg| -> Result<()> {
            let req = PutObjectsRequest { message: Some(msg) };
            block_timeout(rt, "store", &url, "PutObjects", tx.send(req))?.map_err(|_| {
                Error::Protocol(format!("store '{url}' closed PutObjects stream early"))
            })
        };

        let allow_local = self.is_unix && self.caps.accepts_local_paths;
        let allow_local_filter = allow_local && self.caps.accepts_local_path_filter;
        let mut sent_count: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut next_handle: u32 = 1;

        let upload_res: Result<()> = (|| {
            for obj in objects {
                let handle = next_handle;
                next_handle = next_handle
                    .checked_add(1)
                    .ok_or_else(|| Error::Protocol("PutObjects handle overflow".into()))?;
                match obj {
                    Object::Source {
                        path,
                        at,
                        kind,
                        nar_hash,
                        nar_size,
                    } => {
                        let info = encode_source_info(
                            path,
                            at,
                            kind,
                            nar_hash,
                            *nar_size,
                            &mut self.slab,
                        )?;
                        let (delivery, mut needs_stream) =
                            pick_delivery(at, allow_local, allow_local_filter, &mut self.filters);
                        let is_hint = matches!(delivery, Delivery::LocalHint(_));
                        let mut header = ObjectHeader {
                            handle: Some(handle),
                            info: MessageField::some(info),
                            delivery: Some(delivery),
                        };
                        // the bound on a filter leaves out the rest of the header
                        if is_hint
                            && frame_size(&header, EVENT_OVERHEAD) > self.caps.max_frame_bytes
                        {
                            header.delivery =
                                Some(Delivery::Streamed(sp::StreamedContent::default()));
                            needs_stream = true;
                        }
                        send(PutMsg::Header(Box::new(header)))?;
                        if needs_stream {
                            stream_src(handle, at, &mut self.slab, &send)?;
                        }
                        total_bytes = total_bytes.saturating_add(*nar_size);
                        sent_count += 1;
                    }
                    Object::Closure { fetched, nar } => {
                        let i = &fetched.info;
                        let mut refs = i.references.clone();
                        if i.self_ref {
                            refs.insert(i.path.clone());
                        }
                        let mut proto_refs = Vec::with_capacity(refs.len());
                        for r in &refs {
                            proto_refs.push(encode_store_path(r, &mut self.slab)?);
                        }
                        let deriver = i
                            .deriver
                            .as_ref()
                            .map(|d| encode_store_path(d, &mut self.slab))
                            .transpose()?;
                        let nar_pair = (i.nar_hash, i.nar_size);
                        let ca = i.ca.as_deref().and_then(|s| parse_ca(s, &mut self.slab));
                        let info = ObjectInfo {
                            store_path: MessageField::some(encode_store_path(
                                &i.path,
                                &mut self.slab,
                            )?),
                            nar: encode_nar(Some(&nar_pair), &mut self.slab).into(),
                            references: proto_refs,
                            deriver: deriver.into(),
                            signatures: i
                                .sigs
                                .iter()
                                .map(|s| encode_signature(s, &mut self.slab))
                                .collect::<Result<Vec<_>>>()?,
                            content_address: ca.into(),
                        };
                        send(PutMsg::Header(Box::new(ObjectHeader {
                            handle: Some(handle),
                            info: MessageField::some(info),
                            delivery: Some(Delivery::Streamed(sp::StreamedContent::default())),
                        })))?;
                        let tmp_dir = tmp::private_tempdir("iets-rpc-put-")
                            .map_err(|e| Error::io("creating temp dir for fetched closure", e))?;
                        let unpacked = tmp_dir.path().join(i.path.base_name());
                        let method = Compression::nar_method(&i.compression)
                            .map_err(|e| Error::io(format!("reading '{}'", i.path), e))?;
                        let fh = File::open(&**nar)
                            .map_err(|e| Error::io(format!("opening '{}'", i.path), e))?;
                        let mut reader = method
                            .reader(Box::new(fh))
                            .map_err(|e| Error::io(format!("decompressing '{}'", i.path), e))?;
                        nar::restore_path(&mut reader, &unpacked)
                            .map_err(|e| Error::io(format!("unpacking '{}'", i.path), e))?;
                        let src = SrcPath::fs(unpacked, None);
                        stream_src(handle, &src, &mut self.slab, &send)?;
                        total_bytes = total_bytes.saturating_add(i.nar_size);
                        sent_count += 1;
                    }
                    Object::Drv { .. } => {}
                }
            }
            Ok(())
        })();

        drop(tx);
        let resp = block_timeout(rt, "store", &self.url, "PutObjects", task)?
            .map_err(|e| Error::Protocol(format!("PutObjects task failed: {e}")))?;
        if let Err(err) = upload_res {
            // Prefer the server's RPC error when it rejected the stream early.
            if let Err(rpc) = resp {
                return Err(rpc_err(&self.url, "PutObjects", &rpc));
            }
            return Err(err);
        }
        let resp = resp.map_err(|e| rpc_err(&self.url, "PutObjects", &e))?;
        let accepted = resp.view().accepted_count;
        if accepted != Some(sent_count) {
            return Err(Error::Protocol(format!(
                "store '{}' accepted {:?} objects, expected {sent_count}",
                self.url, accepted
            )));
        }
        Ok(total_bytes)
    }

    /// Fetches `paths` from the store, restoring streamed and inline objects
    /// into `dir/<base_name>`.
    pub(crate) fn get_objects(
        &mut self,
        rt: &Runtime,
        paths: &[StorePath],
        dir: &Path,
        mode: FetchMode,
    ) -> Result<FxHashMap<StorePath, FetchedObject>> {
        let mut out = FxHashMap::default();
        out.reserve(paths.len());
        for batch in paths.chunks(MAX_VALID_BATCH) {
            self.get_batch(rt, batch, dir, mode, &mut out)?;
        }
        Ok(out)
    }

    fn get_batch(
        &mut self,
        rt: &Runtime,
        paths: &[StorePath],
        dir: &Path,
        mode: FetchMode,
        out: &mut FxHashMap<StorePath, FetchedObject>,
    ) -> Result<()> {
        let allow_local = self.is_unix && self.caps.serves_local_paths;
        let mut wanted: FxHashMap<[u8; 20], &StorePath> = FxHashMap::default();
        wanted.reserve(paths.len());
        let mut digests = Vec::with_capacity(paths.len());
        for p in paths {
            let d = store_path_digest(p)?;
            wanted.insert(d, p);
            digests.push(self.slab.copy(&d));
        }
        let mut stream = block_timeout(
            rt,
            "store",
            &self.url,
            "GetObjects",
            self.client.get_objects(GetObjectsRequest {
                digests,
                allow_local_paths: Some(allow_local),
            }),
        )?
        .map_err(|e| rpc_err(&self.url, "GetObjects", &e))?;

        let mut active: Option<(u32, StoredInfo, PathBuf, Restorer)> = None;
        let mut seen_handles = FxHashSet::default();

        while let Some(msg) = block_timeout(
            rt,
            "store",
            &self.url,
            "GetObjects",
            stream.message::<sp::GetObjectsResponse>(),
        )?
        .map_err(|e| rpc_err(&self.url, "GetObjects", &e))?
        {
            let msg: StreamMessage<sp::GetObjectsResponse> = msg;
            match &msg.view().message {
                Some(GetMsgView::Header(hdr)) => {
                    if active.is_some() {
                        return Err(Error::Protocol(
                            "GetObjects started a new object before the previous TreeEnd".into(),
                        ));
                    }
                    let handle = hdr.handle.filter(|&h| h != 0).ok_or_else(|| {
                        Error::Protocol("GetObjects header missing handle".into())
                    })?;
                    if !seen_handles.insert(handle) {
                        return Err(Error::Protocol(format!(
                            "GetObjects reused handle {handle}"
                        )));
                    }
                    let info_view = hdr
                        .info
                        .as_option()
                        .ok_or_else(|| Error::Protocol("GetObjects header missing info".into()))?;
                    let info = decode_object_info(info_view)?;
                    let digest = store_path_digest(&info.path)?;
                    if wanted.remove(&digest) != Some(&info.path) {
                        return Err(Error::Protocol(format!(
                            "GetObjects returned unrequested or duplicate '{}'",
                            info.path
                        )));
                    }
                    let dest = dir.join(info.path.base_name());
                    match &hdr.delivery {
                        Some(DeliveryView::InlineContent(inline)) => {
                            write_inline(inline.content.unwrap_or_default(), &dest)?;
                            let key = info.path.clone();
                            out.insert(
                                key,
                                FetchedObject {
                                    info,
                                    location: dest,
                                },
                            );
                        }
                        Some(DeliveryView::LocalHint(hint)) => {
                            if !allow_local {
                                return Err(Error::Protocol(
                                    "GetObjects returned local_hint when not allowed".into(),
                                ));
                            }
                            if hint.filter.is_set() {
                                return Err(Error::Protocol(
                                    "GetObjects local_hint must not carry a filter".into(),
                                ));
                            }
                            let raw = hint
                                .path
                                .filter(|p| !p.is_empty() && !p.contains(&0))
                                .ok_or_else(|| {
                                    Error::Protocol("GetObjects local_hint missing path".into())
                                })?;
                            let src = path_from_internal(raw);
                            let location = match mode {
                                FetchMode::PreferLocalRef => src,
                                FetchMode::Materialize => {
                                    copy_local(&src, &dest)?;
                                    dest
                                }
                            };
                            let key = info.path.clone();
                            out.insert(key, FetchedObject { info, location });
                        }
                        Some(DeliveryView::Streamed(_)) => {
                            let restorer = Restorer::new(dest.clone());
                            active = Some((handle, info, dest, restorer));
                        }
                        None => {
                            return Err(Error::Protocol(
                                "GetObjects header missing delivery".into(),
                            ));
                        }
                    }
                }
                Some(GetMsgView::Data(data)) => {
                    let Some((handle, _, _, restorer)) = active.as_mut() else {
                        return Err(Error::Protocol(
                            "GetObjects sent TreeData without an active streamed object".into(),
                        ));
                    };
                    if data.handle != Some(*handle) {
                        return Err(Error::Protocol(
                            "GetObjects TreeData handle does not match active object".into(),
                        ));
                    }
                    let mut done = false;
                    for entry in &data.entries {
                        if done {
                            return Err(Error::Protocol(
                                "GetObjects sent trailing entries after TreeEnd".into(),
                            ));
                        }
                        done = restorer.push(entry)?;
                    }
                    if done {
                        let (_, info, dest, restorer) =
                            active.take().expect("active was just borrowed");
                        restorer.finish()?;
                        let key = info.path.clone();
                        out.insert(
                            key,
                            FetchedObject {
                                info,
                                location: dest,
                            },
                        );
                    }
                }
                Some(GetMsgView::Missing(m)) => {
                    let digest = parse_digest20(m.digest)?;
                    let Some(path) = wanted.remove(&digest) else {
                        return Err(Error::Protocol(
                            "GetObjects reported missing for unrequested digest".into(),
                        ));
                    };
                    return Err(
                        Error::Store(format!("store '{}' has no '{path}'", self.url)).local(),
                    );
                }
                Some(GetMsgView::Error(e)) => {
                    let digest = parse_digest20(e.digest)?;
                    let Some(path) = wanted.remove(&digest) else {
                        return Err(Error::Protocol(
                            "GetObjects reported error for unrequested digest".into(),
                        ));
                    };
                    let msg = e.message.filter(|m| !m.is_empty()).unwrap_or("read failed");
                    return Err(Error::Store(format!(
                        "store '{}' failed to read '{path}': {msg}",
                        self.url
                    ))
                    .local());
                }
                Some(GetMsgView::Heartbeat(_)) | None => {}
            }
        }
        if active.is_some() {
            return Err(Error::Protocol(
                "GetObjects stream ended mid-object without TreeEnd".into(),
            ));
        }
        if let Some((_, missing)) = wanted.into_iter().next() {
            return Err(Error::Protocol(format!(
                "GetObjects stream ended without returning '{missing}'"
            )));
        }
        Ok(())
    }
}

fn pick_delivery(
    at: &SrcPath,
    allow_local: bool,
    allow_local_filter: bool,
    filters: &mut Filters,
) -> (Delivery, bool) {
    if let Src::Mem(b) = &at.src
        && b.len() <= INLINE_MAX_BYTES
    {
        return (
            Delivery::InlineContent(sp::InlineContent {
                content: Some(shared_bytes(Arc::clone(b))),
            }),
            false,
        );
    }
    if allow_local
        && let Src::Fs { accepted, .. } = &at.src
        && let Some(full) = at.local()
    {
        match filters.below(accepted, &full) {
            FilterHint::TooLarge => {}
            FilterHint::Filtered(_) if !allow_local_filter => {}
            FilterHint::Unfiltered => {
                return (
                    Delivery::LocalHint(sp::LocalPath {
                        path: Some(Bytes::from(path_to_internal(&full))),
                        filter: MessageField::none(),
                    }),
                    false,
                );
            }
            FilterHint::Filtered(filter) => {
                return (
                    Delivery::LocalHint(sp::LocalPath {
                        path: Some(Bytes::from(path_to_internal(&full))),
                        filter: MessageField::some(filter),
                    }),
                    false,
                );
            }
        }
    }
    (Delivery::Streamed(sp::StreamedContent::default()), true)
}

fn stream_src(
    handle: u32,
    at: &SrcPath,
    slab: &mut ByteSlab,
    send: &dyn Fn(PutMsg) -> Result<()>,
) -> Result<()> {
    let mut writer = SourceWriter::new(handle, slab, |frame| send(PutMsg::Data(Box::new(frame))));
    let res = match &at.src {
        Src::Mem(b) => writer.write_bytes(shared_bytes(Arc::clone(b))),
        _ => at.visit(&mut writer),
    };
    match res {
        Ok(()) => writer.finish(),
        Err(io_err) => {
            if let Some(t_err) = writer.transport_err.take() {
                return Err(t_err);
            }
            let _ = writer.abort(io_err.to_string());
            Err(Error::io("reading source for upload", io_err))
        }
    }
}

fn encode_source_info(
    path: &StorePath,
    at: &SrcPath,
    kind: &SourceKind,
    nar_hash: &Hash,
    nar_size: u64,
    slab: &mut ByteSlab,
) -> Result<ObjectInfo> {
    let mut references = Vec::new();
    let ca = match kind {
        SourceKind::Source => Some(ContentAddress {
            method: Some(encode_method(IngestionMethod::Recursive).into()),
            digest: MessageField::some(encode_digest(nar_hash, slab)),
        }),
        SourceKind::Flat { hash } => Some(ContentAddress {
            method: Some(encode_method(IngestionMethod::Flat).into()),
            digest: MessageField::some(encode_digest(hash, slab)),
        }),
        SourceKind::Text { references: refs } => {
            references.reserve(refs.len());
            for r in refs {
                references.push(encode_store_path(r, slab)?);
            }
            let text_hash = hash_text_source(at)?;
            Some(ContentAddress {
                method: Some(encode_method(IngestionMethod::Text).into()),
                digest: MessageField::some(encode_digest(&text_hash, slab)),
            })
        }
    };
    let nar_pair = (*nar_hash, nar_size);
    Ok(ObjectInfo {
        store_path: MessageField::some(encode_store_path(path, slab)?),
        nar: encode_nar(Some(&nar_pair), slab).into(),
        references,
        deriver: MessageField::none(),
        signatures: Vec::new(),
        content_address: ca.into(),
    })
}

struct TextHasher(Option<Hash>);

impl TreeSink for TextHasher {
    fn regular(&mut self, _executable: bool, _len: u64, src: &mut dyn Read) -> io::Result<()> {
        let mut h = Hasher::new(HashAlgo::Sha256);
        io::copy(src, &mut h)?;
        self.0 = Some(h.finish());
        Ok(())
    }
    fn symlink(&mut self, _target: &[u8]) -> io::Result<()> {
        Err(io::Error::other("text store object cannot be a symlink"))
    }
    fn dir(&mut self) -> io::Result<()> {
        Err(io::Error::other("text store object cannot be a directory"))
    }
    fn entry(&mut self, _name: &[u8]) -> io::Result<()> {
        Err(io::Error::other("text store object cannot be a directory"))
    }
    fn end_entry(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn end_dir(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn hash_text_source(at: &SrcPath) -> Result<Hash> {
    if let Src::Mem(b) = &at.src {
        return Ok(hash_bytes(HashAlgo::Sha256, b));
    }
    let mut sink = TextHasher(None);
    at.visit(&mut sink)
        .map_err(|e| Error::io("hashing text source", e))?;
    sink.0
        .ok_or_else(|| Error::Store("text source had no regular file entry".into()))
}

/// Decodes a `nix.store.v1.HashAlgorithm`.
pub fn decode_hash_algo(raw: Option<sp::HashAlgorithm>) -> Result<HashAlgo> {
    match raw {
        Some(sp::HashAlgorithm::HASH_ALGORITHM_MD5) => Ok(HashAlgo::Md5),
        Some(sp::HashAlgorithm::HASH_ALGORITHM_SHA1) => Ok(HashAlgo::Sha1),
        Some(sp::HashAlgorithm::HASH_ALGORITHM_SHA256) => Ok(HashAlgo::Sha256),
        Some(sp::HashAlgorithm::HASH_ALGORITHM_SHA512) => Ok(HashAlgo::Sha512),
        Some(sp::HashAlgorithm::HASH_ALGORITHM_BLAKE3) => Ok(HashAlgo::Blake3),
        _ => Err(Error::Protocol(
            "missing or unsupported hash algorithm".into(),
        )),
    }
}

/// Decodes a `nix.store.v1.ContentAddressMethod`.
pub fn decode_method(raw: Option<sp::ContentAddressMethod>) -> Result<IngestionMethod> {
    match raw {
        Some(sp::ContentAddressMethod::CONTENT_ADDRESS_METHOD_FLAT) => Ok(IngestionMethod::Flat),
        Some(sp::ContentAddressMethod::CONTENT_ADDRESS_METHOD_NIX_ARCHIVE) => {
            Ok(IngestionMethod::Recursive)
        }
        Some(sp::ContentAddressMethod::CONTENT_ADDRESS_METHOD_TEXT) => Ok(IngestionMethod::Text),
        _ => Err(Error::Protocol(
            "missing or unsupported content address method".into(),
        )),
    }
}

/// Decodes a `nix.store.v1.Digest` from its algorithm and raw bytes.
pub fn decode_digest(algo: Option<sp::HashAlgorithm>, value: Option<&[u8]>) -> Result<Hash> {
    let algo = decode_hash_algo(algo)?;
    let value = value.ok_or_else(|| Error::Protocol("digest is missing value".into()))?;
    Hash::from_bytes(algo, value)
        .map_err(|e| Error::Protocol(format!("invalid {} digest: {e}", algo.name())))
}

/// Parses a Nix content-address string (`text:...`, `fixed:r:...`, or `fixed:...`).
pub fn parse_content_address(raw: &str) -> Result<(IngestionMethod, Hash)> {
    let (method, rest) = if let Some(r) = raw.strip_prefix("text:") {
        (IngestionMethod::Text, r)
    } else if let Some(r) = raw.strip_prefix("fixed:r:") {
        (IngestionMethod::Recursive, r)
    } else if let Some(r) = raw.strip_prefix("fixed:") {
        (IngestionMethod::Flat, r)
    } else {
        return Err(Error::Protocol(format!(
            "unsupported content address '{raw}'"
        )));
    };
    let hash = Hash::parse_any(rest, None)
        .map_err(|e| Error::Protocol(format!("invalid content address: {e}")))?;
    Ok((method, hash))
}

fn ca_prefix(method: IngestionMethod) -> &'static str {
    match method {
        IngestionMethod::Text => "text:",
        IngestionMethod::Recursive => "fixed:r:",
        IngestionMethod::Flat => "fixed:",
    }
}

/// Formats a Nix content-address string using nix32 encoding.
pub fn format_content_address(method: IngestionMethod, hash: &Hash) -> String {
    format!(
        "{}{}:{}",
        ca_prefix(method),
        hash.algo.name(),
        hash.to_nix32()
    )
}

fn parse_ca(raw: &str, slab: &mut ByteSlab) -> Option<ContentAddress> {
    let (method, hash) = parse_content_address(raw).ok()?;
    Some(ContentAddress {
        method: Some(encode_method(method).into()),
        digest: MessageField::some(encode_digest(&hash, slab)),
    })
}

fn decode_info_path(info: &ObjectInfoView<'_>) -> Result<StorePath> {
    let sp = info
        .store_path
        .as_option()
        .ok_or_else(|| Error::Protocol("ObjectInfo is missing store_path".into()))?;
    decode_store_path(sp.digest, sp.name)
}

fn decode_object_info(info: &ObjectInfoView<'_>) -> Result<StoredInfo> {
    let path = decode_info_path(info)?;
    let nar = match info.nar.as_option() {
        Some(n) => {
            let bytes = n
                .sha256
                .ok_or_else(|| Error::Protocol("NarMetadata missing sha256".into()))?;
            let size = n
                .size_bytes
                .ok_or_else(|| Error::Protocol("NarMetadata missing size_bytes".into()))?;
            let hash = Hash::from_bytes(HashAlgo::Sha256, bytes)
                .map_err(|e| Error::Protocol(format!("invalid NarMetadata sha256: {e}")))?;
            Some((hash, size))
        }
        None => None,
    };
    let mut references = BTreeSet::new();
    for r in &info.references {
        references.insert(decode_store_path(r.digest, r.name)?);
    }
    let deriver = info
        .deriver
        .as_option()
        .map(|d| decode_store_path(d.digest, d.name))
        .transpose()?;
    let signatures = info
        .signatures
        .iter()
        .map(decode_signature)
        .collect::<Result<Vec<_>>>()?;
    let ca = info
        .content_address
        .as_option()
        .map(format_ca)
        .unwrap_or_default();
    Ok(StoredInfo {
        path,
        nar,
        references,
        deriver,
        signatures,
        ca,
    })
}

/// Splits and base64-decodes a Nix `key:sig` store signature.
pub fn parse_signature(sig: &str) -> Result<(&str, Vec<u8>)> {
    let (key_name, b64) = sig
        .split_once(':')
        .filter(|(k, _)| !k.is_empty())
        .ok_or_else(|| Error::Protocol(format!("invalid store signature '{sig}'")))?;
    let raw = base64_decode(b64)
        .ok()
        .filter(|b| !b.is_empty())
        .ok_or_else(|| Error::Protocol(format!("invalid base64 in store signature '{sig}'")))?;
    Ok((key_name, raw))
}

/// Validates and formats a Nix `key:sig` store signature.
pub fn format_signature(key_name: Option<&str>, signature: Option<&[u8]>) -> Result<String> {
    let key_name = key_name
        .filter(|k| !k.is_empty() && !k.contains(':'))
        .ok_or_else(|| Error::Protocol("store signature has empty or invalid key_name".into()))?;
    let raw = signature
        .filter(|b| !b.is_empty())
        .ok_or_else(|| Error::Protocol("store signature has empty bytes".into()))?;
    Ok(format!("{key_name}:{}", base64_encode(raw)))
}

fn encode_signature(sig: &str, slab: &mut ByteSlab) -> Result<Signature> {
    let (key_name, raw) = parse_signature(sig)?;
    Ok(Signature {
        key_name: Some(key_name.to_string()),
        signature: Some(slab.copy(&raw)),
    })
}

fn decode_signature(sig: &sp::SignatureView<'_>) -> Result<String> {
    format_signature(sig.key_name, sig.signature)
}

fn format_ca(ca: &sp::ContentAddressView<'_>) -> String {
    let Ok(method) = decode_method(ca.method.and_then(|m| m.as_known())) else {
        return String::new();
    };
    let Some(d) = ca.digest.as_option() else {
        return String::new();
    };
    let Ok(algo) = decode_hash_algo(d.algorithm.and_then(|a| a.as_known())) else {
        return String::new();
    };
    let Some(val) = d.value else {
        return String::new();
    };
    let prefix = ca_prefix(method);
    let algo = algo.name();
    let mut out =
        String::with_capacity(prefix.len() + algo.len() + 1 + nix32_encoded_len(val.len()));
    out.push_str(prefix);
    out.push_str(algo);
    out.push(':');
    if !val.is_empty() {
        nix32_encode_into(&mut out, val);
    }
    out
}

fn check_object_errors(url: &str, errors: &[sp::ObjectErrorView<'_>]) -> Result<()> {
    let Some(err) = errors.first() else {
        return Ok(());
    };
    let msg = err
        .message
        .filter(|m| !m.is_empty())
        .unwrap_or("lookup failed");
    Err(Error::Store(format!("store '{url}' BatchGetObjectInfo failed: {msg}")).local())
}

fn parse_digest20(raw: Option<&[u8]>) -> Result<[u8; 20]> {
    raw.and_then(|b| b.try_into().ok())
        .ok_or_else(|| Error::Protocol("expected a 20-byte store path digest".into()))
}

fn rpc_err(url: &str, rpc: &str, err: &ConnectError) -> Error {
    fmt_rpc_err("store", url, rpc, err)
}

fn timeout_err(url: &str, rpc: &str) -> Error {
    fmt_timeout_err("store", url, rpc)
}

#[cfg(test)]
mod tests {
    use buffa::{Message, MessageView};

    use super::{ByteSlab, Signature, decode_signature, encode_signature, sp};

    #[test]
    fn signature_round_trip_and_validation() {
        let mut slab = ByteSlab::default();
        let sig = encode_signature("cache.example-1:AQIDBA==", &mut slab).unwrap();
        assert_eq!(sig.key_name.as_deref(), Some("cache.example-1"));
        assert_eq!(sig.signature.as_deref(), Some(&[1, 2, 3, 4][..]));
        let wire = sig.encode_to_vec();
        let view = sp::SignatureView::decode_view(&wire).unwrap();
        assert_eq!(decode_signature(&view).unwrap(), "cache.example-1:AQIDBA==");

        for bad in ["nocolon", ":AQID", "k:", "k:!!!"] {
            assert!(encode_signature(bad, &mut slab).is_err(), "{bad}");
        }
        for bad in [
            Signature {
                key_name: Some(String::new()),
                signature: Some(vec![1].into()),
            },
            Signature {
                key_name: Some("a:b".into()),
                signature: Some(vec![1].into()),
            },
            Signature {
                key_name: Some("k".into()),
                signature: Some(Vec::new().into()),
            },
        ] {
            let wire = bad.encode_to_vec();
            let view = sp::SignatureView::decode_view(&wire).unwrap();
            assert!(decode_signature(&view).is_err());
        }
    }
}
