# Builtins

iets has every builtin that Nix 2.36.0 has. Some work differently, and a few
fail. This page lists those.

Each row has a status:

- `works`: you get what Nix gives you, apart from what the notes say.
- `partial`: it works for the inputs in the notes, and fails for the rest.
- `fails`: it always stops with an error.

These hold for every builtin:

- **Import from derivation builds.** If a path is the output of a
  derivation, the command builds the derivation first, as Nix does. The
  `ifd` lint reports each import (`docs/reference/divergences.md` has the
  differences). You can always `import` a `.drv` file.
- **Classic mode falls back.** When iets does not support a call, a classic
  name such as `nix-instantiate` or `nix` runs the real Nix for you
  (`docs/reference/classic.md`).
- **Pure evaluation reads your project.** A pure run of a native command can
  read files below the project root. Nix does not allow that
  (`docs/reference/divergences.md`).

When a note mentions a difference, `docs/reference/divergences.md` has the
details. To add a builtin, see `docs/how-to/add-a-builtin.md`.

## Status

Every builtin that is not in this table works as it does in Nix.

| name | status | notes |
|---|---|---|
| `break` | works | Forces its argument. Nix returns the argument unforced. |
| `currentSystem` | works | Not there in pure evaluation, as in Nix. |
| `currentTime` | works | Not there in pure evaluation, as in Nix. |
| `derivation` | works | See `derivationStrict`. |
| `derivationStrict` | works | An `env` name, `builder` and `system` must be UTF-8. Nix accepts any bytes. |
| `div` | works | A `let` binding of `__div` does not change `/`. In Nix it does. |
| `fetchClosure` | partial | Evaluation and builds work. Evaluation cannot read a path that is missing from the store yet. `toPath` fails. |
| `fetchGit` | works | iets does the fetch itself, Git LFS files included. In pure evaluation, an SCP-like URL (`user@host:path`) without a `rev` fails. |
| `fetchMercurial` | fails | |
| `fetchTarball` | partial | Without a `sha256`, an impure evaluation downloads the archive each time. |
| `fetchTree` | partial | Type `path` works for an absolute path. Types `github`, `gitlab` and `sourcehut` need a `rev`, a full commit hash; with only a `narHash` the tree must already be in a store. Type `git` is fetched like `fetchGit`. Type `tarball` without one is downloaded on each impure evaluation. Type `file` needs a `narHash`. Other types fail. In pure evaluation, `path` also needs a `narHash`, and `git` and forge inputs need a `rev`. In classic mode it needs the `fetch-tree` or `flakes` feature, as in Nix. |
| `fetchurl` | partial | Without a `sha256`, an impure evaluation downloads the file each time. `iets prefetch URL` prints the hash. A hash mismatch exits with 1. Nix exits with 102. |
| `flakeRefToString` | works | Accepts some references that Nix refuses. A `git` input that is not a URL fails. |
| `fromJSON` | works | Error text differs. Refuses nesting deeper than 100,000 levels. |
| `fromTOML` | works | TOML 1.0, as in Nix. A datetime fails when it is used. Error text differs. |
| `genericClosure` | works | When two keys cannot be compared, the error can name another pair. |
| `getContext` | works | Fails on the output of a dynamic derivation. Nix builds the producer first. |
| `getFlake` | partial | Local paths, local SCM references, `git` references, tarball URLs, and `github:` and `gitlab:` references. Pure evaluation needs a matching `narHash` for a path or a tarball, and a `rev` for an SCM reference, `github:` and `gitlab:`. Needs a complete `flake.lock`. |
| `import` | works | Also imports a `.drv` file. |
| `langVersion` | works | `6`. |
| `lessThan` | works | A `let` binding of `__lessThan` does not change `<`. In Nix it does. |
| `mul` | works | A `let` binding of `__mul` does not change `*`. In Nix it does. |
| `nixVersion` | works | `"2.36.0"`. |
| `outputOf` | works | A producer that this run did not make must be in `/nix/store`. In classic mode it needs the `dynamic-derivations` feature, as in Nix. |
| `parseFlakeRef` | works | Accepts some references that Nix refuses. `hg+...` and other schemes fail. |
| `sub` | works | A `let` binding of `__sub` does not change `-`. In Nix it does. |
| `wasm` | works | Deterministic `wasm32` builtin (`nix_eval_v1`, `docs/reference/wasm.md`) using deterministic CBOR and scoped read-only filesystem imports without WASI. Unsupported on `wasm32-wasi`. |

## JSON float formatter license

The JSON float formatter is adapted from nlohmann/json’s Grisu2 implementation.

MIT License

Copyright (c) 2009 Florian Loitsch
Copyright (c) 2013-2025 Niels Lohmann

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
