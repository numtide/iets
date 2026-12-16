# `builtins.wasm`

`builtins.wasm` runs a deterministic `wasm32` module during Nix evaluation with
the `nix_eval_v1` host interface.

## Calling convention

Pass an attribute set with `path` and `function`, followed by the argument
value.

```nix
builtins.wasm {
  path = ./plugin.wasm;
  function = "transform";
} arg
```

| attribute | type | notes |
|---|---|---|
| `path` | path or coercible string | Compiled binary `.wasm` module. Required. |
| `function` | non-empty string without string context | Exported `(i32) -> ()` entry point. Required. |

Before the evaluator instantiates the module, it forces `arg` recursively and
encodes `arg` into deterministic CBOR. Passing a Nix function in `arg` raises a
type error. The evaluator binds Nix path values inside `arg` as scoped read-only
file system roots without copying them to the Nix store. Strings, including
store path strings with string context such as `"${src}"`, stay strings and do
not receive path handles; pass a path value (for example `/. + src`) when the
module should read a fetched store object.

## Determinism and resource limits

Every call runs in a fresh Wasmtime instance with a fixed deterministic
configuration.

- Cranelift canonicalizes IEEE-754 NaN bit patterns. The enabled Wasm features
  are the deterministic Wasm 2.0 baseline: Wasm 1.0 plus sign-extension,
  non-trapping float-to-int, multi-value, bulk memory, `reference-types`, and
  fixed-width `simd128`. `relaxed-simd`, `threads`, `memory64`, `multi-memory`,
  `function-references`, `gc`, `exceptions`, `tail-call`, `extended-const`, and
  `wide-arithmetic` are disabled.
- The linker rejects modules that import from `wasi_snapshot_preview1`,
  `wasi:*`, or any namespace other than `nix_eval_v1`.
- The host rejects shared linear memory. Every module must export a single
  linear memory named `memory`.
- Calls run on Wasmtime's pooling allocator with copy-on-write memory
  initialization. They fall back to an on-demand engine when all pool slots are
  busy. When caching is enabled, Wasmtime persists compiled modules under
  `<cache_root>/wasmtime` (see [How caching works](../explanation/caching.md)).

Fixed per-call limits apply regardless of host RAM.

| resource | limit | behavior on overflow |
|---|---|---|
| Linear memory | 512 MiB (8,192 pages) | `memory.grow` past 512 MiB or the declared maximum returns `-1`. Host OOM below 512 MiB aborts uncatchably. |
| Table elements | 100,000 | Uncatchable evaluation error (total across all tables). `table.grow` past a smaller declared maximum returns `-1`. |
| Input CBOR payload | 64 MiB | Uncatchable evaluation error. |
| Output CBOR payload | 64 MiB | `output_ok` traps as an uncatchable error. |
| CBOR items (input or output) | 4,000,000 | Uncatchable evaluation error. |
| CBOR nesting depth | 256 levels | Catchable `throw` on input. Uncatchable error on output decode. |
| Single `fs_read` or `fs_read_dir` | 64 MiB | Returns `ERR_LIMIT_EXCEEDED`. |
| Relative path (`fs_*` and tag `40000`) | 4,096 bytes | `fs_*` returns `ERR_LIMIT_EXCEEDED`. Output tag `40000` traps uncatchably. |
| Error or warning message | 1 MiB per message (1,000 warnings or 4 MiB total) | Truncated on a UTF-8 code-point boundary; invalid UTF-8 becomes `U+FFFD`. Traps past the warning cap. |
| Execution time | 60 s of wall-clock time, without compiling the module | Aborts uncatchably; also interrupts promptly on parallel-evaluation cancellation. |

On `wasm32-wasi` builds, `iets` registers `builtins.wasm` and returns an
unsupported error when you call it.

## Guest exports

| export | signature | required | notes |
|---|---|---|---|
| `memory` | linear memory | yes | Guest address space for host transfers. |
| `<function>` | `(arg_len: i32) -> ()` | yes | Named by `function`. Must call `output_ok`, `output_throw`, or `output_abort`. |
| `nix_init` | `() -> ()` | no | Runs once after instantiation and before `<function>`. |

The host never calls back into a guest allocator.

## Host interface (`nix_eval_v1`)

All nine host imports live in module `"nix_eval_v1"`. The host checks every
guest `(ptr, len)` against the current byte length of `memory` with
overflow-safe arithmetic before returning any error code. Out-of-bounds pointers
trap immediately as uncatchable errors.

