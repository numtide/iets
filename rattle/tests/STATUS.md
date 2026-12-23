# Status

This is the state of branch `rattle-T` on 2026-12-23: the program of `rattle-port`, and the tests of package F of the plan. The
oracle is Nix 2.36.0. "Rattle" is `tools/build.sh o3`, and "release" is `cargo build --release`. `README.md` explains the suites
and the states of a case.

## Results

| Suite | Cases | Rattle | Rattle, `--check all` | release |
|---|---|---|---|---|
| semantics | 255 | 250 | 250 | 250 |
| language tests of Nix | 493 | 493 | 493 | 493 |
| language tests of iets | 364 | 363 | 363 | 363 |
| command line | 591 | 590 | 590 | 590 |
| builtins, 14 files with 1,377 cases | 14 | 14 | 14 | 14 |
| ways | 28 | 25 | 25 | 25 |
| edits, 61 cases with 4 runs each | 244 | 242 | 242 | 242 |
| workloads | 11 | 11 | 11 | 11 |
| nixpkgs, sample | 725 | 725 | 725 | 725 |
| nixpkgs in one process, JSON and warnings | 1 | 1 | | |
| private systems, path and warnings | 37 | 37 | | |
| `limits.sh` | 20 | 20 | | |

- Unit tests: 186 passed with Rattle and 189 with rustc, 0 failed.
- Random programs in one run of `gate.sh` with `SEED=100`: 3,000 about scopes with both kinds of checks, 3,000 with shared items,
  200 expressions with packages, 800 edits of projects, 80 edits of systems, and 19,998 of the fuzz tool. The only wrong result
  is `scoped-operands` below, in 1 edit. 20 programs have the known difference `trace-caught-then-thrown`.

## Cases that fail

The file `known` has them. Each other difference makes `quick.sh` and `gate.sh` bad.

| Case | State | Cause |
|---|---|---|
| semantics `scoped-operands` | exit | **Wrong result.** `scopedImport { k = E; } FILE`: if `E` has no value yet and `k` is the left operand of `-`, `*`, `<` or `++` in FILE, the program stops with a panic, or with an error such as "expected an integer but found an integer". The generator takes the values of the scope for constants that have a value |
| cli `NIX_PATH=:a=dir::b=dir:` | value | **Wrong result.** Nix ignores an empty entry. Here it is the current folder, so `<x>` can find `./x` |
| edits `links-of-a-chain` | exit | A file behind more than 40 links. Nix follows 1,024, but the system follows 40 when the program opens the file |
| semantics `trace-caught-then-thrown`, ways `error-of-caught-value`, `random/items.py` | place | An error that `tryEval` caught, and that is thrown again, has the traces of its first evaluation in Nix. Here it has only a part |
| semantics `ctx-errors-path` | place | `path + string` with a context: the position |
| semantics `rec-blackhole-setpattern` | place | An endless recursion through a set pattern: the position |
| semantics `rec-eq-deep-over` | place | `==` of lists that are nested 10,100 deep: there is no position |
| ways `cycle-of-items`, `depth-of-a-chain` | place | The position of "max-call-depth exceeded": Nix counts `elemAt` and `+` in another way |
| ways `garbage-20-gb`, only with `SLOW=1` | exit | "evaluator heap is full": there is no collector yet |
| iets `eval-fail-regex-backtracking` | unknown | Nix does not end in 20 s, so there is nothing to compare. We give a value |

## Do the tests find a fault?

`random/faults.py` changed one place of the source in 233 copies that could be built, and the quick suites had to find it.

- At first they found 150. The missed ones showed holes: the form `eval`, flakes with inputs, characters from U+D000 on in JSON,
  the context of texts from TOML, pipes without spaces, floating outputs, the names of store objects, two revisions in a flake
  reference, and more. Each has a case now, and the suites find 165.
- The other 68 are for a reader: the speed, the memory, counters, probes, and the fast parser, whose doubts go to the exact one.
  No one has proved that each of them is harmless.
- In the prototypes of the plan, `random/items.py` found 14 of 40 faults in the threads and 26 of 40 in the collector, and
  `random/edits.py` 12 of 37 in the images. Most of the others are limits, counters and settings.

## Wide inputs

"Same error" is a name that fails in both programs with the same message. The rest is in the last column.

| Input | Names | Same | Same error | Different |
|---|---|---|---|---|
| nixpkgs x86_64-linux: `drvPath`, `outPath`, `meta` | 28,967 | 28,962 | 5 | 0 |
| aarch64-linux | 28,967 | 28,945 | 22 | 0 |
| aarch64-darwin | 28,967 | 28,834 | 131 | 2: the name of the program in the message |
| x86_64-darwin, 26.05 | 27,279 | 27,158 | 121 | 0 |
| `allowAliases = false` | 25,967 | 25,967 | 0 | 0 |
| default configuration, `cudaSupport`, `rocmSupport` with `checkMeta` | 86,901 | 86,901 | 0 | 0 |
| pkgsStatic | 28,969 | 24,951 | 3,937 | 81: endless recursion, noticed at another call |
| pkgsMusl, pkgsi686Linux | 57,934 | 56,480 | 1,454 | 0 |
| 86 systems of pkgsCross, each name of 97 | 25,714 | 24,099 | 1,611 | 4: the same |
| the other package variants of nixpkgs, each name of 61 | 3,325 | 3,227 | 98 | 0 |
| 23 other nixpkgs trees | 656,937 | 656,828 | 109 | 0 |
| NixOS tests of these trees, each name of 40 | 824 | 810 | 13 | 1: a build |
| NixOS tests | 1,429 | 1,402 | 9 | 18: 8 need a build or a download, and 10 a store that can be written |
| other jobs of `nixos/release*.nix`, `pkgs/top-level/release*.nix`, `ci` | 78,136 | 78,129 | 7 | 0 |
| `python`, `cross` and one of 29 jobs of `release.nix` | 4,668 | 4,662 | 6 | 0 |
| options of the NixOS manual | 34,927 | 34,927 | 0 | 0 |
| values of all options, 8 configurations | 135,928 | 134,635 | 1,293, 19 of them compared | 0 |
| home-manager: tests and documents | 1,972 | 1,968 | 0 | 4: 3 builds, and 1 "is not valid" |
| poetry2nix tests | 179 | 5 | 171 | 3: builds and downloads |
| outputs of 161 flakes in the store | 2,220 | 1,736 | 3 | 481: downloads |
| each `.nix` file of nixpkgs alone, `--eval --xml` | 45,800 | 45,767 | 29 | 4: 1 build, 1 message of Git, 2 without an end |
| the same, `--parse` | 45,800 | 45,800 | | 0 |
| the order of all files and derivations, `-vv`, nixpkgs | 28,967 | 28,967 | | 0 |
| `lib/tests/modules.sh`, with all traces | 415 | 415 | | 0 |

