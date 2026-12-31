# Builders and the wire

`iets build` sends a build somewhere. This page covers where, what it
sends, and the three protocols it speaks: the Nix worker protocol,
`grpc://`, and `connect+`. The first two carry NARs; `connect+` carries
typed file system entries and typed store derivations without NAR or ATerm
framing.

`iets build` evaluates in memory, works out the closure of the root
derivations, and sends only what the store lacks.
`docs/explanation/transports.md` says why and has the measured numbers, and
`docs/how-to/build-remotely.md` has the steps.

## The builder URL

```
--builder daemon
--builder unix:///path
--builder ssh-ng://[user@]host[?remote-program=CMD]
--builder grpc://host:port[?k=v&…]
--builder connect+http://host:port[?store=URL]
--builder connect+https://host[:port][?token-file=PATH&store=URL]
--builder connect+unix:///path[?token-file=PATH&store=URL]
```

Without the flag, the URL is the `builder` setting in your user
`iets.toml`, or nix.conf's `store` when that is unset
(`docs/reference/settings.md`). A classic `--store URL` or
`--option store URL` wins over both.

- `daemon`, `auto` and an empty value mean
  `/nix/var/nix/daemon-socket/socket`.
- `ssh-ng://` runs `ssh host nix-daemon --stdio` and talks over its stdio,
  as Nix's `ssh-ng` store does. It reads `NIX_SSHOPTS`.
- `grpc://` is a protocol of its own, described under "`grpc://`".
- `connect+` speaks ConnectRPC over HTTP/2 using `nix.store.v1.StoreService`
  and `nix.build.v1.BuildService`, described under "`connect+`".

Any other store URL is the usage error `unsupported builder 'URL':
expected daemon, unix:///path, ssh-ng://[user@]host, grpc://host:port or
connect+{http,https,unix}://...`.
In classic mode, iets falls back to the real nix.

## What iets sends

- **Every derivation the evaluation made**, as the exact ATerm it hashed.
  An input derivation the evaluation did not make came from a
  `/nix/store/*.drv`, reached through string context or `import`, and iets
  reads that file.
- **Every source the evaluation added**, dumped again from where the
  evaluation read it: a local tree with the entries a `filterSource`
  filter accepted, a fetched input, or a `builtins.toFile` text held in
  memory. After hashing, iets checks that the NAR still gives the planned
  store path. If the tree changed since evaluation, the build fails.
- **Sources the evaluation did not add** (under a derivation read from the
  store, or a path pinned with `builtins.storePath`) go to one
  `nix path-info --json` call. A path the local store has as a recursive
  sha256 source or a text file is read from `/nix/store`. Anything else,
  such as an input-addressed build output or a path that is not valid
  locally, is left to the daemon. Nix treats such an `inputSrcs` entry the
  same way: it must be valid or substitutable on the builder.

iets walks the closure once and reads nothing during the walk. It asks the
daemon which paths it has, then finds and hashes only the sources the daemon
lacks. Each path goes after every path it references. `iets plumbing plan`
prints the result of that walk (`docs/reference/plumbing.md`).

### The `DRV` form

```
iets build [--source STOREPATH=LOCAL]... DRV
```

`DRV` is a `.drv` store path, or a copy of one named `<hash>-<name>.drv`.
The root comes from that file, and its closure from `/nix/store`.
`--source STOREPATH=LOCAL` names the original local tree of an input
source.

## Transports

`iets build`, classic `nix-build` and `nix build` build the same way over
every transport. `nix-instantiate`, `nix-shell` and `print-dev-env` upload
the same way. `iets eval-jobs` uploads in batches while the walk runs.

| | worker protocol (`daemon`, `unix://`, `ssh-ng://`) | `grpc://` |
|---|---|---|
| a ready set | one `BuildPathsWithResults` | a `Want` on the `Schedule` stream and one `BuildDerivation` per derivation of the set's closure, `max-builds` in flight |
| build parallelism | the daemon's, `-j` through `SetOptions` | the client's, in flight, placed by the scheduler |
| log lines | attributed by the daemon's activity ids | by the call, which knows its derivation |
| output paths | `QueryDerivationOutputMap` | statically, from the derivations |
| out-links | the local daemon, the closure copied back first | the local daemon substitutes from its caches; the rest by `FetchNars` |

