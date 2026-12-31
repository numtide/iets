use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Seek, SeekFrom, Write};
use std::mem;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use buffa::MessageField;
use buffa::bytes::Bytes;
use connectrpc::{
    ConnectError, Encodable, InboundStream, RequestContext, Response, ServiceRequest,
    ServiceResult, ServiceStream,
};
use futures::StreamExt;
use iets_core::error::Error;
use iets_core::remote::copy::topo_sort;
use iets_core::remote::grpc::drvwire::PathInfo;
use iets_core::remote::rpc::store_proto::ensure_objects_response::Message as EnsureRespMsg;
use iets_core::remote::rpc::store_proto::ensure_result::Outcome as EnsureOutcome;
use iets_core::remote::rpc::store_proto::get_objects_response::Message as GetRespMsg;
use iets_core::remote::rpc::store_proto::object_header::Delivery;
use iets_core::remote::rpc::store_proto::put_objects_request::Message as PutReqMsg;
use iets_core::remote::rpc::store_proto::tree_entry::Entry as TreeEntryKind;
use iets_core::remote::rpc::store_proto::{
    self as sp, AddRootResponse, BatchGetObjectInfoResponse, EnsureObjectsResponse, EnsureReady,
    EnsureResult, GetClosureResponse, GetObjectsResponse, GetStoreInfoResponse, InlineContent,
    LocalPath, ObjectError, ObjectHeader, ObjectInfo, ObjectMissing, PutObjectsRequest,
    PutObjectsResponse, StoreService, StreamedContent, TreeEntry,
};
use iets_core::remote::rpc::{
    INLINE_MAX_BYTES, MAX_FRAME_BYTES, stream_nar_tree, stream_path_tree, valid_component,
};
use iets_core::remote::worker::Connection;
use iets_core::remote::worker::wire::write_u64;
use iets_core::sys::fs::is_executable;
use iets_core::sys::{path_from_internal, path_to_internal};
use iets_store::hash::{Hash, HashAlgo, Hasher};
use iets_store::nar::{self, TreeWriter};
use iets_store::path::{StorePath, store_dir};
use tempfile::SpooledTempFile;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::codec::{
    MAX_BATCH_DIGESTS, daemon_err, decode_object_info, decode_store_path, digest_to_hash_part,
    encode_object_info, encode_object_stub, is_io_err, parse_daemon_path, store_path_digest,
};
use crate::daemon::DaemonPool;

const CLOSURE_BATCH_SIZE: usize = 128;
const ENSURE_BATCH_SIZE: usize = 64;
const PUT_BATCH_COUNT: usize = 64;
const PUT_BATCH_BYTES: u64 = 8 * 1024 * 1024;
const STREAM_QUEUE_CAP: usize = 8;
const SPOOL_MEM_BYTES: usize = 4 * 1024 * 1024;

type ObjErr = (bool, String);
type GetTx = mpsc::Sender<Result<GetObjectsResponse, ConnectError>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalPathPolicy {
    Disabled,
    Unfiltered,
    Filtered,
}

impl LocalPathPolicy {
    fn allows_local(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    fn allows_filter(self) -> bool {
        matches!(self, Self::Filtered)
    }
}

pub struct BridgeStore {
    pool: Arc<DaemonPool>,
    is_unix: bool,
    local_paths: LocalPathPolicy,
}

impl BridgeStore {
    pub fn new(pool: Arc<DaemonPool>, is_unix: bool, local_paths: LocalPathPolicy) -> Self {
        let local_paths = if is_unix {
            local_paths
        } else {
            LocalPathPolicy::Disabled
        };
        Self {
            pool,
            is_unix,
            local_paths,
        }
    }