- The comparison went on for a day, and each repair changed the program. The last program ran again only for the first row
  (`drvPath`), `-vv`, the flakes and `lib/tests/modules.sh`.
- Random programs, builtin calls, derivations, flake references and command lines gave only the differences below.

## Differences that no case shows

- A recursion that needs exactly the last level of `max-call-depth` can give a value here and an error in Nix. The causes are
  the operators above, and the last level of `==`, `<`, `toString`, `toXML` and the output.
- A command that succeeds can write its traces and warnings in another order than Nix, without `--check all`. A command that
  fails is evaluated again in the order of Nix, so its first error is right.
- `==` of two sets can be false where Nix fails: Nix can force a value that throws before it finds the difference.
- The position of a set after `removeAttrs` or `intersectAttrs` that keep all names, and of some sets with computed names.
- A trace inside a dynamic name is not always repeated as often as in Nix.
- `-vv` has no lines "hashing" and "copying": in Nix they depend on a cache. `-vvv` writes no more than `-vv`.
- With `NIX_REMOTE=dummy://`, Nix says "is not valid" for a path that it would add. This program reads the file.
- Lines that `git` itself writes, and the warning "could not read HEAD ref" for a folder that is no repository.

## Not supported

These give an error that starts with "not supported yet": downloads (also `fetchTarball` and `fetchurl` without a known hash,
and flakes that are not local), builds during the evaluation, the fetch of a Mercurial repository, `fetchClosure`, `outputOf`,
submodules and LFS of Git, `restrict-eval`, and `nix-instantiate` without `--eval`, `--parse` or `--find-file`.
A flake with inputs needs a complete `flake.lock`: this program never makes one. An entry of `NIX_PATH` that is a URL is
ignored with the warning that Nix writes when a download fails.

## Speed

`bench.sh` on processors 8-15,24-31 of a machine with other work. The median of 10 rounds, and of 3 for all of nixpkgs. The load
was 4 to 13, and up to 22 for all of nixpkgs. iets is `iets-rust-c3427aca`: "1" has `--workers 1`, and "default" uses 4. Rattle
has one thread; one helper finds the errors of each file. "Edit" is a new `networking.hostName`.

| Workload | Cache | Rattle | iets 1 | iets default |
|---|---|---|---|---|
| `1 + 1` | none | 3.4 ms, 13 MB | 3.9 ms, 26 MB | 4.9 ms, 50 MB |
| | cold / warm | 3.3 / 3.5 ms | 4.0 / 3.4 ms | 5.2 / 3.4 ms |
| nixpkgs-hello | none | 49 ms, 32 MB | 67 ms, 99 MB | 49 ms, 152 MB |
| | cold / warm | 49 / 48 ms | 87 / 7 ms | 72 / 7 ms |
| nixos-server | none | 516 ms, 269 MB | 801 ms, 660 MB | 318 ms, 760 MB |
| | cold / warm | 528 / 508 ms | 1,054 / 17 ms | 584 / 17 ms |
| | edit | 522 ms | 715 ms | 297 ms |
| nixos-plasma | none | 819 ms, 376 MB | 1,206 ms, 791 MB | 438 ms, 959 MB |
| | cold / warm | 812 / 802 ms | 1,477 / 18 ms | 738 / 18 ms |
| | edit | 854 ms | 1,146 ms | 426 ms |
| all of nixpkgs | none | 16.2 s, 3.9 GB | 23.8 s, 10.1 GB | 10.9 s, 10.7 GB |
| | cold / warm | 14.9 / 15.9 s | 24.2 / 0.03 s | 12.1 / 0.04 s |

- Instructions without a cache, against iets 1: hello 0.72, server 0.58, plasma 0.64, all of nixpkgs 0.58. A second run needs
  12 % fewer for hello, 13 % for server and 9 % for plasma, because no file is checked again.
- iets with its default workers is faster than this program for one system (1.6 to 1.9 times) and for all of nixpkgs (1.5 times).
  With a warm cache, iets needs only 7 to 37 ms. These are the goals of the packages A and D.
- A build with rustc needed 11 % more instructions than one with Rattle in an earlier measurement of nixos-server.

## Next steps

1. Repair the two wrong results in `known`: `scoped-operands` and the empty entry of `NIX_PATH`.
2. The packages A to E of the plan. Each makes its line in `ways/ways` active and writes the counts of `README.md`.
3. Decide if `-`, `*`, `/` and `<` must count for the call depth. It needs a check in each of these operations.
4. Downloads, submodules, and a lock file in memory. They are the largest part that is missing.
