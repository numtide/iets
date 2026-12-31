//! ConnectRPC `StoreService` (`nix.store.v1`) and `BuildService`
//! (`nix.build.v1`) backend and shared HTTP/2 transport.

use std::future::Future;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use buffa::bytes::Bytes;
use connectrpc::ConnectError;
use tokio::runtime::Runtime;
use tokio::time::timeout;

use crate::error::{Error, Result};
use crate::jobs::lower::{self, ByteSlab, SourceWriter};
use crate::store::hash::{Hash, HashAlgo};
use crate::store::nar;
use crate::store::path::{IngestionMethod, StorePath};

mod backend;
mod build;
mod config;
mod restore;
mod store;
pub(crate) mod transport;

pub use crate::jobs::lower::{build_proto, store_proto};
pub use backend::open;
pub use config::RpcConfig;
pub use restore::valid_component;
pub use store::{
    decode_digest, decode_hash_algo, decode_method, format_content_address, format_signature,
    parse_content_address, parse_signature,
};
pub use transport::{
    H2_CONN_WINDOW_BYTES, H2_MAX_FRAME_BYTES, H2_STREAM_WINDOW_BYTES, ZSTD_LEVEL, read_bearer_token,
};

/// Maximum uncompressed ConnectRPC message size (16 MiB).
pub const MAX_FRAME_BYTES: usize = lower::MAX_FRAME_BYTES;
/// Maximum regular-file length sent inline in `ObjectHeader.inline_content`.
pub const INLINE_MAX_BYTES: usize = lower::INLINE_MAX_BYTES;

/// Decodes the raw 20-byte digest of `path`.
pub fn store_path_digest(path: &StorePath) -> Result<[u8; 20]> {
    lower::store_path_digest(path)
}

/// Encodes `path` as a `nix.store.v1.StorePath`.
pub fn encode_store_path(path: &StorePath) -> Result<store_proto::StorePath> {
    let digest = lower::store_path_digest(path)?;
    Ok(lower::store_path_with_digest(
        path,
        Bytes::copy_from_slice(&digest),
    ))
}

/// Decodes a `nix.store.v1.StorePath` from its digest and name fields.
pub fn decode_store_path(digest: Option<&[u8]>, name: Option<&str>) -> Result<StorePath> {
    lower::decode_store_path(digest, name)
}

/// Encodes an [`IngestionMethod`] as a `nix.store.v1.ContentAddressMethod`.
pub fn encode_method(method: IngestionMethod) -> store_proto::ContentAddressMethod {
    lower::encode_method(method)
}

/// Encodes a [`struct@Hash`] as a `nix.store.v1.Digest`.
pub fn encode_digest(hash: &Hash) -> store_proto::Digest {
    let algo = match hash.algo {
        HashAlgo::Md5 => store_proto::HashAlgorithm::HASH_ALGORITHM_MD5,
        HashAlgo::Sha1 => store_proto::HashAlgorithm::HASH_ALGORITHM_SHA1,
        HashAlgo::Sha256 => store_proto::HashAlgorithm::HASH_ALGORITHM_SHA256,
        HashAlgo::Sha512 => store_proto::HashAlgorithm::HASH_ALGORITHM_SHA512,
        HashAlgo::Blake3 => store_proto::HashAlgorithm::HASH_ALGORITHM_BLAKE3,
    };
    store_proto::Digest {
        algorithm: Some(algo.into()),
        value: Some(Bytes::copy_from_slice(hash.bytes())),
    }
}

/// Walks `path` in canonical NAR order and emits batched `TreeData` frames
/// ending in `TreeEnd` (or `TreeAbort` on a local read error). Returns `Err`
/// only when `send` itself fails.
pub fn stream_path_tree(
    handle: u32,
    path: &Path,
    send: impl FnMut(store_proto::TreeData) -> Result<()>,
) -> Result<()> {
    let mut slab = ByteSlab::default();
    let mut writer = SourceWriter::new(handle, &mut slab, send);
    match nar::visit_path(path, &mut writer, &mut |_, _| true) {
        Ok(()) => writer.finish(),
        Err(io_err) => {
            if let Some(t_err) = writer.transport_err.take() {
                return Err(t_err);
            }
            writer.abort(io_err.to_string())
        }
    }
}

/// Parses a NAR of exact length `nar_size` from `source` and emits batched
/// `TreeData` frames ending in `TreeEnd` (or `TreeAbort` on a read, parse, or
/// length-mismatch error) without unpacking to disk. Returns `Ok(true)` when
/// the full NAR was streamed cleanly, `Ok(false)` after emitting `TreeAbort`,
/// and `Err` only when `send` itself fails.
pub fn stream_nar_tree(
    handle: u32,
    source: &mut dyn Read,
    nar_size: u64,
    send: impl FnMut(store_proto::TreeData) -> Result<()>,
) -> Result<bool> {
    let mut slab = ByteSlab::default();
    let mut writer = SourceWriter::new(handle, &mut slab, send);
    let mut limited = source.take(nar_size);
    match nar::visit_nar(&mut limited, &mut writer) {
        Ok(consumed) if consumed == nar_size => writer.finish().map(|()| true),
        Ok(consumed) => writer
            .abort(format!(
                "NAR length {consumed} did not match expected {nar_size}"
            ))
            .map(|()| false),
        Err(io_err) => {
            if let Some(t_err) = writer.transport_err.take() {
                return Err(t_err);
            }
            writer.abort(io_err.to_string()).map(|()| false)
        }
    }
}

const REPLY_TIMEOUT: Duration = Duration::from_secs(120);
const SEND_QUEUE_CAPACITY: usize = 8;
const MAX_CONCURRENT_RPCS: usize = 8;
/// The lowest `max_frame_bytes` the protocol allows. Every batch fits in it.
const MIN_FRAME_BYTES: usize = 1024 * 1024;

fn rpc_err(role: &str, url: &str, rpc: &str, err: &ConnectError) -> Error {
    Error::Protocol(format!("{role} '{url}' {rpc} failed: {err}"))
}

fn timeout_err(role: &str, url: &str, rpc: &str) -> Error {
    Error::Protocol(format!(
        "{role} '{url}' {rpc} timed out after {}s",
        REPLY_TIMEOUT.as_secs()
    ))
}

/// The frame limit for a peer that advertises `max_frame_bytes`.
fn frame_limit(role: &str, url: &str, advertised: Option<u64>) -> Result<usize> {
    let Some(n) = advertised.filter(|&n| n > 0) else {
        return Ok(MAX_FRAME_BYTES);
    };
    let limit = usize::try_from(n).map_or(MAX_FRAME_BYTES, |n| n.min(MAX_FRAME_BYTES));
    if limit < MIN_FRAME_BYTES {
        return Err(Error::Protocol(format!(
            "{role} '{url}' has a max_frame_bytes of {n}, below the minimum of {MIN_FRAME_BYTES}"
        )));
    }
    Ok(limit)
}

/// Runs `fut` on `rt` under [`REPLY_TIMEOUT`], constructing the Tokio timer
/// inside the runtime context.
fn block_timeout<F: Future>(
    rt: &Runtime,
    role: &str,
    url: &str,
    rpc: &str,
    fut: F,
) -> Result<F::Output> {
    rt.block_on(async { timeout(REPLY_TIMEOUT, fut).await })
        .map_err(|_| timeout_err(role, url, rpc))
}
