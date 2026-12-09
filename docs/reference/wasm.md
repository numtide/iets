# `builtins.wasm`

`builtins.wasm` runs a WebAssembly module during Nix evaluation and returns a
Nix value. It implements the `ValueId` handle ABI, adds `read_dir`,
`path_exists`, `from_cbor`, and `to_cbor`, and forbids WASI imports.

## Calling convention

Pass an attribute set or a bare path, followed by the argument value:

```nix
builtins.wasm { path = ./plugin.wasm; function = "transform"; } arg
builtins.wasm { wat = "(module ...)"; function = "transform"; } arg
builtins.wasm ./plugin.wasm arg
```

| attribute | type | notes |
|---|---|---|
| `path` | path or coercible string | `.wasm` or `.wat` file. Mutually exclusive with `wat`. |
| `wat` | context-free string | Inline WAT source. Mutually exclusive with `path`. |
| `function` | context-free string | Required. Exported `(i32) -> i32` entry point. |
| `strict` | Boolean | Optional (default `false`). Forces the whole argument before running the module, so the memo keys on its canonical CBOR; an argument with no CBOR form, such as one holding a function, takes the lazy memo instead. |

A bare path means `{ path = <arg>; function = "main"; }`. The argument passes
as an unforced `ValueId`, and the returned `ValueId` is forced to weak head
normal form, matching Determinate Nix.

## Determinism

Every call runs under a fixed Wasmtime configuration:

- Cranelift canonicalizes IEEE-754 NaN bit patterns; relaxed SIMD and threads
  are disabled.
- Modules importing `wasi_snapshot_preview1` or `wasi:*` fail at link time.
- Calls use Wasmtime's pooling allocator and copy-on-write memory init. A
  call that finds every slot of the pool taken, as nested calls through
  `call_function` can, runs on an engine without the pool instead of waiting,
  and so does every call of a module too large for a slot, as on a host that
  cannot reserve the pool.
- Each call has fixed caps, whatever the host's RAM: 10,000,000,000 units of
  fuel (about one per Wasm operator, shared by the start function,
  `nix_wasm_init_v1`, the entry point and `nix_wasm_alloc`), 256 MiB of linear
  memory, 100,000 elements per table, 1 memory, 16 tables, 4,194,304
  `ValueId`s, and 256 MiB of strings, paths, lists, attribute sets and
  applications built for the guest, including what `from_cbor` decodes.
  Growing memory or a table past its cap traps; the other caps end the call
  with an evaluation error.
- With caching enabled, compiled modules persist under `<cache_root>/wasmtime`
  (`docs/explanation/caching.md`), except under `--cache-read-only`, and are
  shared across evaluators in one session.
- Helper fibers run `builtins.wasm` in parallel while pinned to their OS thread.

On `wasm32-wasi` builds, `builtins.wasm` is registered and fails as
unsupported when called.

## Guest exports

| export | signature | required | notes |
|---|---|---|---|
| `memory` | linear memory | yes | Guest address space for host reads and writes. |
| `<function>` | `(i32) -> i32` | yes | Named by `function`, or `"main"` for bare paths. |
| `nix_wasm_init_v1` | `() -> ()` | no | Called once before the entry point. |
| `nix_wasm_alloc` | `(size: i32, align: i32) -> i32` | no | Allocates aligned guest buffers for `get_attrset`, `read_file_v2`, and `to_cbor`. |

## Host ABI

All host imports live in module `env`. A `ValueId` is a non-zero `u32`; `0`
marks absence (such as a missing attribute from `get_attr`). `get_attr`,
`get_attrset`, `copy_attrset`, `copy_list`, `make_list`, `make_attrset`, and
`make_app` do not force element or attribute thunks.

### Handle functions