    fn spawn_stream<T, F>(&self, f: F) -> ServiceResult<ServiceStream<T>>
    where
        T: Send + 'static,
        F: FnOnce(
                &mut Connection,
                &mut bool,
                &mpsc::Sender<Result<T, ConnectError>>,
            ) -> Result<(), ConnectError>
            + Send
            + 'static,
    {
        let pool = Arc::clone(&self.pool);
        let (tx, rx) = mpsc::channel(STREAM_QUEUE_CAP);
        tokio::spawn(async move {
            let err_tx = tx.clone();
            if let Err(e) = pool
                .run_checked(move |conn, dirty| f(conn, dirty, &tx))
                .await
            {
                let _ = err_tx.send(Err(e)).await;
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

fn check_batch_len(len: usize, rpc: &str) -> Result<(), ConnectError> {
    let max = usize::try_from(MAX_BATCH_DIGESTS).unwrap_or(usize::MAX);
    if len > max {
        return Err(ConnectError::invalid_argument(format!(
            "{rpc} received {len} digests, exceeding max_batch_digests ({MAX_BATCH_DIGESTS})"
        )));
    }
    Ok(())
}

fn mark_dirty(dirty: &mut bool, err: Error) -> ObjErr {
    let retryable = is_io_err(&err);
    *dirty |= retryable;
    (retryable, err.to_string())
}

fn obj_error(digest: Bytes, (retryable, message): ObjErr) -> ObjectError {
    ObjectError {
        digest: Some(digest),
        retryable: Some(retryable),
        message: Some(message),
    }
}

/// Resolves raw digests via pipelined `QueryPathFromHashPart`, preserving per-digest errors.
fn resolve_digests(
    conn: &mut Connection,
    dirty: &mut bool,
    digests: &[Bytes],
) -> Vec<Result<Option<String>, ObjErr>> {
    let mut results: Vec<Result<Option<String>, ObjErr>> = Vec::with_capacity(digests.len());
    let mut valid_idx = Vec::with_capacity(digests.len());
    let mut hash_parts = Vec::with_capacity(digests.len());
    for (i, d) in digests.iter().enumerate() {
        match digest_to_hash_part(d) {
            Ok(hp) => {
                valid_idx.push(i);
                hash_parts.push(hp);
                results.push(Ok(None));
            }
            Err(e) => results.push(Err((false, e.to_string()))),
        }
    }
    if !hash_parts.is_empty() {
        let replies = conn.query_paths_from_hash_parts(&hash_parts, &mut |_| {});
        for (i, reply) in valid_idx.into_iter().zip(replies) {
            results[i] = reply.map_err(|e| mark_dirty(dirty, e));
        }
    }
    results
}

fn lookup_info(
    conn: &mut Connection,
    dirty: &mut bool,
    full: &str,
) -> Result<Option<(PathInfo, ObjectInfo)>, ObjErr> {
    if *dirty {
        return Err((true, "daemon connection lost".into()));
    }
    let Some(info) = conn
        .query_path_info(full, &mut |_| {})
        .map_err(|e| mark_dirty(dirty, e))?
    else {
        return Ok(None);
    };
    let proto = encode_object_info(&info).map_err(|e| (false, e.to_string()))?;
    Ok(Some((info, proto)))
}

impl StoreService for BridgeStore {
    async fn get_store_info<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, sp::GetStoreInfoRequest>,
    ) -> ServiceResult<impl Encodable<GetStoreInfoResponse> + Send + use<'a>> {
        let trusted = self.pool.trusted().await?;
        Ok(Response::new(GetStoreInfoResponse {
            store_dir: Some(store_dir().to_string()),
            writable: Some(true),
            accepts_local_paths: Some(self.local_paths.allows_local()),
            serves_local_paths: Some(self.local_paths.allows_local()),
            supports_ensure: Some(true),
            accepts_unsigned: trusted,
            supports_roots: Some(self.is_unix),
            max_frame_bytes: Some(u64::try_from(MAX_FRAME_BYTES).unwrap_or(u64::MAX)),
            max_batch_digests: Some(MAX_BATCH_DIGESTS),
            accepts_local_path_filter: Some(self.local_paths.allows_filter()),
        }))
    }

    async fn batch_get_object_info<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::BatchGetObjectInfoRequest>,
    ) -> ServiceResult<impl Encodable<BatchGetObjectInfoResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        check_batch_len(req.digests.len(), "BatchGetObjectInfo")?;
        let include_meta = req.include_metadata.unwrap_or(false);
        let resp = self
            .pool
            .run_checked(move |conn, dirty| {
                let resolved = resolve_digests(conn, dirty, &req.digests);
                let mut objects = Vec::with_capacity(req.digests.len());
                let mut errors = Vec::new();
                for (digest, found) in req.digests.into_iter().zip(resolved) {
                    let item = found.and_then(|opt| match opt {
                        None => Ok(None),
                        Some(full) if !include_meta => parse_daemon_path(&full, "store path")
                            .and_then(|sp| encode_object_stub(&sp))
                            .map(Some)
                            .map_err(|e| (false, e.to_string())),
                        Some(full) => {
                            lookup_info(conn, dirty, &full).map(|o| o.map(|(_, proto)| proto))
                        }
                    });
                    match item {
                        Ok(Some(obj)) => objects.push(obj),
                        Ok(None) => {}
                        Err(err) => errors.push(obj_error(digest, err)),
                    }
                }
                Ok(BatchGetObjectInfoResponse { objects, errors })
            })
            .await?;
        Ok(Response::new(resp))
    }

    async fn get_closure(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::GetClosureRequest>,
    ) -> ServiceResult<ServiceStream<impl Encodable<GetClosureResponse> + Send + use<>>> {
        let req = request.to_owned_message();
        check_batch_len(req.digests.len(), "GetClosure")?;
        let hash_parts = req
            .digests
            .iter()
            .map(|d| digest_to_hash_part(d))
            .collect::<Result<Vec<_>, _>>()?;
        let include_meta = req.include_metadata.unwrap_or(false);
        self.spawn_stream(move |conn, _, tx| stream_closure(conn, &hash_parts, include_meta, tx))
    }

    async fn get_objects(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::GetObjectsRequest>,
    ) -> ServiceResult<ServiceStream<impl Encodable<GetObjectsResponse> + Send + use<>>> {
        let req = request.to_owned_message();
        let allow_local = self.local_paths.allows_local() && req.allow_local_paths.unwrap_or(false);
        self.spawn_stream(move |conn, dirty, tx| {
            stream_objects(conn, dirty, req.digests, allow_local, tx);
            Ok(())
        })
    }

    async fn put_objects<'a>(
        &'a self,
        _ctx: RequestContext,
        mut requests: InboundStream<PutObjectsRequest>,
    ) -> ServiceResult<impl Encodable<PutObjectsResponse> + Send + use<'a>> {
        let (tx, rx) = mpsc::channel::<PutObjectsRequest>(STREAM_QUEUE_CAP);
        let pool = Arc::clone(&self.pool);
        let policy = self.local_paths;
        let worker =
            tokio::spawn(
                async move { pool.run(move |conn| ingest_objects(conn, rx, policy)).await },
            );