| import | signature | behavior |
|---|---|---|
| `input_read` | `(dst_ptr: i32, offset: i32, len: i32) -> i32` | Copy `[offset..offset+len]` of the input CBOR into `dst_ptr`. Return `0` or `ERR_OUT_OF_RANGE`. |
| `transfer_take` | `(dst_ptr: i32, offset: i32, len: i32) -> i32` | Copy `[offset..offset+len]` from the host's staged overflow buffer. Return `0` or `ERR_OUT_OF_RANGE`. |
| `output_ok` | `(ptr: i32, len: i32) -> !` | Terminate immediately and return the output CBOR Nix value (decoded directly from guest memory without copying). |
| `output_throw` | `(ptr: i32, len: i32) -> !` | Terminate immediately with a `throw` error that `builtins.tryEval` can catch. |
| `output_abort` | `(ptr: i32, len: i32) -> !` | Terminate immediately with an uncatchable `abort` error. |
| `warn` | `(ptr: i32, len: i32) -> ()` | Append a warning message. The host emits warnings after the call and replays them on memo hits. |
| `fs_stat` | `(root: i32, path_ptr: i32, path_len: i32) -> i32` | Run `lstat` relative to bound `root`. Return `0` missing, `1` regular, `2` directory, `3` symlink, `4` other, or a negative error code. |
| `fs_read` | `(root: i32, path_ptr: i32, path_len: i32, buf_ptr: i32, buf_len: i32) -> i64` | Read a regular file and return its length `n` in bytes. The host writes the bytes to `buf_ptr` if `n <= buf_len`. Otherwise it writes nothing and stages them for `transfer_take`. Every call replaces or clears any previously staged buffer, including on error. Return a negative error code on a semantic failure. |
| `fs_read_dir` | `(root: i32, path_ptr: i32, path_len: i32, buf_ptr: i32, buf_len: i32) -> i64` | List a directory as canonical CBOR `{ name: type_code }` and return the length `n` of that CBOR in bytes. Delivery works as for `fs_read`. Return a negative error code on a semantic failure. |

A file system import resolves the symlinks of its path before it reads. One that
leads out of the root denies the read with `ERR_ACCESS_DENIED`. The read then
goes along the path it resolved. In a pure or restricted evaluation it starts at
the allowed directory or store path that holds the root, otherwise at the root.
On Unix no component from there on is followed as a symlink (using `openat2` on
Linux when available). On Windows the host holds the root open, so that nothing
can replace it, and what a read opens must lie below it.

Unexpected host file system errors (such as `EIO`, OS permission errors,
symlink loops, or a symlink changing mid-call) trap immediately as uncatchable
evaluation errors and are never cached, so a guest cannot branch on them and
return a different Nix value.

### Error codes

| code | name | meaning |
|---|---|---|
| `0` | `OK` | Operation succeeded |
| `-1` | `ERR_NOT_FOUND` | Path does not exist (including beneath a non-directory ancestor) |
| `-2` | `ERR_NOT_FILE` | Path exists and is not a regular file |
| `-3` | `ERR_NOT_DIR` | Path exists and is not a directory |
| `-4` | `ERR_ACCESS_DENIED` | Denied by symlink containment, pure evaluation, or restricted evaluation |
| `-5` | `ERR_INVALID_PATH` | Non-UTF-8, NUL byte, leading `/`, empty segment, `.`, `..`, or a segment containing `\` or `:` |
| `-6` | `ERR_INVALID_HANDLE` | Unknown root handle |
| `-7` | `ERR_LIMIT_EXCEEDED` | File, directory listing, path, or transfer exceeds its limit |
| `-8` | `ERR_OUT_OF_RANGE` | Offset or length exceeds buffer bounds |

## Canonical CBOR schema

Host-to-guest input uses deterministic CBOR with definite lengths, shortest
integers, shortest IEEE-754 floats, and canonical map key order. Guest-to-host
output decoding accepts any definite-length float width and key order, and
rejects indefinite lengths, duplicate map keys, unknown tags, NUL bytes in
strings, attribute names, or string context entries, and nesting past 256
levels.

| Nix type | CBOR representation |
|---|---|
| `null` | Simple value `null` (`0xf6`). |
| `bool` | Simple values `false` (`0xf4`) and `true` (`0xf5`). |
| `int` | Major type 0 or 1, `i64::MIN..=i64::MAX`. |
| `float` | IEEE-754 float (`f16`, `f32`, or `f64`). NaN canonicalizes to quiet NaN (`0xf97e00` on input, `0x7ff8000000000000` on output). |
| `string` (plain) | Major type 3 (`tstr`) if UTF-8, or major type 2 (`bstr`) if non-UTF-8. NUL bytes are forbidden. |
| `string` (with string context) | Tag `40001` wrapping `[content, [ctx, ...]]` with non-empty sorted unique string context entries. |
| `path` | Tag `40000` wrapping `[root_handle, rel_path]`. Input assigns 1-based handles in traversal order with `rel_path = ""`; output joins `rel_path` onto an input `root_handle`. Host paths never appear in CBOR. |
| `list` | Major type 4 definite-length array. |
| `set` | Major type 5 definite-length map with unique NUL-free keys. |

## Memoization, stats, and events

`nix_eval_v1` calls are pure, and every file system import records read-set
observations. The evaluator memoizes `output_ok` values, catchable
`output_throw` errors, and recorded warnings in memory and under
`<cache_root>/wasm-memo`. Each key hashes the build ID, store directory,
effective resource limits, module
bytes, function name, canonical CBOR argument, and bound root paths. Every hit
validates the recorded read set against the file system, including where each
root a read went through resolves, and skips Wasmtime initialization when
served from disk.

`--no-cache`, `IETS_CACHE=0`, and `cache = false` disable both
`<cache_root>/wasm-memo` and `<cache_root>/wasmtime` while leaving the
in-memory memo active. `IETS_STATS=1` prints a `wasm:` summary line.
`IETS_EVENTS=wasm` emits `wasm-call` JSON records.

## Reference C header (`nix_eval_v1.h`)

```c
#ifndef NIX_EVAL_V1_H
#define NIX_EVAL_V1_H