| function | signature | behavior |
|---|---|---|
| `panic` | `(ptr: i32, len: i32) -> ()` | Abort with `Wasm panic: <msg>`. |
| `warn` | `(ptr: i32, len: i32) -> ()` | Emit an evaluation warning. |
| `get_type` | `(id: i32) -> i32` | Force `id`: 1 int, 2 float, 3 bool, 4 string, 5 path, 6 null, 7 attrs, 8 list, 9 function. |
| `make_int` | `(n: i64) -> i32` | Construct a 64-bit signed integer. |
| `get_int` | `(id: i32) -> i64` | Force `id` and return an `i64`. |
| `make_float` | `(x: f64) -> i32` | Construct an `f64`. |
| `get_float` | `(id: i32) -> f64` | Force `id` and return an `f64` (coerces ints). |
| `make_bool` | `(b: i32) -> i32` | Construct a Boolean (`0` is false, non-zero is true). |
| `get_bool` | `(id: i32) -> i32` | Force `id` and return `0` or `1`. |
| `make_null` | `() -> i32` | Construct `null`. |
| `make_string` | `(ptr: i32, len: i32) -> i32` | Construct a NUL-free string from guest memory. |
| `copy_string` | `(id: i32, ptr: i32, max_len: i32) -> i32` | Copy string bytes into `ptr` if they fit `max_len`; return full byte length. |
| `make_path` | `(base_id: i32, ptr: i32, len: i32) -> i32` | Resolve a path relative to `base_id`. |
| `copy_path` | `(id: i32, ptr: i32, max_len: i32) -> i32` | Copy canonical path bytes if they fit `max_len`; return full byte length. |
| `make_list` | `(ptr: i32, len: i32) -> i32` | Build a list from `len` little-endian `ValueId`s without forcing them. |
| `copy_list` | `(id: i32, ptr: i32, max_len: i32) -> i32` | Copy element `ValueId`s without forcing them; return list length. |
| `make_attrset` | `(ptr: i32, len: i32) -> i32` | Build an attribute set from `len` packed `(name_ptr, name_len, value_id)` `u32` triples. |
| `get_attr` | `(id: i32, ptr: i32, len: i32) -> i32` | Look up one attribute without forcing siblings; returns `0` if absent. |
| `get_attrset` | `(id: i32, ptr: i32, len: i32) -> i64` | Pack `n: u32`, `n` `ValueId`s, and `n` NUL-terminated names in byte order into 4-byte-aligned `ptr` or `nix_wasm_alloc`; return `(size << 32) \| ptr`. |
| `copy_attrset` | `(id: i32, ptr: i32, max_len: i32) -> i32` | Deprecated attribute-set iterator kept for older modules. Returns the attribute count `n`, and when `n <= max_len`, a count of records, writes `n` 8-byte records at `ptr`: each the attribute's `ValueId`, then its name's length in bytes, both little-endian `u32`, in the byte order of names `get_attrset` gives. |
| `copy_attrname` | `(id: i32, idx: i32, ptr: i32, len: i32) -> ()` | Deprecated companion to `copy_attrset`: copies the name of attribute `idx` to `ptr`, where `len` must be its length in bytes, as its record gives it. |
| `call_function` | `(fun_id: i32, ptr: i32, len: i32) -> i32` | Call a Nix function or functor with `len` arguments. Catchable `throw` propagates to `builtins.tryEval`. |
| `make_app` | `(fun_id: i32, ptr: i32, len: i32) -> i32` | Build a lazy application chain without forcing `fun_id` or arguments. |
| `read_file` | `(path_id: i32, ptr: i32, len: i32) -> i32` | Read file bytes into `ptr` if they fit `len`; return full byte length. |
| `read_file_v2` | `(path_id: i32) -> i64` | Read file bytes into `nix_wasm_alloc` memory; return `(len << 32) \| ptr`. |

### Additive functions

| function | signature | behavior |
|---|---|---|
| `read_dir` | `(path_id: i32) -> i32` | List a directory with `builtins.readDir` entry types (`"regular"`, `"directory"`, `"symlink"`, `"unknown"`). |
| `path_exists` | `(path_id: i32) -> i32` | Check existence with `builtins.pathExists` semantics and pure-eval confinement; return `1` or `0` without listing parent directories. |
| `from_cbor` | `(ptr: i32, len: i32) -> i32` | Decode a Nix value tree from deterministic CBOR in one call. |
| `to_cbor` | `(val_id: i32, ptr: i32, len: i32) -> i64` | Force `val_id` and encode deterministic CBOR into `ptr` or `nix_wasm_alloc`; return `(size << 32) \| ptr`. |

## Canonical CBOR schema

`to_cbor` emits and `from_cbor` accepts RFC 8949 Section 4.2.1 deterministic
CBOR: definite lengths, shortest int and IEEE-754 float encodings, map keys in
the bytewise order of their encodings, and no trailing bytes. Keys are text, so
that order is by `(byte_len, bytes)`: the length comes first in the encoding.