        let mut recv_err = None;
        while let Some(item) = requests.next().await {
            match item {
                Ok(msg) => {
                    if tx.send(msg.to_owned_message()).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    recv_err = Some(e);
                    break;
                }
            }
        }
        drop(tx);

        let worker_res = worker
            .await
            .map_err(|e| ConnectError::internal(format!("PutObjects worker failed: {e}")))?;
        if let Some(e) = recv_err {
            return Err(e);
        }
        let (accepted_count, bytes_stored) = worker_res?;
        Ok(Response::new(PutObjectsResponse {
            accepted_count: Some(accepted_count),
            bytes_stored: Some(bytes_stored),
        }))
    }

    async fn ensure_objects(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::EnsureObjectsRequest>,
    ) -> ServiceResult<ServiceStream<impl Encodable<EnsureObjectsResponse> + Send + use<>>> {
        let req = request.to_owned_message();
        let mut targets = Vec::with_capacity(req.store_paths.len());
        for raw in &req.store_paths {
            let sp = decode_store_path(Some(raw))?;
            let digest = Bytes::copy_from_slice(&store_path_digest(&sp)?);
            targets.push((sp.to_string(), digest));
        }
        self.spawn_stream(move |conn, dirty, tx| {
            for chunk in targets.chunks(ENSURE_BATCH_SIZE) {
                let ready: HashSet<String> = if *dirty {
                    HashSet::new()
                } else {
                    let paths: Vec<String> = chunk.iter().map(|(p, _)| p.clone()).collect();
                    match conn.substitute_paths(&paths, &mut |_| {}) {
                        Ok(valid) => valid.into_iter().collect(),
                        Err(e) => {
                            *dirty |= is_io_err(&e);
                            HashSet::new()
                        }
                    }
                };
                for (path, digest) in chunk {
                    let outcome = if ready.contains(path) {
                        EnsureOutcome::Ready(EnsureReady::default())
                    } else if *dirty {
                        EnsureOutcome::Error("daemon connection lost".into())
                    } else {
                        match conn.ensure_path(path, &mut |_| {}) {
                            Ok(()) => EnsureOutcome::Ready(EnsureReady::default()),
                            Err(e) => EnsureOutcome::Error(mark_dirty(dirty, e).1),
                        }
                    };
                    let msg = EnsureObjectsResponse {
                        message: Some(EnsureRespMsg::Result(Box::new(EnsureResult {
                            digest: Some(digest.clone()),
                            outcome: Some(outcome),
                        }))),
                    };
                    if tx.blocking_send(Ok(msg)).is_err() {
                        return Ok(());
                    }
                }
            }
            Ok(())
        })
    }

    async fn add_root<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, sp::AddRootRequest>,
    ) -> ServiceResult<impl Encodable<AddRootResponse> + Send + use<'a>> {
        if !self.is_unix {
            return Err(ConnectError::unimplemented(
                "AddRoot is only supported on Unix socket listeners",
            ));
        }
        let req = request.to_owned_message();
        let _target = decode_store_path(req.store_path.as_option())?;
        let raw_link = req
            .link_path
            .as_deref()
            .filter(|p| !p.is_empty() && !p.contains(&0))
            .ok_or_else(|| {
                ConnectError::invalid_argument("AddRoot link_path is empty or invalid")
            })?;
        let link = path_from_internal(raw_link);
        if !link.is_absolute() {
            return Err(ConnectError::invalid_argument(
                "AddRoot link_path must be absolute",
            ));
        }
        self.pool
            .run(move |conn| {
                conn.add_indirect_root(&link, &mut |_| {})
                    .map_err(daemon_err)
            })
            .await?;
        Ok(Response::new(AddRootResponse::default()))
    }
}

fn stream_closure(
    conn: &mut Connection,
    hash_parts: &[String],
    include_meta: bool,
    tx: &mpsc::Sender<Result<GetClosureResponse, ConnectError>>,
) -> Result<(), ConnectError> {
    let mut queue = BTreeSet::new();
    for reply in conn.query_paths_from_hash_parts(hash_parts, &mut |_| {}) {
        if let Some(full) = reply.map_err(daemon_err)? {
            queue.insert(parse_daemon_path(&full, "store path")?);
        }
    }
    let mut infos: HashMap<StorePath, PathInfo> = HashMap::new();
    while let Some(p) = queue.pop_first() {
        if infos.contains_key(&p) {
            continue;
        }
        let Some(info) = conn
            .query_path_info(&p.to_string(), &mut |_| {})
            .map_err(daemon_err)?
        else {
            continue;
        };
        for r in &info.references {
            let rp = parse_daemon_path(r, "reference")?;
            if !infos.contains_key(&rp) {
                queue.insert(rp);
            }
        }
        infos.insert(p, info);
    }
    let order = topo_sort(&infos);
    let mut batch = Vec::with_capacity(CLOSURE_BATCH_SIZE.min(order.len()));
    for p in order {
        let obj = if include_meta {
            let Some(info) = infos.get(&p) else {
                continue;
            };
            encode_object_info(info)?
        } else {
            encode_object_stub(&p)?
        };
        batch.push(obj);
        if batch.len() >= CLOSURE_BATCH_SIZE {
            let msg = GetClosureResponse {
                objects: mem::take(&mut batch),
            };
            if tx.blocking_send(Ok(msg)).is_err() {
                return Ok(());
            }
        }
    }
    if !batch.is_empty() {
        let _ = tx.blocking_send(Ok(GetClosureResponse { objects: batch }));
    }
    Ok(())
}

