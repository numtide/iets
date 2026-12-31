# Lints

Lints point out Nix code that works but is likely to cause problems, such as a
version number that is slow to compute and missing in shallow clones:

```
$ iets eval --raw .#version             # version = "1.${toString self.revCount}";
warning: [rev-count] 'self.revCount' is deprecated: the count of all revisions is expensive to compute and absent on a shallow clone, and iets plans to remove it; use 'lastModifiedDate' and 'shortRev' for a version
  at /repo/app/flake.nix:4:29
```

You can set each lint to `off`, `warn` or `error`, for one run with
`--lint rev-count=off` or for a project in its `iets.toml`:

```toml
[lint]
rev-count = "off"
```

To silence a single line, add the comment `# iets: allow rev-count`. See
[all lints](#all-lints) for the list.

iets does not check code style ([why](../explanation/lint-scope.md)). For that,
you can [write your own rules](../how-to/write-lint-rules.md).

## Levels and resolution

| level | effect |
|---|---|
| `off` (or `ignore`, as in Nix) | nothing |
| `warn` | prints `warning: [name] message` and `  at file:line:col` to stderr, once per lint and position in a run |
| `error` (or `fatal`, as in Nix) | fails the evaluation with an error of kind `Lint`, which `tryEval` does not catch |

### How to set a level

You can set levels in these places. If several set the same lint, the first one
in this list wins:

1. The command line: `--lint fod=warn`. You can repeat the flag.
2. The environment: `IETS_LINT="fod=warn,ifd=error"`.
3. The project's `iets.toml`, in its `[lint]` table.
4. Your own `~/.config/iets/iets.toml`, in its `[lint]` table.
5. The default, listed under [All lints](#all-lints).

To see the levels that apply, run `iets lint list`.

iets looks for the project's `iets.toml` in the directory of the file or flake
that you evaluate (with `-E`, the current directory), then in each parent up to
the [project root](../explanation/flakes-and-sources.md#projects). It uses only
the first one it finds. That file can only contain lint settings; other
[settings](settings.md) belong in your own `iets.toml`.

### Selectors

A selector is one of:

- a lint name, such as `fod`
- `family:NAME`, where the family is `path`, `coerce`, `legacy`, `purity` or `meta`
- `all`
- a Nix setting name: `lint-absolute-path-literals`, `lint-short-path-literals`
  or `lint-url-literals`. These count as lint names. Nix's own flags work too:
  `--lint-url-literals MODE` is `--lint lint-url-literals=MODE`.

If several selectors in the same place match a lint, the most specific one wins:
a name beats a family, and a family beats `all`. The order does not matter:

```toml
[lint]
"family:coerce" = "error"
dir-copy-flake = "warn"     # warn, in either order
```

The same goes for flags: `--lint all=error --lint fod=off` turns `fod` off, also
with the flags swapped. Only if you set the same selector twice, the last one
wins.

A stronger place always wins, even with a less specific selector. For example,
`IETS_LINT="all=off"` also turns off a lint that `iets.toml` sets by name.

### Machine-readable findings

`--log-format internal-json` prints each finding as JSON. This one is for
`{ src = http://example.com/src.tar.gz; }`, wrapped and without `msg` and `sid`:

```
$ iets eval --lint url-literal=warn --log-format internal-json -f default.nix
@nix {"action":"msg","code":"lint","level":1,
 "file":"/repo/default.nix:1:9","line":1,"column":9,"start":8,"end":37,
 "raw_msg":"[url-literal] URL literals are discouraged. Consider using a string literal \"http://example.com/src.tar.gz\" instead",
 "replacement":"\"http://example.com/src.tar.gz\""}
```

To apply the fix, replace the bytes from `start` to `end` with `replacement`.
Not every finding has these fields; see
[A finding and its edit](errors.md#a-finding-and-its-edit).

## Scope

By default, lints only report problems in your own code: the flake you evaluate,
or the directory of the file you evaluate (with `-E`, the current directory).
nixpkgs and other locked inputs are silent, so you can use `--lint all=warn` on a
NixOS configuration without warnings from nixpkgs.

To see more:

| report also | in `iets.toml` | flag |
|---|---|---|
| another directory | `roots = ["../shared"]` under `[lint]`, relative to the file | `--lint-root ../shared` |
| one input, by its name in `flake.lock` | `fod = "warn"` under `[lint.inputs.nixpkgs]` | |
| everything | `scope = "all"` under `[lint]` | `--lint-scope all` |

Levels for an input always win for that input, even over `--lint`.

The directories that are reported are called lint roots. A `path:` input counts
as your own code if it lies inside one of them.

### `mkDerivation` and fetchers

With `mkDerivation`, a warning can point to the wrong line. Here the problem is
the path in `configureFlags`, but the warning points to `pname`:

```nix
with import <nixpkgs> { };
stdenv.mkDerivation {
  pname = "hello";  # the warning points here
  version = "1.0";
  src = null;
  configureFlags = [ "--with-data=${toString ./data}" ];
}
```

```
warning: [absolute-path-in-drv] derivation 'hello-1.0': attribute 'configureFlags' holds the absolute path '/repo/data' of this project; interpolate the path to copy it, or pass a relative name
  at /repo/default.nix:3:3
```

This is because `mkDerivation` builds the final `configureFlags` inside nixpkgs,
so iets falls back to an attribute that is in your code. Look for the attribute in
the message instead.

Some lints skip code that goes through nixpkgs:

- `fod` does not report `fetchurl { url; hash }` and other nixpkgs fetchers,
  unless you set `fod = "warn"` under `[lint.inputs.nixpkgs]`.
- `drv-bool-null` and `drv-list` ignore `mkDerivation`. They only check direct
  calls of `derivation`.

### `self` and input metadata

`tree-meta-in-drv` and `rev-count` check where a value comes from, not where it is
used. They report `self.rev` even if an input uses it, and stay silent for
`inputs.nixpkgs.rev` even in your own code. To report an input too, set the level
under `[lint.inputs.<node>]`. [Lint scope](../explanation/lint-scope.md) says why.

## Silencing one line

Put the comment at the end of the line, or on its own line above:

```nix
x == "a" # iets: allow eq-type-mismatch

# iets: allow url-literal
src = http://example.com/src.tar.gz;
```

List several lints, or use a family or `all`:

```nix
# iets: allow url-literal, path-copy
# iets: allow family:coerce
# iets: allow all
```

If an expression spans several lines, put the comment where it starts:

```nix
# iets: allow path-copy
script = "
  cat ${./data.txt}
";
```

Typos are reported by the lint `unknown-allow`:

```nix
# iets: allow url-litral
```

The comment must start with exactly `# iets:`. `#iets:` and `/* iets: */` have no
effect.

## Configuration file

```toml
# iets.toml, in any parent directory of the file being evaluated
[lint]
path-copy = "warn"
unhashed-fetch = "error"
large-source-copy = { level = "warn", max-bytes = 1048576 }
scope = "root"          # or "all"
roots = ["../shared"]   # relative to this file

[lint.inputs.nixpkgs]   # levels inside that locked input's tree
fod = "warn"
```

A value is a level, or a table with `level` and the options of the lint. The
only option is `max-bytes` of `large-source-copy` (default 8 MiB).

A strict repository can set everything to `error` and list the exceptions:

```toml
[lint]
all = "error"
# fetching a source needs a fixed-output derivation
fod = "off"
# worth a look, but shouldn't fail the run
dir-copy-flake = "warn"
```

## All lints

Most lints only check code that is evaluated, so they can miss problems in a
package you didn't build. Only the `path`, `legacy` and `meta` lints, and
`impure-builtin` for `currentTime`, check every file that is loaded.

| lint | family | default | problem | instead |
|---|---|---|---|---|
| `absolute-path-literal` | path | off | a path that starts with `/` or `~/`, as in `/etc/hosts` | a relative path such as `./hosts` |
| `short-path-literal` | path | off | a relative path without `./`, as in `data/x.txt` | `./data/x.txt` |
| `url-literal` | legacy | off | a URL without quotes | `"https://example.com"` |
| `path-copy` | coerce | off | `"${./x}"` outside a flake silently copies `x` to the store | `builtins.path` to copy, `toString` for only the path |
| `dir-copy-flake` | coerce | off | `"${./dir}"` in a flake copies all tracked files in `dir` | `lib.fileset` to pick the files you need |
| `store-path-recopy` | coerce | off | `"${<nixpkgs>}"` copies a path that is already in the store | `builtins.storePath` |
| `read-through-copy` | coerce | off | a file is copied to the store only to be read, as in `readFile "${./x}"` | `readFile ./x` |
| `drv-bool-null` | coerce | off | `derivation` turns `true` into `"1"`, and `false` and `null` into `""`; Nix's own options such as `preferLocalBuild` are fine | a string, or `__structuredAttrs = true` |
| `drv-list` | coerce | off | `derivation` joins a list with spaces; `args` and `outputs` are fine | a string, or `__structuredAttrs = true` |
| `eq-type-mismatch` | coerce | off | `1 == "1"` is always false; comparing with `null`, or int with float, is fine | convert one side first |
| `eq-function` | coerce | off | `==` on a function is never true | compare something else, such as a name |
| `or-non-attrs` | coerce | off | `x.a or d` hides that `x` is not an attribute set | check `x` first |
| `impure-builtin` | purity | off | `getEnv` and `currentTime` give a different result on each machine or run | pass the value as an argument |
| `unhashed-fetch` | purity | off | `fetchurl`, `fetchTarball`, `fetchGit` or `fetchTree` without a hash or `rev`, so the content can change | add `sha256`, `hash`, `narHash` or `rev` |
| `ifd` | purity | off | `import` of a build result, which makes evaluation wait for the build | commit the generated file |
| `fod` | purity | off | a fixed-output derivation, such as a download | nothing to fix; use it to find downloads |
| `large-source-copy` | purity | off | a source larger than `max-bytes` is copied to the store | filter the source |
| `git-in-source` | purity | **warn** | a source is copied together with its `.git`, which changes with every commit | filter the source |
| `dir-copy-unfiltered` | purity | **warn** | `"${./.}"` outside a flake also copies untracked and ignored files | `lib.fileset`, or `builtins.path` with a `filter` |
| `impure-path-in-drv` | purity | **error** | a build contains a path such as `/home/me/x` (`toString ./x`), which breaks on other machines | `"${./x}"`, which copies the file to the store |
| `absolute-path-in-drv` | purity | **error** | the same, for a path inside your [project](../explanation/flakes-and-sources.md#projects) | `"${./x}"` |
| `tree-meta-in-drv` | purity | **warn** | a build contains `self.rev`, `self.lastModifiedDate` or similar, so every commit causes a rebuild | read it at run time; to keep it, wrap it in `builtins.unsafeDiscardStringContext` |
| `rev-count` | purity | **warn** | `self.revCount` is deprecated: it is slow, and missing in shallow clones | `self.lastModifiedDate` and `self.shortRev` |
| `unknown-allow` | meta | **warn** | a typo in a `# iets: allow` comment | fix the name |

## Defaults

A lint is only `warn` or `error` by default if it reports nothing on nixpkgs and
the language tests. `url-literal`, `absolute-path-literal` and
`short-path-literal` are `off`, as in Nix.

A lint at `off` or `warn` never changes stdout, and a lint at `off` costs almost
nothing.

## Warnings on repeated runs

You see the same warnings again when a result comes from the
[cache](../explanation/caching.md).

With more than one worker, you may get a few extra warnings: iets can then
evaluate list elements that `any`, `all` or `elem` would otherwise skip.

## Known limitations

### Missed problems

- `tree-meta-in-drv` does not report `self.lastModified`, although it changes with
  every commit. It only reports strings, and this is a number.
- `tree-meta-in-drv`, `impure-path-in-drv` and `absolute-path-in-drv` lose track of
  a value that goes through `match`, `split`, `hashString`, `fromJSON` or
  `builtins.toFile`.
- `impure-path-in-drv`, `absolute-path-in-drv` and `fod` are silent if you pass no
  attributes, as in `runCommand "x" { } "cat ${toString ./foo}"`, because they have
  no line in your code to show.
- `impure-builtin` does not see `currentTime` in `with builtins; currentTime`.

### False positives

`absolute-path-in-drv` accepts a path relative to the project, such as
`foo/bar`. But in a project directory named `foo` it reports that path too,
because the text contains the directory name.

### Where and how often they report

- Each lint warns once per position. All fixed-output derivations made by
  `fetchurl` share one position, so the message names only the first one.
- `eval-jobs` with worker processes (`--max-memory-size`, the default) can
  repeat a warning, once per process.
- `# iets: allow` covers one line. For a lint on a derivation attribute, put it
  at the reported line: the `name` binding or the `derivationStrict` call.
