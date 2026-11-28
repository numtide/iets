//! External store helpers on WASI: URLs still parse, and anything that would
//! spawn a helper fails.

#[path = "external/config.rs"]
mod config;

pub use config::{ExternalConfig, external_scheme, helper_binary_name, redact_uri};

use std::io::Write;

use crate::build::backend::Backend;
use crate::error::{Error, Result};
use crate::remote::worker::Options;
use crate::store::narinfo::NarInfo;
use crate::store::path::StorePath;

fn unavailable() -> Error {
    Error::Usage("external store helpers are unavailable on this platform".into())
}

pub fn open(cfg: &ExternalConfig, _options: &Options) -> Result<Box<dyn Backend>> {
    Err(Error::Usage(format!(
        "cannot open '{}': this platform cannot spawn store helper processes",
        cfg.redacted_url()
    )))
}

pub fn walk_substituter_narinfo(_cfg: &ExternalConfig, _root: &StorePath) -> Result<Vec<NarInfo>> {
    Err(unavailable())
}

/// The sessions a copy keeps open to external substituters; none here.
#[derive(Default)]
pub struct Substituters;

impl Substituters {
    pub fn fetch_nar(
        &self,
        _store_uri: &str,
        _info: &NarInfo,
        _dest: &mut dyn Write,
    ) -> Result<u64> {
        Err(unavailable())
    }
}
