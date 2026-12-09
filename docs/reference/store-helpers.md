# External store helpers (`iets-store-<scheme>`)

External helpers let remote builders and binary caches plug into `iets` without
patching `iets` or linking shared libraries, following `git-remote-<scheme>`.

## Discovery

For any builder, store, or `fetchClosure` URI `<scheme>://...` outside the
built-in transports (`daemon`, `auto`, `unix`, `local`, `ssh`, `ssh-ng`,
`http`, `https`, `file`, `grpc`, `grpcs`), `iets` validates `<scheme>` as
lowercase ASCII `[a-z][a-z0-9+-]*` of at most 64 bytes and looks up
`iets-store-<scheme>` in absolute `PATH` directories (relative `PATH` entries
are skipped).

- Invalid schemes fail closed immediately (`invalid store scheme '...'`).
- Missing helpers fail with an error naming `iets-store-<scheme>`.

## Startup and transport

`iets` spawns the helper with no URI in its `argv`, so the helper's process
listing never shows one: the full URI arrives privately in
`HelloRequest.store_uri`. A URI given to `iets` itself as `--builder` is in
`iets`'s own `argv`, so keep one that holds credentials in the `builder`
setting instead. `iets` closes the helper's `stdin`, pipes `stdout` for a
single readiness line (draining and discarding any later `stdout` output), and
drains `stderr` into a bounded diagnostic buffer.

- On Unix, `iets` creates a private `0700` directory and passes a socket path
  in `IETS_STORE_HELPER_SOCKET`. The helper binds a Unix domain socket there
  and writes one flushed line on `stdout`:

  ```text
  iets-store-helper/1 unix:<socket-path>
  ```

  `iets` rejects any announced path that does not match `IETS_STORE_HELPER_SOCKET`.
- On non-Unix platforms (not WASI), `iets` passes a per-session random token in
  `IETS_STORE_HELPER_TOKEN`; the helper binds `127.0.0.1:0` and announces
  `iets-store-helper/1 tcp://127.0.0.1:<port>`. Every RPC then carries the
  token in the `x-iets-helper-token` gRPC metadata header, and the helper
  must reject a request without it, or with any other value, as
  `UNAUTHENTICATED`: any local process can reach a loopback port.

After the readiness line, `iets` connects with HTTP/2 gRPC (`tonic`) and speaks
`iets.store.helper.v1.StoreHelper` from `proto/iets_store_helper.proto`.

Diagnostics show the URI as `<scheme>://<host>`, since any other part of it
(userinfo, path, query, fragment) may be a credential. Wherever the helper
repeats the full URI, in an RPC error, its `stderr`, a build's failure reason,
log lines or a `GetBuildLog` stream, `iets` shows that form instead. A
`builtins.fetchClosure` from a URI with any such part is not cached.

## Handshake and capabilities

Every session starts with `Hello(HelloRequest)` (carrying `store_uri` and
allowlisted non-secret build options) and `HelloResponse`.

- Protocol version mismatches fail closed.
- `iets` offers 16 MiB per gRPC message. `HelloResponse.max_frame_bytes` of 0
  keeps that, a larger value is lowered to it, and a nonzero value below 4 KiB
  fails the handshake. `iets` enforces the negotiated cap in `tonic` before
  decoding.
- `HelloResponse.trusted` is informational only and never relaxes local hash or
  signature verification.

| capability | meaning |
|---|---|
| `CAPABILITY_BUILD` | Accepts `BuildBatch` RPCs. |
| `CAPABILITY_SUBSTITUTE` | Realizes missing paths on `QueryMissing(substitute=true)` and serves `FetchOutputs`. |
| `CAPABILITY_LOG` | Serves `GetBuildLog` streams. |
| `CAPABILITY_LOCAL_PATH_HANDOFF` | Accepts unfiltered disk paths in `UploadItemStart.local_path` (helper must verify `nar_hash` and `nar_size`). |
| `CAPABILITY_MATERIALIZED_FETCH` | May answer `FetchOutputs` with `FetchMaterialized` as a direct child of `dest_dir`. |

## RPCs and invariants

- `QueryMissing`: batch valid/missing lookup, split over as many requests as
  the negotiated message size needs. With `substitute=true`, the helper
  realizes missing paths before returning them in `valid_paths`.
- `QueryPathInfo`: batch NAR hash (32 raw bytes), size, references, deriver,
  signatures, and CA string, split over requests as `QueryMissing` is. The
  helper server-streams one `PathInfoEntry` per requested path, each its own
  message, so only an entry itself has to fit the negotiated message size.
- `UploadObjects(stream UploadChunk)`: client-streaming upload. `nar_hash` and
  `nar_size` describe each object's NAR, for a `.drv` the NAR of its ATerm as
  one regular file, and the helper verifies the payload against both. `.drv`
  payloads are always raw ATerm bytes; source and closure payloads are raw NAR
  bytes (or `local_path` with `LOCAL_PATH_HANDOFF`, unless the path would not
  fit the header's message: then the NAR streams). Each `UploadItemStart`,
  references included, fits one message: `iets` refuses an upload with a
  larger one before sending any of it.
- `BuildBatch(stream BuildBatchRequest)`: `BuildOptions`, then the targets in
  `BuildTargets` messages packed to the negotiated message size, so a batch of
  any size fits. Targets name derivations by store path only: each one and
  its closure is valid in the helper's store by then (`iets` uploads the
  missing ones with `UploadObjects` first), so the helper reads them there.
  A `drv_path` whose outputs overflow one message repeats in the next; build
  the union. Once the client half-closes, the helper server-streams
  `BuildStarted`, `BuildPhase`, `BuildLogLine`, `BuildProgress`,
  `BuildOutput`, `BuildStatus` (one per target, and none for any other
  `drv_path`), and `BuildBatchDone`. Static output paths are checked against
  the derivation.
- `FetchOutputs`: paths split over requests as `QueryMissing` is. Each
  request's stream answers in strict request order (`path_index` `0..N-1`),
  contiguously per index, ending with `eof=true` (or one `FetchMaterialized`
  naming a direct child of `dest_dir`, a private `0700` directory on Unix)
  before `FetchDone(ok=true)`. `iets` verifies `nar_size` and `nar_hash` and
  restores canonically via NAR; fetching into a directory, it moves the paths
  into place, all or none, only once every stream ended with
  `FetchDone(ok=true)`. A staging directory whose path is not UTF-8 is never
  offered, nor one that leaves a path no room in its request: those NARs
  stream instead.
- `GetBuildLog`: server-streams raw build log bytes by `.drv` or output path
  (`NOT_FOUND` reports no log available).
- Cancellation and `Shutdown`: cancellation uses native gRPC stream
  cancellation (HTTP/2 `RST_STREAM`). `Shutdown` runs with a 200 ms deadline,
  followed by bounded reaping so no child process lingers.

## Implementing a backend as a helper

Any remote store protocol (such as a custom binary cache or an external
`nix-grpc-store` adapter under `custom://...`) can ship as a standalone
`iets-store-custom` binary on `PATH` compiled against
`proto/iets_store_helper.proto`. See `examples/iets-store-mock.rs`.
