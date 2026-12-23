//! Deterministic `builtins.wasm` (`nix_eval_v1` ABI) backed by Wasmtime.

#[cfg(not(target_os = "wasi"))]
mod cbor;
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

use super::Registry;
#[cfg(target_os = "wasi")]
use crate::eval::{ErrorKind, bail};
use crate::eval::{EvalResult, Evaluator, Pos};
use crate::runtime::Word;

/// `builtins.wasm` only, never a global: nixpkgs reads `wasm` from a `with`
/// scope (`with ocamlPackages; [ wasm ]`), which a global would shadow.
pub fn register(r: &mut Registry) {
    r.op("__wasm", 2, wasm);
}

#[cfg(not(target_os = "wasi"))]
fn wasm(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    runtime::wasm_builtin(ev, args, pos)
}

#[cfg(target_os = "wasi")]
fn wasm(_ev: &mut Evaluator, _args: &[Word], pos: Pos) -> EvalResult<Word> {
    bail!(
        ErrorKind::Unsupported,
        pos,
        "builtins.wasm is not supported on wasm32-wasi builds"
    )
}