| Nix type | CBOR representation |
|---|---|
| `int` | Major type 0 or 1, `i64::MIN..=i64::MAX`. |
| `float` | Shortest `f16`/`f32`/`f64`. NaN encodes as `0xf97e00`. |
| `bool` | Simple value `20` (false) or `21` (true). |
| `null` | Simple value `22`. |
| `string` (plain) | Major type 3 UTF-8 text, no NUL bytes. |
| `string` (with context) | Tag `40001` wrapping `[text, [ctx, ...]]`, the context non-empty, sorted and without repeats. |
| `path` | Tag `40000` wrapping an absolute, canonical, NUL-free UTF-8 string (no `.`, `..`, `//` or trailing `/`). |
| `list` | Major type 4 definite-length array. |
| `set` | Major type 5 definite-length map with unique UTF-8 keys. |
| `lambda` | Not serializable; `to_cbor` fails. |

Context strings in tag `40001` use Nix canonical syntax, where `<store>` is
the store directory (`NIX_STORE_DIR`, `/nix/store` by default):
`<store>/<hash>-<name>` (opaque path), `=<store>/<hash>-<name>.drv` (all
outputs), or `!<output>!<store>/<hash>-<name>.drv` (output, nestable).
Limits: depth 512, payload 64 MiB, and 1,000,000 Nix values counting the root
(a map key or a context entry is not one), for `to_cbor` and `from_cbor`
alike. `from_cbor` rejects any other encoding of a value, such as a float
wider than it needs, map keys out of order, a path that is not canonical, or
a context that is empty, unsorted or repeats an entry.
`to_cbor` fails on a string context `from_cbor` would not read back as the
same context, such as an output name that is empty or holds `!`, and on the
mark iets puts on the text of a path outside the store.

## Read-set tracking and memoization

Module loads, `read_file`, `read_file_v2`, `read_dir`, and `path_exists` go
through the tracked source accessor, so pure confinement, virtual store copies,
Git filters, and the tracing cache (`docs/explanation/caching.md`) record every
read and probe.

Pure calls returning CBOR-serializable values (up to 16 MiB) memoize in
memory and under `<cache_root>/wasm-memo` (`iets cache gc` sweeps expired
entries), unless an attribute in the result has a source position or the
result passes on a set from the argument, which the same set written in a
file would give positions. A call that uses `call_function`, `make_app` or
`warn`, meets a pure-confinement denial, reads or probes what no file on
disk vouches for (such as `builtins.toFile` text, a spooled input, or a
store path's absence), reads through a string with a derivation output in
its context, or makes 16 MiB of observations, or two of one file that
disagree, is not memoized:

- Already-forced arguments (or `strict = true`, which forces the whole
  argument first) key on `(module_hash, function, arg_cbor)`.
- Lazy arguments record accessed paths and leaf values (up to 128 entries per
  `(module_hash, function)`, 256 guards and 16 MiB of them per call) without
  forcing untouched siblings.
- A hit needs the evaluation to be allowed every path the call read, as a
  live read would, to hold each store path not on disk that the call read
  through, such as a copy `builtins.path` made, or that a path's context
  named, and the recorded file, directory, stat and link-resolution
  observations to hold (`trace::validate`); it replays them into the tracing
  read set.
- A lazy entry's reads are checked before its argument paths. Checking a path
  forces no value further than the call that made the entry did, and a path
  that fails to evaluate is a miss.

`--no-cache`, `IETS_CACHE=0`, and the `cache` setting keep the memo in memory
only. `--no-tracing-cache` and `--no-ir-cache` leave `wasm-memo` on. A
lookup that misses in `--cache-dir` reads `--cache-base-dir`'s `wasm-memo`,
which is never written, touched or discarded; an entry a hit there refreshes
goes to `--cache-dir`. `--cache-read-only` still reads both and hits, and
writes, touches, discards and sweeps neither.

## Diagnostics and events

`IETS_STATS=1` prints a `wasm:` summary line on stderr (calls, memory and disk
hits, misses, elapsed time). `IETS_EVENTS=wasm` emits one `wasm-call` JSON
event per call with `module`, `function`, `hit` (`"memory"`, `"disk"`,
`"miss"`, or `"error"` for a call that failed after its module loaded),
`duration_us`, and `at` (`docs/reference/events.md`).