fn send_get(tx: &GetTx, msg: GetRespMsg) -> bool {
    tx.blocking_send(Ok(GetObjectsResponse { message: Some(msg) }))
        .is_ok()
}

fn send_header(tx: &GetTx, handle: u32, info: ObjectInfo, delivery: Delivery) -> bool {
    send_get(
        tx,
        GetRespMsg::Header(Box::new(ObjectHeader {
            handle: Some(handle),
            info: MessageField::some(info),
            delivery: Some(delivery),
        })),
    )
}

fn stream_objects(
    conn: &mut Connection,
    dirty: &mut bool,
    digests: Vec<Bytes>,
    allow_local: bool,
    tx: &GetTx,
) {
    let resolved = resolve_digests(conn, dirty, &digests);
    let mut next_handle: u32 = 1;
    for (digest, found) in digests.into_iter().zip(resolved) {
        let Some(bumped) = next_handle.checked_add(1) else {
            let _ = send_get(
                tx,
                GetRespMsg::Error(Box::new(obj_error(
                    digest,
                    (false, "handle overflow".into()),
                ))),
            );
            return;
        };
        match stream_one(conn, dirty, &digest, found, next_handle, allow_local, tx) {
            Ok((keep_going, used_handle)) => {
                if used_handle {
                    next_handle = bumped;
                }
                if !keep_going {
                    return;
                }
            }
            Err(err) => {
                if !send_get(tx, GetRespMsg::Error(Box::new(obj_error(digest, err)))) {
                    return;
                }
            }
        }
    }
}

fn stream_one(
    conn: &mut Connection,
    dirty: &mut bool,
    digest: &Bytes,
    found: Result<Option<String>, ObjErr>,
    handle: u32,
    allow_local: bool,
    tx: &GetTx,
) -> Result<(bool, bool), ObjErr> {
    let missing = || {
        send_get(
            tx,
            GetRespMsg::Missing(Box::new(ObjectMissing {
                digest: Some(digest.clone()),
            })),
        )
    };
    let Some(full) = found? else {
        return Ok((missing(), false));
    };
    let Some((info, proto_info)) = lookup_info(conn, dirty, &full)? else {
        return Ok((missing(), false));
    };

    let on_disk = info.path.on_disk();
    let disk_meta = fs::symlink_metadata(&on_disk).ok();
    if allow_local && disk_meta.is_some() {
        let ok = send_header(
            tx,
            handle,
            proto_info,
            Delivery::LocalHint(LocalPath {
                path: Some(Bytes::from(path_to_internal(&on_disk))),
                filter: MessageField::none(),
            }),
        );
        return Ok((ok, true));
    }

    let Some(meta) = disk_meta else {
        return stream_nar_from_daemon(conn, dirty, &full, info.nar_size, handle, proto_info, tx);
    };

    let inline_limit = u64::try_from(INLINE_MAX_BYTES).unwrap_or(u64::MAX);
    if meta.file_type().is_file() && !is_executable(&meta) && meta.len() <= inline_limit {
        let bytes = fs::read(&on_disk).map_err(|e| (true, e.to_string()))?;
        let ok = send_header(
            tx,
            handle,
            proto_info,
            Delivery::InlineContent(InlineContent {
                content: Some(Bytes::from(bytes)),
            }),
        );
        return Ok((ok, true));
    }

    if !send_header(
        tx,
        handle,
        proto_info,
        Delivery::Streamed(StreamedContent::default()),
    ) {
        return Ok((false, true));
    }
    let ok = stream_path_tree(handle, &on_disk, |frame| send_tree_frame(tx, frame)).is_ok();
    Ok((ok, true))
}

fn send_tree_frame(tx: &GetTx, frame: sp::TreeData) -> Result<(), Error> {
    if send_get(tx, GetRespMsg::Data(Box::new(frame))) {
        Ok(())
    } else {
        Err(Error::Protocol("client closed GetObjects stream".into()))
    }
}

fn stream_nar_from_daemon(
    conn: &mut Connection,
    dirty: &mut bool,
    full: &str,
    nar_size: u64,
    handle: u32,
    proto_info: ObjectInfo,
    tx: &GetTx,
) -> Result<(bool, bool), ObjErr> {
    let mut header = Some(proto_info);
    let mut outcome = None;
    let res = conn.nar_from_path(full, &mut |_| {}, &mut |r| {
        let info = header.take().expect("nar_from_path calls sink once");
        if !send_header(
            tx,
            handle,
            info,
            Delivery::Streamed(StreamedContent::default()),
        ) {
            outcome = Some(false);
            return Ok(());
        }
        let clean = matches!(
            stream_nar_tree(handle, r, nar_size, |frame| send_tree_frame(tx, frame)),
            Ok(true)
        );
        outcome = Some(clean);
        Ok(())
    });
    if let Some(clean) = outcome {
        if !clean {
            // Unread NAR bytes may remain on the worker-protocol stream.
            *dirty = true;
        }
        return Ok((clean, true));
    }
    if let Err(e) = res {
        let io = is_io_err(&e);
        if io {
            *dirty = true;
        }
        return Err((io, e.to_string()));
    }
    Ok((true, true))
}

