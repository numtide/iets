# Status

This is the state on 2026-12-23, after the merge of the teams A to G and the repairs that the random programs asked for.
The oracle is Nix 2.36.0. "Rattle" is `tools/build.sh o3`, "release" is `cargo build --release`, and "debug" is `cargo build`,
which verifies each unit of code. `README.md` explains the suites and the states of a case.

## Results

| Suite | Cases | Rattle | Rattle, `--check all` | release | debug |
|---|---|---|---|---|---|
| semantics | 246 | 246 | 246 | 246 | 246 |
| language tests of Nix | 493 | 493 | 493 | 493 | 493 |
| language tests of iets | 364 | 363 | 363 | 363 | 363 |
| command line | 274 | 274 | 274 | 274 | 274 |
| workloads | 11 | 11 | | | |
| nixpkgs, sample | 725 | 725 | | | |
| nixpkgs, all names at the top | 28,967 | 28,967 | | | |
| nixpkgs, 12 package sets | 85,912 | 85,912 | | | |
| private hosts | 37 | 37 | | | |
| random programs, see below | 200,000 | 200,000 | | | |
| builtins with traces, `src/cases/run.sh` | 1,365 | 1,365 | | | |
| `front.sh suite` | 55 | | | 55 | |
| `front.sh trees 20` | 2,290 | | | 2,290 | |
| `limits.sh` | 7 | 6 | | 7 | |

- Unit tests: 155 passed with Rattle and 158 with rustc (debug), 0 failed. One test is ignored: it needs nixpkgs.
- The package sets are python3Packages, perlPackages, kdePackages, linuxPackages, haskellPackages, rPackages, vimPlugins,
  emacsPackages, ocamlPackages, texlivePackages, rubyPackages and luaPackages. A name is equal if its `drvPath` or its error
  is equal.
- The private hosts are compared by their `drvPath`. Their names and results are not in this repository. The last run had no
  Git cache: 34 were equal, and 3 stopped at a download. Before, with the cache, all 37 were equal.
- The language tests compare the value, the complete text of the error with positions and traces, and the warnings.

## Cases that fail

| Case | State | Cause | Team |
|---|---|---|---|
| iets `eval-fail-regex-backtracking` | exit | There is no result to compare: Nix does not end in 5 s. We give a value | E |
| `limits.sh`, "names of a set that grows" | exit | Only with Rattle: `ulimit -v 8000000` is too small for its tables, and the program ends with "out of stack or table space". 8200000 is enough. The program needs 94 MB of real memory for this case | A |

## Random programs

`fuzz/run.sh hunt` compares the value, the class and the message of an error, and the lines of `trace` and warnings.
The last run after all repairs, with seeds that were new:

| Seeds | Programs | Options | different | «repeated» | late check |
|---|---|---|---|---|---|
| 200, 201 | 200,000 | | 0 | 7 | 22 |
| 202 | 100,000 | `GROUP=100` | 0 | 4 | 7 |
| 203 | 60,000 | `MODE=all` | 0 | 2 | 0 |
| 204 | 20,000 | `DEPTH=30` | 2 | 2 | 0 |
| 205 | 10,000 | `PLACES=1` | 128 | 0 | 2 |

- `fuzz/README.md` explains «repeated» and the late check. Both change only what a program prints, never a value.
- The two with `DEPTH=30` need exactly the last level of the call depth.
- `PLACES=1` compares positions and traces, too. 128 of about 2,940 errors have another one. The largest groups: an error in
  an imported file has no line about the import, and a builtin from a `with` has no line "while calling".

## Differences that no case shows

- A recursion that needs exactly the last level of `max-call-depth` can give a value here and an error in Nix. We do not
  count the last level of a builtin that calls nothing, of `==`, and of the text of a set with `outPath`.
- `derivation` is a function of Nix there and a builtin here, so it needs some levels less.
- `fromTOML` makes the names of a table in the order of a C++ hash table. We use the order in the text. Only the order of
  errors and of `trace` can show this.
- A Git URL in the form `host:path` is "not supported yet".
- An unknown hash algorithm in a flake reference has no line "Try '… --help' for more information".
- `getFlake "git+file:///absent"` has one more line, "while fetching the input".
- A Git URL with a relative path shows this path in an error. Nix shows the complete path.

## Not supported

These give an error that starts with "not supported yet": downloads (also `fetchTarball` and `fetchurl` without a known hash,
and flakes that are not local), `fetchMercurial`, `fetchClosure`, `outputOf`, submodules and LFS of Git, `restrict-eval`, and
`nix-instantiate` without `--eval`, `--parse` or `--find-file`.

## Speed

The baseline is `iets-rust-c3427aca` with one worker and no cache. `bench.sh`, 20 rounds, all on one core. The helper thread
for the checks is on the same core, and its instructions count, too. Other programs used 14 cores of this machine. The cycles
and the time come only from pairs in which they used at most 5 % of the core: 2 to 5 of the 20 pairs. The least and the
greatest ratio of these pairs differ by at most 0.05.

| Workload | | Baseline | Rattle | ratio | release | ratio |
|---|---|---|---|---|---|---|
| nixos-server | instructions | 7,565 M | 5,320 M | 0.703 | 5,920 M | 0.783 |
| | cycles | 3,422 M | 2,337 M | 0.683 | 2,501 M | 0.731 |
| | time | 829 ms | 623 ms | 0.752 | 659 ms | 0.798 |
| | peak RSS | 658 MB | 317 MB | 0.481 | 310 MB | 0.471 |
| | page faults | 2,359 | 19,366 | 8.2 | 20,156 | 8.5 |
| | time, all cores | 843 ms | 558 ms | 0.662 | 597 ms | 0.708 |
| nixos-plasma | instructions | 10,918 M | 7,645 M | 0.700 | 8,535 M | 0.782 |
| | cycles | 5,132 M | 3,431 M | 0.669 | 3,772 M | 0.743 |
| | time | 1,214 ms | 886 ms | 0.729 | 958 ms | 0.799 |
| | peak RSS | 788 MB | 430 MB | 0.546 | 422 MB | 0.536 |
| | page faults | 2,890 | 25,577 | 8.9 | 26,890 | 9.3 |
| | time, all cores | 1,234 ms | 808 ms | 0.655 | 883 ms | 0.716 |

- Page faults and "time, all cores" are medians of 10 runs that were free to use each core, at a load of about 17.
- The table is from commit c1303856, and was not measured again. With `--check off`, the main thread alone needed 4,272 M
  (server) and 6,532 M (plasma) instructions then. Now it is 4,290 M and 6,552 M (+0.4 % and +0.3 %): the order of the
  names, the cells of a `let`, and the call depth.
- The peak RSS of the baseline changes between runs: 593 to 658 MB for nixos-server.
- There is no profile build yet. DECISIONS.md 10 wants all tests to pass first.

## Next steps

1. A: give the tables of the Rattle build enough address space when `ulimit -v` is small.
2. A: use fewer page faults: 8 to 9 times those of the baseline. Try larger steps with `MAP_POPULATE`, or huge pages.
3. F: downloads. They are the largest part that is missing.
4. Measure again on a quiet machine, and then make the profile build.
