//! Deterministic `builtins.wasm` using the `ValueId` handle ABI without WASI.

#[cfg(not(target_os = "wasi"))]
pub mod cbor;
#[cfg(not(target_os = "wasi"))]
mod fifo;
#[cfg(not(target_os = "wasi"))]
mod memo;
#[cfg(not(target_os = "wasi"))]
mod runtime;

#[cfg(not(target_os = "wasi"))]
pub(crate) use memo::WasmMemo;
#[cfg(not(target_os = "wasi"))]
pub use memo::WasmStats;
#[cfg(not(target_os = "wasi"))]
pub(crate) use runtime::WasmRuntime;
#[cfg(not(target_os = "wasi"))]
use runtime::wasm_builtin;

use super::Registry;
#[cfg(target_os = "wasi")]
use crate::eval::{ErrorKind, EvalResult, Evaluator, Pos, bail};
#[cfg(target_os = "wasi")]
use crate::runtime::Word;

pub fn register(r: &mut Registry) {
    r.op("__wasm", 2, wasm_builtin);
}

#[cfg(target_os = "wasi")]
fn wasm_builtin(ev: &mut Evaluator, _args: &[Word], pos: Pos) -> EvalResult<Word> {
    ev.trace().mark_uncacheable();
    bail!(
        ErrorKind::Unsupported,
        pos,
        "builtins.wasm is not available in this build"
    )
}
