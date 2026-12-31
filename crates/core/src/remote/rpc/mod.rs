//! ConnectRPC `StoreService` (`nix.store.v1`) and `BuildService`
//! (`nix.build.v1`) backend and shared HTTP/2 transport.

use std::future::Future;
use std::time::Duration;

use connectrpc::ConnectError;
use tokio::runtime::Runtime;
use tokio::time::timeout;

use crate::error::{Error, Result};
use crate::jobs::lower::MAX_FRAME_BYTES;

mod backend;
mod build;
mod config;
mod restore;
mod store;
pub(crate) mod transport;

pub use crate::jobs::lower::{build_proto, store_proto};
pub use backend::open;
pub use config::RpcConfig;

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