#include <stdint.h>

#define NIX_EVAL_V1_IMPORT(name) \
	__attribute__((import_module("nix_eval_v1"), import_name(#name)))

#ifdef __cplusplus
#define NIX_EVAL_V1_NORETURN __attribute__((noreturn))
#else
#define NIX_EVAL_V1_NORETURN _Noreturn
#endif

enum nix_eval_v1_err {
	NIX_OK                 =  0,
	NIX_ERR_NOT_FOUND      = -1,
	NIX_ERR_NOT_FILE       = -2,
	NIX_ERR_NOT_DIR        = -3,
	NIX_ERR_ACCESS_DENIED  = -4,
	NIX_ERR_INVALID_PATH   = -5,
	NIX_ERR_INVALID_HANDLE = -6,
	NIX_ERR_LIMIT_EXCEEDED = -7,
	NIX_ERR_OUT_OF_RANGE   = -8,
};

enum nix_eval_v1_file_type {
	NIX_FILE_MISSING   = 0,
	NIX_FILE_REGULAR   = 1,
	NIX_FILE_DIRECTORY = 2,
	NIX_FILE_SYMLINK   = 3,
	NIX_FILE_OTHER     = 4,
};

enum nix_eval_v1_cbor_tag {
	NIX_CBOR_TAG_PATH           = 40000,
	NIX_CBOR_TAG_STRING_CONTEXT = 40001,
};

#ifdef __cplusplus
extern "C" {
#endif

NIX_EVAL_V1_IMPORT(input_read)
int32_t nix_input_read(uint32_t dst_ptr, uint32_t offset, uint32_t len);

NIX_EVAL_V1_IMPORT(transfer_take)
int32_t nix_transfer_take(uint32_t dst_ptr, uint32_t offset, uint32_t len);

NIX_EVAL_V1_IMPORT(output_ok)
NIX_EVAL_V1_NORETURN void nix_output_ok(uint32_t ptr, uint32_t len);

NIX_EVAL_V1_IMPORT(output_throw)
NIX_EVAL_V1_NORETURN void nix_output_throw(uint32_t ptr, uint32_t len);

NIX_EVAL_V1_IMPORT(output_abort)
NIX_EVAL_V1_NORETURN void nix_output_abort(uint32_t ptr, uint32_t len);

NIX_EVAL_V1_IMPORT(warn)
void nix_warn(uint32_t ptr, uint32_t len);

NIX_EVAL_V1_IMPORT(fs_stat)
int32_t nix_fs_stat(uint32_t root, uint32_t path_ptr, uint32_t path_len);

NIX_EVAL_V1_IMPORT(fs_read)
int64_t nix_fs_read(uint32_t root, uint32_t path_ptr, uint32_t path_len,
	uint32_t buf_ptr, uint32_t buf_len);

NIX_EVAL_V1_IMPORT(fs_read_dir)
int64_t nix_fs_read_dir(uint32_t root, uint32_t path_ptr, uint32_t path_len,
	uint32_t buf_ptr, uint32_t buf_len);

#ifdef __cplusplus
}
#endif

#endif
```
