# Status

This is the state of branch `rattle-V2` on 2026-12-23: the merge of the teams A to G, and then the comparison with wide inputs.
The oracle is Nix 2.36.0. "Rattle" is `tools/build.sh o3`, "release" is `cargo build --release`, and "debug" is `cargo build`,
which verifies each unit of code. `README.md` explains the suites and the states of a case.

## Results

| Suite | Cases | Rattle | Rattle, `--check all` | release | debug |
|---|---|---|---|---|---|
| semantics | 246 | 245 | 246 | 245 | 245 |
| language tests of Nix | 493 | 493 | 493 | 493 | 493 |
| language tests of iets | 364 | 363 | 363 | 363 | 363 |
| command line | 400 | 398 | 398 | 398 | 398 |
| workloads | 11 | 11 | 11 | 11 | 11 |
| nixpkgs, sample | 725 | 725 | 725 | 725 | 725 |
| nixpkgs, all names at the top | 28,967 | 28,967 | | | |
| nixpkgs, 12 package sets, not run again | 85,912 | 85,912 | | | |
| private hosts, not run again | 37 | 37 | | | |
| builtins with traces, `src/cases/run.sh` | 1,128 | 1,128 | | | |
| `front.sh suite` | 55 | | | | 55 |
| `front.sh trees 20` | 2,290 | | | | 2,290 |
| `limits.sh` | 8 | 8 | | 8 | |

- Unit tests: 155 passed with Rattle and 158 with rustc (debug), 0 failed. One test is ignored: it needs nixpkgs.
- The package sets are python3Packages, perlPackages, kdePackages, linuxPackages, haskellPackages, rPackages, vimPlugins,
  emacsPackages, ocamlPackages, texlivePackages, rubyPackages and luaPackages. A name is equal if its `drvPath` or its error
  is equal.
- The private hosts are compared by their `drvPath`. Their names and results are not in this repository.
- The language tests compare the value, the complete text of the error with positions and traces, and the warnings.

## Cases that fail

| Case | State | Cause | Team |
|---|---|---|---|
| semantics `eq-function-formals2` | value | Nix visits attributes in the order in which it parsed their names. We have this order only with `--check all`. DESIGN.md section 12 accepts this | B |
| iets `eval-fail-regex-backtracking` | exit | There is no result to compare: Nix does not end in 5 s. We give a value | E |
| cli `--max-call-depth 50`, `f 60` | place | Nix calls a function for `-`, `*`, `/` and `<`, and counts it. We do not. So Nix stops one call earlier, inside `n - 1` | D |
| cli `NIX_CONF_DIR`, `f 200` | place | The same | D |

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

The baseline is `iets-rust-c3427aca` with one worker and no cache. `bench.sh`, 20 rounds, all on one core. The helper thread
for the checks is on the same core, and its instructions count, too. Other programs used 14 cores of this machine. The cycles
and the time come only from pairs in which they used at most 5 % of the core: 2 to 5 of the 20 pairs. The least and the
greatest ratio of these pairs differ by at most 0.05.

| Workload | | Baseline | Rattle | ratio | release | ratio |
|---|---|---|---|---|---|---|
| nixos-server | instructions | 7,564 M | 5,341 M | 0.706 | 5,934 M | 0.784 |
| | cycles | 3,422 M | 2,337 M | 0.683 | 2,501 M | 0.731 |
| | time | 829 ms | 623 ms | 0.752 | 659 ms | 0.798 |
| | peak RSS | 658 MB | 314 MB | 0.477 | 307 MB | 0.467 |
| | page faults | 2,359 | 19,366 | 8.2 | 20,156 | 8.5 |
| | time, all cores | 843 ms | 558 ms | 0.662 | 597 ms | 0.708 |
| nixos-plasma | instructions | 10,918 M | 7,678 M | 0.703 | 8,560 M | 0.784 |
| | cycles | 5,132 M | 3,431 M | 0.669 | 3,772 M | 0.743 |
| | time | 1,214 ms | 886 ms | 0.729 | 958 ms | 0.799 |
| | peak RSS | 788 MB | 423 MB | 0.537 | 415 MB | 0.531 |
| | page faults | 2,890 | 25,577 | 8.9 | 26,890 | 9.3 |
| | time, all cores | 1,234 ms | 808 ms | 0.655 | 883 ms | 0.716 |

- Instructions and peak RSS are new (4 rounds). The other rows are from `rattle-port`, before the work on wide inputs.
- Page faults and "time, all cores" are medians of 10 runs that were free to use each core, at a load of about 17.
- With `--check off`, the main thread alone needs 4,272 M (server) and 6,532 M (plasma) instructions.
- The peak RSS of the baseline changes between runs: 593 to 658 MB for nixos-server.
- There is no profile build yet. DECISIONS.md 10 wants all tests to pass first.

## Next steps

1. A: use fewer page faults: 8 to 9 times those of the baseline. Try larger steps with `MAP_POPULATE`, or huge pages.
2. D: decide if `-`, `*`, `/` and `<` must count for the call depth. It needs a check in each of these operations.
3. B: decide if a command that succeeds must write its messages in the order of Nix.
4. F: downloads, submodules, and a lock file in memory. They are the largest part that is missing.
5. Measure again on a quiet machine, and then make the profile build.
