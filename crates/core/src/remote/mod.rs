//! Remote builds: the upload plan, the Nix worker-protocol client and the
//! `grpc://` client for nix-grpc-store.

pub mod closure;
pub mod copy;
pub mod event;
#[cfg_attr(target_os = "wasi", path = "grpc_none.rs")]
pub mod grpc;
pub mod plan;
#[cfg(not(target_os = "wasi"))]
pub(crate) mod rpc;
pub mod worker;
