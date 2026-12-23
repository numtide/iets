//! The hash of a file tree in the NAR format.
//!
//! NOT DONE (team F).

use crate::error::Failed;
use crate::hash::Digest;
use crate::sys::FileKind;

#[derive(Debug)]
pub enum NarError {
    Io(std::io::Error),
    Unsupported,
    Failed,
}

/// Whether a file below the path is a part of the tree.
pub type Keep<'f> = dyn FnMut(&[u8], FileKind) -> Result<bool, Failed> + 'f;

pub fn nar_hash(_path: &[u8], _keep: &mut Keep) -> Result<Digest, NarError> {
    Err(NarError::Unsupported)
}
