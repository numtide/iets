//! What the standard library lacks, with a safe face: areas of memory, faults, a host in the same process, SHA-256.

pub mod below;
pub mod cache;
#[cfg(not(target_os = "macos"))]
pub mod copy;
pub mod fault;
pub mod files;
#[cfg(not(target_os = "macos"))]
mod futex;
pub mod host;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
pub mod near;
pub mod park;
pub mod pool;
pub mod program;
pub mod sha256;
pub mod stack;
pub mod vm;

#[cfg(target_os = "macos")]
use macos::futex;
#[cfg(target_os = "macos")]
pub use macos::{copy, cxx, near};
