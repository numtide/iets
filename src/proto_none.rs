//! WASI stub for `crate::proto`. Exposes `OutputFormat` so CLI parsing stays
//! platform-neutral; execution returns a usage error from `crate::api::proto`.

use std::str::FromStr;

/// Run metadata for a `StreamHeader`; carried so CLI code stays
/// platform-neutral.
#[derive(Clone, Debug, Default)]
pub struct StreamMeta {
    pub eval_options_fingerprint: Vec<u8>,
    pub source_root: Vec<u8>,
}

/// Output wire format for instantiation commands (`eval-jobs`, `plumbing resolve`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputFormat {
    /// Default command JSON output (`--format json`).
    #[default]
    Json,
    /// Varint length-delimited binary `iets.eval.v1.EvalEvent` records.
    Proto,
    /// Lossless Proto3 JSON lines (`iets.eval.v1.EvalEvent`), one per line.
    ProtoJson,
}

impl OutputFormat {
    pub fn parse(value: &str) -> Option<Self> {
        value.parse().ok()
    }
}

impl FromStr for OutputFormat {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "json" => Ok(Self::Json),
            "proto" => Ok(Self::Proto),
            "proto-json" => Ok(Self::ProtoJson),
            _ => Err(()),
        }
    }
}
