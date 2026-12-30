//! WASI stub for `eval-jobs --submit` (WASI preview 1 has no sockets or threads).

use std::fmt;

use super::Line;
use crate::error::{Error, Result};
use crate::eval::Evaluator;
use crate::trace::Obs;
use crate::trace::run::LazyTables;

pub type SettledFn = Box<dyn FnMut(Line) + Send>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunId([u8; 16]);

impl RunId {
    pub fn generate() -> Result<Self> {
        Err(unsupported())
    }

    pub fn to_hex(self) -> String {
        String::new()
    }

    pub fn parse_hex(_s: &str) -> Result<Self> {
        Err(unsupported())
    }
}

#[derive(Clone, Debug)]
pub struct SubmitEndpoint;

impl SubmitEndpoint {
    pub fn parse(_raw: &str) -> Result<Self> {
        Err(unsupported())
    }
}

impl fmt::Display for SubmitEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<unsupported>")
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SubmitStats {
    pub sources: u64,
    pub builds: u64,
    pub pruned: u64,
    pub targets: u64,
    pub errors: u64,
}

pub enum ReadSet {
    Complete(Vec<Obs>),
    Incomplete,
}

impl ReadSet {
    pub fn capture(_ev: &Evaluator, _keep_trace: bool) -> Self {
        Self::Incomplete
    }
}

pub struct Submitter;

impl Submitter {
    pub fn start(
        _ev: &Evaluator,
        _endpoint: SubmitEndpoint,
        _run_id: Option<RunId>,
        _on_settled: Option<SettledFn>,
    ) -> Result<Self> {
        Err(unsupported())
    }

    pub fn start_from_tables(
        _tables: LazyTables,
        _pure: bool,
        _restrict_eval: bool,
        _endpoint: SubmitEndpoint,
    ) -> Result<Self> {
        Err(unsupported())
    }

    pub fn push(&self, _line: Line) {}

    pub fn fatal(&self, _message: String) {}

    pub fn read_set(&self, _read_set: ReadSet) {}

    pub fn finish(self) -> Result<SubmitStats> {
        Err(unsupported())
    }
}

pub fn submit_run_end(
    _endpoint: &SubmitEndpoint,
    _run_id: RunId,
    _complete: bool,
    _fatal_error: Option<String>,
    _read_set: bool,
    _expected_part_count: u64,
) -> Result<()> {
    Err(unsupported())
}

fn unsupported() -> Error {
    Error::Unsupported("--submit is not supported on WASI".into())
}
