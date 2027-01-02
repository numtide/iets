# How caching works

You leave a dev shell and run `nix develop` again. Your project is the same as
before, so the second run skips the evaluation and starts in about 30 ms. iets
remembers what each evaluation read, and evaluates again when one of those
things changes.

iets keeps two caches for evaluation:

- The **tracing cache** holds the result of a whole command. A hit skips the
  evaluation.
- The **IR cache** holds each `.nix` file in compiled form. It speeds up the
  evaluations that still have to run.

It also stores the flake inputs and build outputs it downloads, and GC roots
for the shells and builds you use. Everything lives under `~/.cache/iets`.

## The tracing cache

While iets evaluates, it records what the evaluation looks at: files,
directories, environment variables, the state of your Git checkout. When you
run the same command again, iets checks that record. If everything still
matches, you get the saved result.

This works for flakes, `--file` and `--expr`, and for a Git checkout with
uncommitted changes. The evaluation cache of Nix is limited to flakes with a
clean tree, and `nix eval` always evaluates.

These commands use the cache:

- `iets eval`, `iets build`, `iets search`, `iets print-dev-env` and
  `iets eval-jobs`
- the `nix` subcommands that evaluate, and `nix-build`, in
  [classic mode](../reference/classic.md)

A hit replaces the evaluation. Builds, uploads and the program that
`nix run` starts still run.

### Speed of a hit

These are medians on a 16-core EPYC, for a flake that uses nixpkgs, with all
outputs already built:

| command | iets, first run | iets, hit | Nix 2.34.8, warm |
|---|---|---|---|
| `nix eval .#hello` | 0.16 s | 0.013 s | 0.44 s |
| `nix build --no-link .#hello` | 0.17 s | 0.039 s | 0.048 s |
| `nix develop -c true` | 0.17 s | 0.027 s | 0.11 s |
| `nix eval --raw .#sys.drvPath`, a NixOS system | 2.0 s | 0.028 s | 5.1 s |

Recording what an evaluation reads adds about 3 % to a run on one worker.

### What causes a new evaluation

iets evaluates again when something the last run looked at has changed:

| the evaluation used | it runs again when |
|---|---|
| a file, through `import` or `readFile` | the content changes |
| a directory listing, through `readDir` | an entry is added, removed or changes type |
| `pathExists` or `readFileType` | the path appears, disappears or changes type |
| a source tree, such as `src = ./.` | a file that the filter keeps changes |
| a flake in a Git checkout | a tracked file, the index or the current commit changes |
| a flake reached through a symlink | the symlink points to another directory |
| a `path:` flake | any file changes, or the newest modification time in the tree does |
| an environment variable, through `getEnv` | the value changes |

Saving a file with the same content keeps the entry valid. The `path:` flake
is the exception, because the evaluation can read the modification time as
`lastModified`.

A different command has its own entry. That includes different arguments, a
different attribute, and a new version of iets.

When an entry is out of date, iets tells you why:

```
$ iets eval --strict ./flake-attrs.nix
re-evaluating: /home/u/repo/flake.nix changed
```

In classic mode, stderr matches that of Nix, so the message goes to the
`json-log-path` file instead.

### Runs that always evaluate

iets evaluates every time when:

- the evaluation reads `builtins.currentTime`
- it fetches a URL or branch whose content can change
- it fails with an error

If the evaluation succeeds and the build fails, the next run goes straight to
the build.

### Output during a hit

Lint warnings are saved with the result, so you see them on every run.
`builtins.trace` and `builtins.warn` print while Nix code is evaluated, so a
hit leaves them out. Use `--no-tracing-cache` when you debug with
`builtins.trace`.

## The IR cache

Before iets can evaluate a `.nix` file, it parses and compiles it. The IR
cache keeps the compiled form, so each version of a file is compiled once.
After you edit one file of a NixOS configuration, the other few thousand
load from the cache.

The cache looks at the content of a file, so two checkouts of nixpkgs share
the files they have in common.

## Downloaded flake inputs

A locked input that is missing from `/nix/store` is downloaded into
`~/.cache/iets/inputs`, and evaluation reads it from there. The Nix daemon is
optional for this. When a build needs the input, iets uploads it from the
same place.

Inputs share the files they have in common. Two nixpkgs revisions that are
200 commits apart differ by about 5 MiB on disk.

### Protection against tampering

`flake.lock` contains a hash of each input's content. After a download, iets
computes the hash of what it received and compares the two. If they differ,
the evaluation fails with an error. A compromised server or mirror therefore
can't slip you different code.

Later runs read the stored copy and skip this check to save time. They rely on
file permissions instead: iets creates its cache directories so that your user
alone can read and write them.

## Outputs from a remote builder

Import from derivation reads a build output during evaluation. When a remote
builder made that output, iets copies it into `~/.cache/iets/outputs` and
reads the copy. This also works on a machine without a Nix store.

iets trusts the builder for the content of these outputs, as Nix trusts its
build machines.

## GC roots

A GC root protects a store path from `nix collect-garbage`. iets keeps roots
for your shells and builds in `~/.cache/iets/roots`, so the next
`nix develop` after a garbage collection starts right away:

| command | what stays | setting |
|---|---|---|
| `nix develop`, `nix-shell` | the shell and its inputs | `shell-gc-root` |
| `iets build` | the outputs it printed | `build-gc-root` |
| `nix-build --no-out-link`, `nix build --no-link` | the outputs it built | `build-gc-root` |
| `nix fmt` | the formatter | always on |

A root stays until you run `iets cache gc`, which removes the roots that were
last used more than 30 days ago. Each run of the command counts as a use.

Running the same command again replaces its root, so the previous version of
your shell can be collected. When you choose the path yourself, with
`nix-build -o` or `print-dev-env --gc-root`, that link is the only root.

In Nix, these paths can be collected as soon as the command ends. Set
`shell-gc-root = false` or `build-gc-root = false` to get that behavior and
save disk space ([Settings](../reference/settings.md)).

## Disk space

iets removes cached data that was last used more than 30 days ago. It checks
at most once a day, when it writes to the cache. To remove old GC roots as
well, or to clean up sooner, run:

```
iets cache gc --dry-run    # show what would go
iets cache gc --ttl 7      # remove what was last used over 7 days ago
```

A removed GC root frees space at the next `nix collect-garbage`.

You can delete `~/.cache/iets` at any time. iets then evaluates and
downloads again, and the roots in it are gone. Many iets processes can share
one cache directory, and iets replaces damaged entries on its own.

## Turn caching off

| to skip | use |
|---|---|
| the tracing cache | `--no-tracing-cache` |
| the IR cache | `--no-ir-cache` |
| both | `--no-cache`, `IETS_CACHE=0`, or `cache = false` in your user `iets.toml` |

The flags belong to the `iets` commands. In classic mode, use `IETS_CACHE=0`
or the setting. Downloaded inputs are always stored, because the evaluation
reads them from there.

`--cache-dir DIR` or `IETS_CACHE_DIR` puts everything in another directory.