The stdout of classic mode is byte for byte the real nix's
(`tests/classic_*.rs`).

## The worker protocol

iets's client is written from the C++ source of Nix 2.36.0, with no Nix
library.

### Handshake

The same as Nix's `initConnection`: `WORKER_MAGIC_1`, iets's protocol
version (1.38), the daemon's version, a feature-set exchange at >= 1.38
(iets offers none), the obsolete CPU-affinity and reserve-space words, then the
daemon's `nix_version` and its trust flag, then one `STDERR_LAST`.
**iets refuses daemons below protocol 1.35.** No features are negotiated.

### `SetOptions`

Over `daemon` and `unix://`, iets sends the fields Nix's
`RemoteStore::setOptions` sends. `iets build` and classic mode take them
from nix.conf, `$NIX_CONFIG` and `--option`:

| Option | Value |
|:---|:---|
| keep-going | the setting; `iets build` also sets it with `--keep-going` or more than one root |
| max-jobs | the setting, or `-j`; unset or `auto` is the CPU count (0 would forbid local builds) |
| cores | the setting, or `--cores`; unset is 0, all of them |
| keep-failed, try-fallback, max-silent-time | the setting, else 0 |
| substitutes | the `substitute` setting, else on |
| build verbosity | `lvlVomit`, so builder output arrives as results attributed to their build activity |
| the override map | classic mode: every other store setting you set outside the system nix.conf (`docs/reference/settings.md`); `iets build`: empty |

iets's other commands (`eval-jobs`, `print-dev-env`) send the defaults of
this table and an empty override map.

Over `ssh-ng://`, iets sends no `SetOptions`, as Nix's `SSHStore` does
(ssh-store.cc). The remote daemon's own settings apply. nixbuild.net
rejects the op.

### Requests

1. **`QueryValidPaths`** on the roots, with the substitute flag off. When
   every root's wanted outputs have a static path (input-addressed or
   fixed), and the daemon holds every root, a second `QueryValidPaths`
   asks about those outputs. If the daemon holds them all, the root is
   built: iets skips steps 2 to 6 and reports the paths.
2. **`QueryValidPaths`** on the rest of the plan, top-down, with the
   substitute flag off. A daemon holds the closure of every path it holds,
   so a held derivation answers for everything under it. iets asks about
   the references of the missing roots in one call, then about whatever is
   still open in one last call. A warm daemon answers in one or two small
   calls; a cold one costs two more round trips than one call over the whole
   plan. Then, off the wire, iets finds and hashes the missing sources: what the evaluation
   read and the `--source` overrides first, then one
   `nix path-info --json` batch for the rest. The flake fetcher uses the
   same request with the substitute flag on, for a locked input missing
   from the eval store (`docs/reference/flakes.md`).
3. **`BuildPathsWithResults`** on the missing sources iets cannot produce
   (plain store paths, which the daemon substitutes), before any upload.
   The daemon rejects a path whose reference is not valid, so it must
   hold these before the derivations that name them. Skipped when there
   are none. A failed substitution ends the run with the daemon's message.
   `nix build` does the same for an `inputSrcs` entry it does not own.
4. **`AddMultipleToStore`** of the missing paths, in one framed stream, in
   plan order. Each entry is a `ValidPathInfo` in the 1.16 layout the
   daemon expects for this request, followed by the NAR: no deriver, the
   NAR hash and size of iets's own dump, registration time 0,
   `ultimate = false`, no signatures, and the content address, which the
   daemon computes again and checks:

   | Path | Content address |
   |:---|:---|
   | a source tree | `fixed:r:sha256:<nar hash>` |
   | a `builtins.toFile` path | `text:sha256:<flat hash>` plus references |
   | a `.drv` | `text:sha256:<sha256(aterm)>`, references = inputSrcs + inputDrvs |

   The daemon accepts a content-addressed path from an untrusted client,
   because it needs no signature.
5. **`BuildPathsWithResults`** in normal mode on `<root drv>!<out1,out2>`
   (`!*` without `--out`), the `DerivedPath` string that protocol >= 1.30
   reads, one entry per root in the same request. A failed status is that
   root's verdict. `--no-build` and `--dry-run` stop before this step. The
   substitution of step 3 still runs, or the derivations could not
   register.