enum NarPayload {
    Inline(Bytes),
    Spool(SpooledTempFile),
}

struct PendingUpload {
    info: PathInfo,
    payload: NarPayload,
}

fn ingest_objects(
    conn: &mut Connection,
    mut rx: mpsc::Receiver<PutObjectsRequest>,
    policy: LocalPathPolicy,
) -> Result<(u64, u64), ConnectError> {
    let mut seen_handles = HashSet::new();
    let mut pending: Vec<PendingUpload> = Vec::new();
    let mut pending_bytes: u64 = 0;
    let mut accepted: u64 = 0;
    let mut stored: u64 = 0;

    while let Some(req) = rx.blocking_recv() {
        let hdr = match req.message {
            Some(PutReqMsg::Header(hdr)) => hdr,
            Some(PutReqMsg::Data(_)) => {
                return Err(ConnectError::invalid_argument(
                    "TreeData received without an active streamed object",
                ));
            }
            Some(PutReqMsg::Heartbeat(_)) | None => continue,
        };
        let handle = hdr.handle.filter(|&h| h != 0).ok_or_else(|| {
            ConnectError::invalid_argument("ObjectHeader requires a non-zero handle")
        })?;
        if !seen_handles.insert(handle) {
            return Err(ConnectError::invalid_argument(format!(
                "PutObjects reused handle {handle}"
            )));
        }
        let (mut info, want_nar) = decode_object_info(hdr.info.as_option())?;
        let (payload, nar_hash, nar_size) = match hdr.delivery {
            Some(Delivery::InlineContent(inline)) => {
                let data = inline.content.unwrap_or_default();
                let mut hasher = Hasher::new(HashAlgo::Sha256);
                nar::dump_string(&data, &mut hasher)
                    .map_err(|e| ConnectError::internal(format!("hashing inline NAR: {e}")))?;
                let size = hasher.bytes_written();
                (NarPayload::Inline(data), hasher.finish(), size)
            }
            Some(Delivery::LocalHint(hint)) => {
                let (file, hash, size) = dump_local_hint(&hint, policy)?;
                (NarPayload::Spool(file), hash, size)
            }
            Some(Delivery::Streamed(_)) => {
                let Some((file, hash, size)) = ingest_streamed(&mut rx, handle)? else {
                    continue;
                };
                (NarPayload::Spool(file), hash, size)
            }
            None => {
                return Err(ConnectError::invalid_argument(
                    "ObjectHeader is missing delivery",
                ));
            }
        };

        if let Some((want_hash, want_size)) = want_nar
            && (want_hash != nar_hash || want_size != nar_size)
        {
            return Err(ConnectError::failed_precondition(format!(
                "NAR mismatch for '{}': expected {}/{} bytes, got {}/{} bytes",
                info.path,
                want_hash.to_base16(),
                want_size,
                nar_hash.to_base16(),
                nar_size
            )));
        }
        info.nar_hash = nar_hash.to_base16();
        info.nar_size = nar_size;
        pending_bytes = pending_bytes.saturating_add(nar_size);
        pending.push(PendingUpload { info, payload });
        accepted = accepted.saturating_add(1);

        if pending.len() >= PUT_BATCH_COUNT || pending_bytes >= PUT_BATCH_BYTES {
            stored = stored.saturating_add(flush_uploads(conn, &mut pending)?);
            pending_bytes = 0;
        }
    }

    if !pending.is_empty() {
        stored = stored.saturating_add(flush_uploads(conn, &mut pending)?);
    }
    Ok((accepted, stored))
}

fn flush_uploads(
    conn: &mut Connection,
    pending: &mut Vec<PendingUpload>,
) -> Result<u64, ConnectError> {
    let batch = mem::take(pending);
    let paths: Vec<String> = batch.iter().map(|u| u.info.path.to_string()).collect();
    let valid: HashSet<String> = conn
        .query_valid_paths(&paths, &mut |_| {})
        .map_err(daemon_err)?
        .into_iter()
        .collect();
    let mut missing: Vec<PendingUpload> = batch
        .into_iter()
        .zip(paths)
        .filter_map(|(u, p)| (!valid.contains(&p)).then_some(u))
        .collect();
    if missing.is_empty() {
        return Ok(0);
    }
    let mut bytes: u64 = 0;
    for u in &mut missing {
        bytes = bytes.saturating_add(u.info.nar_size);
        if let NarPayload::Spool(file) = &mut u.payload {
            file.seek(SeekFrom::Start(0))
                .map_err(|e| ConnectError::internal(format!("rewinding NAR spool: {e}")))?;
        }
    }
    let count = u64::try_from(missing.len()).unwrap_or(u64::MAX);
    let dont_check_sigs = conn.trusted == Some(true);
    conn.add_multiple_to_store(
        dont_check_sigs,
        &mut |w| {
            write_u64(w, count)?;
            for u in &mut missing {
                u.info.write(w)?;
                match &mut u.payload {
                    NarPayload::Inline(data) => nar::dump_string(data, w)?,
                    NarPayload::Spool(file) => {
                        let copied = io::copy(file, w)?;
                        if copied != u.info.nar_size {
                            return Err(io::Error::other(format!(
                                "short NAR write: {copied} != {}",
                                u.info.nar_size
                            )));
                        }
                    }
                }
            }
            Ok(())
        },
        &mut |_| {},
    )
    .map_err(daemon_err)?;
    Ok(bytes)
}

