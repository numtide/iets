//! Typed Protobuf + ConnectRPC + Buffa lowering, streaming, and remote
//! submission for ATerm-less instantiation (`iets.eval.v1`).

use std::str::FromStr;

pub mod client;
pub mod lower;
pub mod pb;
pub mod stream;

pub use stream::StreamMeta;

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