6. **`QueryDerivationOutputMap`** for each root that built and has an
   output with no static path: its output paths.
7. **`NarFromPath`** for each wanted output with `--fetch-to DIR`,
   restored into `DIR`.

### Events and timings

A daemon's `STDERR_NEXT` is an unattributed log line. A
`STDERR_START_ACTIVITY` of type `actBuild` maps the activity id to its
derivation, and a build log result becomes a log line attributed through
that map. Under `internal-json`, or with a `json-log-path`, every activity
message also goes to the log (`docs/reference/errors.md`).

`--timings` prints one line per step on stderr: `plan`, `connect`, `query`,
`resolve` (finding and hashing the missing sources), `substitute` (only when
paths were left to the daemon), `add`, `build`, `outputs`, `fetch` (only with
`--fetch-to`), `link` (only with `-o`: copying the outputs into the local
store and adding the GC roots), and a `worker`
line with the round trips.

## `grpc://`

[nix-grpc-store](https://github.com/Mic92/nix-grpc-store) is a gRPC
service in front of a Nix store. iets speaks it directly, so
`--builder grpc://…` and `--store grpc://…` need no nix, no plugin and no
local store.

### URL parameters

`grpc://host:port?k=v&…` takes nix-grpc-store's own parameter names and
defaults:

| parameter | default | what it does |
|---|---|---|
| `system` | the `system` setting | `x-nix-system` on every call: which worker cluster the balancer routes to |
| `token-file` | none | file with a Keycloak/OIDC bearer token, re-read for every call. Needs TLS |
| `client-cert`, `client-key` | none | PEM client identity for mTLS. Both or neither |
| `ca-cert` | none | PEM CA trusted in addition to the usual roots (`NIX_SSL_CERT_FILE` in `docs/reference/settings.md`) |
| `insecure` | `false` | plaintext instead of TLS. Local testing only |
| `connect-timeout` | 30 | seconds the first call waits for the service |
| `reschedule-retries` | 8 | how often a build a worker bounced goes back to the scheduler |
| `restart-grace` | 120 | seconds to wait for a scheduler that went away, or for a worker that can take an `Unplaceable` derivation |
| `max-builds` | 64 | concurrent `BuildDerivation` calls; nix.conf `max-jobs` does not apply |
| `nar-connections` | 4 | accepted for URL compatibility; this client fetches over its one channel |

For example:

```
--builder 'grpc://farm.example.com:443?token-file=/run/secrets/token&max-builds=128'
```

### Authentication

| Header | Value |
|:---|:---|
| `authorization` | `Bearer <token>` from `token-file`, read fresh for each call, so a rotating projected volume or a CI refresher works |
| `x-nix-system` | on every call, so an upload and the build that follows land on the same cluster. A `BuildDerivation` overrides it with the derivation's own `platform` |
| `x-nix-worker` | on a `BuildDerivation`: the address the scheduler assigned, which the balancer routes to |
| `x-nix-features` | on a `BuildDerivation`: the derivation's `requiredSystemFeatures`, comma separated |

### Step by step

First, one `StoreInfo` call, for the trust flag. Then:

1. `QueryValidPaths` with base names, top-down from the roots as on the
   worker protocol. Then iets finds and hashes the missing sources, as on
   the worker protocol.
2. The sources iets cannot produce stay with the store. A worker
   substitutes an input when the build asks for it, so iets only checks
   that some substituter has them, which `QueryValidPaths` with
   `substitute` answers.
3. `AddMultipleToStore`: one client-streamed zstd stream that decompresses
   to the worker-protocol framing the `unix://` path writes.
4. iets checks the requested outputs with `QueryValidPaths`, starting at
   the roots. It asks the store to substitute outputs unless their derivation
   sets `allowSubstitutes = false`. After two levels it checks the remaining
   paths for validity in bulk. A single `QueryMissing` then rules out known
   cache misses among eligible paths. If that lookup fails, iets tries
   substitution as it reaches each level. Only a confirmed valid output
   lets iets skip its build and the inputs needed just for that build.
5. For each derivation, with at most `max-builds` in flight, and only once
   every input derivation of it is done: a `Want` on the batch's one
   `Scheduler.Schedule` stream. The scheduler answers `Cached` (the verdict
   is `AlreadyValid`), `Assigned` (a worker address), or `Unplaceable`, which
   is only advice: the `Want` stays queued, and fails after `restart-grace`.
   On `Assigned`, a `BuildDerivation` goes to that worker, with the
   `timeout` and `max-silent-time` settings (0, no limit, when unset). Its log lines
   and phases become `Log` events, and its result becomes the derivation's
   verdict. A derivation whose outputs are already valid (step 4) is
   skipped, so it costs no `Want`.
6. `--fetch-to DIR`: the farm never copies an output into a local store, so
   `FetchNars` streams the NARs back, and iets restores each into `DIR`.

iets never opens the worker-protocol tunnel (`Connect`), which a farm
endpoint refuses with `UNIMPLEMENTED`. That is why `nix` needs
`--eval-store auto` there and iets doesn't.

### Outputs without a path before the build

A floating content-addressed output (`__contentAddressed = true`) gets its
path from the build. The output of a derivation that reads one, a deferred
output, gets its path once its inputs have theirs. The farm needs
`ca-derivations` for both, so iets adds that feature to the `Want`, as Nix
does (`getRequiredSystemFeatures`).

- Step 4 has no path to ask for. Such a derivation always goes to the farm
  when a derivation to build needs it, or when it is a root. A worker that
  holds its outputs answers `AlreadyValid` and names them.
- A derivation that reads such an output goes to the farm resolved, as
  Nix's build hook gets it (`tryResolve`). iets puts the paths that the
  builds gave in the place of the input derivations and of their
  placeholders, and computes the deferred output paths. The result is a
  new `.drv`. iets sends the `Want` and the `BuildDerivation` for that
  one. The worker does not have it, answers `NOT_FOUND`, and gets it
  through the upload of step 3. Before that upload, iets asks the worker
  to substitute the inputs that another worker built (`QueryValidPaths`
  with `substitute`).
- A resolved derivation can name its outputs. iets then asks the farm for
  the ones that the batch reads (`QueryValidPaths`, with `substitute` when
  the derivation allows substitutes). If the farm holds them, iets sends
  no `Want`: the scheduler would wait for a worker with the features of
  the derivation.
- Two derivations that resolve to the same `.drv` cost one build.
- A derivation with paths for all its inputs and outputs is not resolved.
  It goes to the farm as it is.

A dynamic derivation is the output of another derivation, its producer
(`builtins.outputOf`). iets builds the producer first. Then it reads the
`.drv` files that the producer made from the farm (`QueryPathInfos`,
`FetchNars`), checks their outputs as in step 4 and builds what is
missing. A derivation that reads a dynamic derivation waits until all
other builds of the batch that are not behind it are done. A derivation
that reads an output that the dynamic derivation does not have fails, and
the other derivations of the batch are built. A producer that
sends its results to the store by itself declares the system feature
`builder-rpc-v0`. iets passes that feature to the scheduler as any other
feature.

For a standalone `nix-grpc-daemon`, use `--proxy-socket` to let nix-daemon
substitute outputs from its configured caches. With an explicit
`--proxy-store local?root=…`, Nix 2.36 checks local validity only, even
when asked to substitute. In that case iets schedules the missing builds.

### `write` tokens

`write`, the role an OIDC token usually gets, may request builds and
import **signed** paths. Everything iets uploads is content-addressed, so
the daemon computes the address again and accepts it without a signature.
Only an unsigned, input-addressed path (an output built locally) needs the
`trusted` role, which iets never needs, because it uploads only sources and
derivations.

Outputs land in the farm's binary cache. `--fetch-to` restores them into a
directory. Without an out-link (`iets build -o`, or `result` under the
classic mode), nothing comes back. An out-link first asks the local daemon to substitute the outputs
(`QueryValidPaths` with `substitute`), which fetches them from the farm's
cache when `nix.conf` lists it. A worker's own path infos carry only the
worker's key, which isn't the cache key. What the local daemon cannot
substitute is read back with `QueryPathInfos`, fetched with `FetchNars`, and
registered with one worker-protocol `AddMultipleToStore` that carries each
path's signatures. The daemon checks them, as `nix copy --from` does. So your
local `nix.conf` must list and trust the cache (`substituters`,
`trusted-public-keys`), or you must be a trusted user.

### Retries

gRPC reports every connect failure as `UNAVAILABLE`.

| What | Policy |
|:---|:---|
| a unary call | 500 ms doubling to 4 s, until `connect-timeout` has passed |
| the `Schedule` stream | reconnects when the scheduler says `Restarting`, or goes away with `UNAVAILABLE`, `UNKNOWN` or `INTERNAL`, for up to `restart-grace`, and sends every unanswered `Want` again |
| a bounced `BuildDerivation` (`ABORTED`, `FAILED_PRECONDITION`, `UNAVAILABLE`, `UNKNOWN`, `INTERNAL`) | back to the scheduler, up to `reschedule-retries` times. Unlike nix-grpc-store's own client, each ask after the first waits: 1 s doubling to 30 s |
| `NOT_FOUND` | the worker has not got the `.drv` closure: iets uploads it (`QueryValidPaths` then `AddMultipleToStore`, with the same routing headers) and asks once more |
| an `Assigned` naming an address that bounced twice in a row | refused without a call: the derivation goes back to the scheduler once the address's cooldown has passed, bounded by `restart-grace`, not by `reschedule-retries` |

All builds of one run share what they learn about an address: two bounces
in a row close it, and a build that returns a result on it opens it again
(`docs/explanation/transports.md` says why). When no worker is left, the
error names the last address.

## NAR

The NAR iets writes is byte-identical to `nix-store --dump`. The tracing
cache keeps the NAR hash of each copied tree, and dumps the tree again only
when its metadata changed (`docs/explanation/caching.md`).
`docs/explanation/transports.md` says how this is tested and how fast it is.

## `connect+`

`connect+` separates storage from execution into two ConnectRPC services over
HTTP/2 (`store.proto` has no imports; `build.proto` imports `store.proto`; `eval.proto` imports both):

- `nix.store.v1.StoreService` (`crates/core/proto/nix/store/v1/store.proto`)
  queries, reads, writes, and fetches store objects. A read-only cache or
  upstream store is a `StoreService` with `writable = false`. Objects travel
  as inline bytes (small non-executable regular files), typed file system
  entries, or a same-host `local_hint` path on `connect+unix://` when the
  server advertises `accepts_local_paths` or `serves_local_paths`. No NAR
  framing is sent on the wire, and `.drv` ATerm files are never uploaded to
  the store. On `connect+unix://`, a store that sets `supports_roots = true`
  also registers `-o` GC roots directly via `AddRoot` without contacting a
  local `nix-daemon`.
- `nix.build.v1.BuildService` (`crates/core/proto/nix/build/v1/build.proto`)
  executes builds from typed `BuildNode` graphs, and plans them for
  `--dry-run`, which fails when the builder sets `supports_plan = false`.
  Derivations whose declared outputs are all statically known and already
  present in the store are sent as `PrunedNode` stubs without their
  transitive inputs.

By default both services are called on the same endpoint. Pass
`?store=connect+...` (percent-encoded when it carries its own query string)
to point `StoreService` at a separate endpoint. iets does not tell the builder
about it: configure the builder to read its inputs from the same store.

Authentication matches `eval-jobs --submit`: `?token-file=PATH` sends a
bearer token on `connect+https://` and `connect+unix://`, and
`connect+https://` also reads URL userinfo and `netrc-file`. Credentials are
rejected on cleartext `connect+http://`. Request compression uses zstd over
TCP and is skipped on `connect+unix://`.

## Known limits

- `ssh-ng://` is tested through a local `ssh` shim, and against
  nixbuild.net with `bench/nixbuild.nu`. There is no `--ssh-option` passthrough: use
  `NIX_SSHOPTS` or `~/.ssh/config`.
- A `grpc://` builder always keeps going, so `-k` changes nothing there.
- iets asks for the output paths of the roots only. A dependency that built
  gets no line of its own beyond its result.
- During a large upload, an error shows only after the whole stream is
  sent, because iets does not read the daemon's stderr while it streams.
- Over `grpc://`, ^C does not cancel the build on the server.
- A flat fixed-output source (`builtins.path { recursive = false; }`) has
  no recorded origin, so the daemon must substitute it.
- A `grpc://` build of a floating content-addressed derivation costs a
  `Want` and a `BuildDerivation` each time, also when the farm holds its
  outputs. The farm has no call that gives the outputs of a derivation.