fn ingest_streamed(
    rx: &mut mpsc::Receiver<PutObjectsRequest>,
    handle: u32,
) -> Result<Option<(SpooledTempFile, Hash, u64)>, ConnectError> {
    let mut spool = HashingSpool::new();
    let mut builder = NarBuilder::new(&mut spool)?;
    while let Some(req) = rx.blocking_recv() {
        let data = match req.message {
            Some(PutReqMsg::Data(data)) => data,
            Some(PutReqMsg::Header(_)) => {
                return Err(ConnectError::invalid_argument(
                    "PutObjects started a new object before TreeEnd or TreeAbort",
                ));
            }
            Some(PutReqMsg::Heartbeat(_)) | None => continue,
        };
        if data.handle != Some(handle) {
            return Err(ConnectError::invalid_argument(
                "TreeData handle does not match active object",
            ));
        }
        let mut step = Step::Continue;
        for entry in data.entries {
            if !matches!(step, Step::Continue) {
                return Err(ConnectError::invalid_argument(
                    "trailing TreeEntry after TreeEnd or TreeAbort",
                ));
            }
            step = builder.push(entry)?;
        }
        match step {
            Step::Continue => {}
            Step::Aborted => return Ok(None),
            Step::Ended => {
                builder.flush()?;
                return Ok(Some(spool.finish()));
            }
        }
    }
    Err(ConnectError::invalid_argument(
        "PutObjects stream ended mid-object without TreeEnd",
    ))
}

fn dump_local_hint(
    hint: &LocalPath,
    policy: LocalPathPolicy,
) -> Result<(SpooledTempFile, Hash, u64), ConnectError> {
    if !policy.allows_local() {
        return Err(ConnectError::failed_precondition(
            "local_hint is disabled on this listener",
        ));
    }
    let filter_set = match hint.filter.as_option() {
        Some(f) => {
            if !policy.allows_filter() {
                return Err(ConnectError::failed_precondition(
                    "local_hint filter is disabled on this listener",
                ));
            }
            let mut set: HashSet<&[u8]> = HashSet::with_capacity(f.paths.len());
            for raw in &f.paths {
                if raw.is_empty() || !raw.split(|&b| b == b'/').all(valid_component) {
                    return Err(ConnectError::failed_precondition(
                        "local_hint filter contains an invalid relative path",
                    ));
                }
                set.insert(raw.as_ref());
            }
            Some(set)
        }
        None => None,
    };
    let raw = hint
        .path
        .as_deref()
        .filter(|p| !p.is_empty() && !p.contains(&0))
        .ok_or_else(|| ConnectError::failed_precondition("local_hint path is empty or invalid"))?;
    let root = path_from_internal(raw);
    if !root.is_absolute() {
        return Err(ConnectError::failed_precondition(
            "local_hint path must be absolute",
        ));
    }
    if let Err(e) = fs::symlink_metadata(&root) {
        return Err(ConnectError::failed_precondition(format!(
            "local_hint path '{}' is unreachable: {e}",
            root.display()
        )));
    }
    let mut spool = HashingSpool::new();
    let res = match &filter_set {
        Some(set) => nar::dump_path(&root, &mut spool, &mut |p, _| {
            is_accepted_rel(&root, p, set)
        }),
        None => nar::dump_path(&root, &mut spool, &mut |_, _| true),
    };
    res.map_err(|e| {
        ConnectError::failed_precondition(format!(
            "failed to read local_hint '{}': {e}",
            root.display()
        ))
    })?;
    Ok(spool.finish())
}

fn is_accepted_rel(root: &Path, candidate: &Path, set: &HashSet<&[u8]>) -> bool {
    let Ok(rel) = candidate.strip_prefix(root) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return true;
    }
    #[cfg(unix)]
    {
        set.contains(rel.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    {
        set.contains(path_to_internal(rel).as_slice())
    }
}

struct HashingSpool {
    file: SpooledTempFile,
    hasher: Hasher,
}

impl HashingSpool {
    fn new() -> Self {
        Self {
            file: SpooledTempFile::new(SPOOL_MEM_BYTES),
            hasher: Hasher::new(HashAlgo::Sha256),
        }
    }

    fn finish(self) -> (SpooledTempFile, Hash, u64) {
        let size = self.hasher.bytes_written();
        (self.file, self.hasher.finish(), size)
    }
}

impl Write for HashingSpool {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write_all(buf)?;
        self.hasher.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

enum Step {
    Continue,
    Ended,
    Aborted,
}

struct DirFrame {
    name: Vec<u8>,
    last_child: Vec<u8>,
}

struct OpenFile {
    total: u64,
    remaining: u64,
}

enum RootState {
    Empty,
    Leaf,
    Dir(Vec<DirFrame>),
}

/// Validates a canonical pre-order `TreeEntry` stream and feeds [`TreeWriter`]
/// directly without materializing files on disk.
struct NarBuilder<'a> {
    writer: TreeWriter<'a>,
    root: RootState,
    open_file: Option<OpenFile>,
}

impl<'a> NarBuilder<'a> {
    fn new(out: &'a mut dyn Write) -> Result<Self, ConnectError> {
        let mut writer = TreeWriter::new(out);
        writer.header().map_err(nar_io)?;
        Ok(Self {
            writer,
            root: RootState::Empty,
            open_file: None,
        })
    }

    fn in_dir(&self) -> bool {
        matches!(self.root, RootState::Dir(_))
    }

    fn close_file(&mut self, total: u64) -> Result<(), ConnectError> {
        self.writer.end_regular(total).map_err(nar_io)?;
        if self.in_dir() {
            self.writer.end_entry().map_err(nar_io)?;
        }
        Ok(())
    }

    fn push(&mut self, entry: TreeEntry) -> Result<Step, ConnectError> {
        let Some(kind) = entry.entry else {
            return Err(ConnectError::invalid_argument(
                "TreeEntry has no variant set",
            ));
        };
        match kind {
            TreeEntryKind::Abort(_) => Ok(Step::Aborted),
            TreeEntryKind::FileChunk(chunk) => {
                let data = chunk.data.as_deref().unwrap_or_default();
                let Some(open) = self.open_file.as_mut() else {
                    return Err(ConnectError::invalid_argument(
                        "file_chunk without an open file",
                    ));
                };
                let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
                if len > open.remaining {
                    return Err(ConnectError::invalid_argument(
                        "file_chunk exceeds declared size_bytes",
                    ));
                }
                self.writer.regular_chunk(data).map_err(nar_io)?;
                open.remaining -= len;
                if open.remaining == 0 {
                    let total = open.total;
                    self.open_file = None;
                    self.close_file(total)?;
                }
                Ok(Step::Continue)
            }
            TreeEntryKind::End(_) => {
                self.require_no_open_file()?;
                match &self.root {
                    RootState::Empty => Err(ConnectError::invalid_argument(
                        "TreeEnd before any root entry",
                    )),
                    RootState::Leaf => Ok(Step::Ended),
                    RootState::Dir(stack) => {
                        for _ in 1..stack.len() {
                            self.writer.end_dir().map_err(nar_io)?;
                            self.writer.end_entry().map_err(nar_io)?;
                        }
                        self.writer.end_dir().map_err(nar_io)?;
                        Ok(Step::Ended)
                    }
                }
            }
            TreeEntryKind::Directory(dir) => {
                self.require_no_open_file()?;
                self.open_node(dir.path.as_deref(), true)?;
                self.writer.dir().map_err(nar_io)?;
                Ok(Step::Continue)
            }
            TreeEntryKind::Symlink(sym) => {
                self.require_no_open_file()?;
                let target = sym
                    .target
                    .as_deref()
                    .filter(|t| !t.is_empty() && !t.contains(&0))
                    .ok_or_else(|| {
                        ConnectError::invalid_argument("symlink has empty or NUL target")
                    })?;
                self.open_node(sym.path.as_deref(), false)?;
                self.writer.symlink(target).map_err(nar_io)?;
                if self.in_dir() {
                    self.writer.end_entry().map_err(nar_io)?;
                }
                Ok(Step::Continue)
            }
            TreeEntryKind::File(file) => {
                self.require_no_open_file()?;
                let size = file
                    .size_bytes
                    .ok_or_else(|| ConnectError::invalid_argument("file missing size_bytes"))?;
                let executable = file.executable.unwrap_or(false);
                self.open_node(file.path.as_deref(), false)?;
                self.writer
                    .begin_regular(executable, size)
                    .map_err(nar_io)?;
                if size == 0 {
                    self.close_file(0)?;
                } else {
                    self.open_file = Some(OpenFile {
                        total: size,
                        remaining: size,
                    });
                }
                Ok(Step::Continue)
            }
        }
    }

    fn require_no_open_file(&self) -> Result<(), ConnectError> {
        if self.open_file.is_some() {
            return Err(ConnectError::invalid_argument(
                "file ended before declared size_bytes",
            ));
        }
        Ok(())
    }

    fn open_node(&mut self, rel: Option<&[u8]>, is_dir: bool) -> Result<(), ConnectError> {
        let Some(rel) = rel else {
            if !matches!(self.root, RootState::Empty) {
                return Err(ConnectError::invalid_argument("duplicate root entry"));
            }
            self.root = if is_dir {
                RootState::Dir(vec![DirFrame {
                    name: Vec::new(),
                    last_child: Vec::new(),
                }])
            } else {
                RootState::Leaf
            };
            return Ok(());
        };
        let RootState::Dir(stack) = &mut self.root else {
            return Err(ConnectError::invalid_argument(
                "child entry without a root directory",
            ));
        };
        let (parents, leaf) = match rel.iter().rposition(|&b| b == b'/') {
            Some(pos) => (Some(&rel[..pos]), &rel[pos + 1..]),
            None => (None, rel),
        };
        if !valid_component(leaf) {
            return Err(ConnectError::invalid_argument(
                "invalid path component in TreeEntry",
            ));
        }
        let mut depth = 0usize;
        if let Some(parents) = parents {
            for want in parents.split(|&b| b == b'/') {
                if !valid_component(want) {
                    return Err(ConnectError::invalid_argument(
                        "invalid path component in TreeEntry",
                    ));
                }
                let Some(frame) = stack.get(depth + 1) else {
                    return Err(ConnectError::invalid_argument(
                        "entry appeared before its parent directory",
                    ));
                };
                if frame.name.as_slice() != want {
                    return Err(ConnectError::invalid_argument(
                        "entries are not in canonical pre-order",
                    ));
                }
                depth += 1;
            }
        }
        while stack.len() > depth + 1 {
            stack.pop();
            self.writer.end_dir().map_err(nar_io)?;
            self.writer.end_entry().map_err(nar_io)?;
        }
        let parent = &mut stack[depth];
        if !parent.last_child.is_empty() && parent.last_child.as_slice() >= leaf {
            return Err(ConnectError::invalid_argument(
                "directory entries are not strictly sorted by byte name",
            ));
        }
        parent.last_child.clear();
        parent.last_child.extend_from_slice(leaf);
        if is_dir {
            stack.push(DirFrame {
                name: leaf.to_vec(),
                last_child: Vec::new(),
            });
        }
        self.writer.entry(leaf).map_err(nar_io)
    }

    fn flush(mut self) -> Result<(), ConnectError> {
        self.writer.flush().map_err(nar_io)
    }
}

fn nar_io(err: io::Error) -> ConnectError {
    ConnectError::internal(format!("writing NAR spool: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use iets_core::remote::rpc::store_proto::{DirectoryEntry, FileEntry};
    use iets_store::hash::hash_bytes;
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn entry(kind: TreeEntryKind) -> TreeEntry {
        TreeEntry { entry: Some(kind) }
    }

    #[test]
    #[cfg(unix)]
    fn nar_builder_matches_dump_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tree");
        fs::create_dir_all(root.join("a/sub")).unwrap();
        fs::create_dir(root.join("empty-dir")).unwrap();
        fs::write(root.join("a/sub/eight"), b"12345678").unwrap();
        fs::write(root.join("a/run"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(root.join("a/run"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("empty"), b"").unwrap();
        symlink("a/run", root.join("link")).unwrap();

        let mut expected = Vec::new();
        nar::dump_path(&root, &mut expected, &mut |_, _| true).unwrap();

        let mut frames = Vec::new();
        stream_path_tree(1, &root, |frame| {
            frames.push(frame);
            Ok(())
        })
        .unwrap();

        let mut spool = HashingSpool::new();
        let mut builder = NarBuilder::new(&mut spool).unwrap();
        let mut ended = false;
        for frame in frames {
            for e in frame.entries {
                if matches!(builder.push(e).unwrap(), Step::Ended) {
                    ended = true;
                }
            }
        }
        assert!(ended);
        builder.flush().unwrap();
        let (mut file, hash, size) = spool.finish();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut got = Vec::new();
        file.read_to_end(&mut got).unwrap();
        assert_eq!(got, expected);
        assert_eq!(size, expected.len() as u64);
        assert_eq!(hash, hash_bytes(HashAlgo::Sha256, &expected));
    }

    #[test]
    fn nar_builder_rejects_unsorted_and_dotdot() {
        let mut out = Vec::new();
        let mut b = NarBuilder::new(&mut out).unwrap();
        b.push(entry(TreeEntryKind::Directory(DirectoryEntry {
            path: None,
        })))
        .unwrap();
        b.push(entry(TreeEntryKind::File(FileEntry {
            path: Some(Bytes::from_static(b"b")),
            executable: Some(false),
            size_bytes: Some(0),
        })))
        .unwrap();
        assert!(
            b.push(entry(TreeEntryKind::File(FileEntry {
                path: Some(Bytes::from_static(b"a")),
                executable: Some(false),
                size_bytes: Some(0),
            })))
            .is_err()
        );

        let mut out2 = Vec::new();
        let mut b2 = NarBuilder::new(&mut out2).unwrap();
        b2.push(entry(TreeEntryKind::Directory(DirectoryEntry {
            path: None,
        })))
        .unwrap();
        for bad in [&b"../x"[..], b"/abs", b"a//b"] {
            assert!(
                b2.push(entry(TreeEntryKind::File(FileEntry {
                    path: Some(Bytes::copy_from_slice(bad)),
                    executable: Some(false),
                    size_bytes: Some(0),
                })))
                .is_err()
            );
        }
    }

    #[test]
    fn stream_nar_tree_roundtrips_and_aborts_on_error() {
        let mut raw = Vec::new();
        nar::dump_string(b"hello-nar", &mut raw).unwrap();
        let len = raw.len() as u64;

        let mut entries = Vec::new();
        let ok = stream_nar_tree(7, &mut raw.as_slice(), len, |frame| {
            assert_eq!(frame.handle, Some(7));
            entries.extend(frame.entries);
            Ok(())
        })
        .unwrap();
        assert!(ok);
        let mut rebuilt = Vec::new();
        let mut b = NarBuilder::new(&mut rebuilt).unwrap();
        let mut ended = false;
        for e in entries {
            if matches!(b.push(e).unwrap(), Step::Ended) {
                ended = true;
            }
        }
        b.flush().unwrap();
        assert!(ended);
        assert_eq!(rebuilt, raw);

        // Truncated input and wrong expected nar_size both emit TreeAbort.
        for (slice, expect_len) in [(&raw[..raw.len() - 4], len), (raw.as_slice(), len + 8)] {
            let mut tail = None;
            let mut r = slice;
            let ok = stream_nar_tree(8, &mut r, expect_len, |frame| {
                if let Some(last) = frame.entries.into_iter().last() {
                    tail = last.entry;
                }
                Ok(())
            })
            .unwrap();
            assert!(!ok);
            assert!(matches!(tail, Some(TreeEntryKind::Abort(_))));
        }
    }
}
