# Status

This is the state of branch `rattle-port` on 2026-12-23, after the merge of the teams A to G and the repairs between them.
The oracle is Nix 2.36.0. "Rattle" is `tools/build.sh o3`, "release" is `cargo build --release`, and "debug" is `cargo build`,
which verifies each unit of code. `README.md` explains the suites and the states of a case.

## Results

| Suite | Cases | Rattle | Rattle, `--check all` | release | debug |
|---|---|---|---|---|---|
| semantics | 246 | 245 | 246 | 245 | 245 |
| language tests of Nix | 493 | 493 | 493 | 493 | 493 |
| language tests of iets | 364 | 363 | 363 | 363 | 363 |
| command line | 274 | 272 | 272 | 272 | 272 |
| workloads | 11 | 11 | | | |
| nixpkgs, sample | 725 | 725 | | | |
| nixpkgs, all names at the top | 28,967 | 28,967 | | | |
| nixpkgs, 12 package sets | 85,912 | 85,912 | | | |
| private hosts | 37 | 37 | | | |
| builtins with traces, `src/cases/run.sh` | 1,128 | 1,128 | | | |
| `front.sh suite` | 55 | | | 55 | |
| `front.sh trees 20` | 2,290 | | | 2,290 | |
| `limits.sh` | 7 | 6 | | 7 | |

- Unit tests: 154 passed with Rattle and 156 with rustc (debug), 0 failed. One test is ignored: it needs nixpkgs.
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
| `limits.sh`, "names of a set that grows" | exit | Only with Rattle: `ulimit -v 8000000` is too small for its tables, and the program ends with "out of stack or table space". 8200000 is enough. The program needs 94 MB of real memory for this case | A |

## Differences that no case shows

- A recursion that needs exactly the last level of `max-call-depth` can give a value here and an error in Nix. The causes are
  the operators above, and the last level of `==`, `<`, `toString` and `toXML`.
- `{ b = 1; }.b.c`: the trace has no line "from the definition of 'b'" if the selection starts with neither a variable nor
  a thunk.
- `s.${k + "c"}`: the trace shows the expression of a dynamic name. Nix shows its value. A variable and a selection are right.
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
- With `--check off`, the main thread alone needs 4,272 M (server) and 6,532 M (plasma) instructions.
- The peak RSS of the baseline changes between runs: 593 to 658 MB for nixos-server.
- There is no profile build yet. DECISIONS.md 10 wants all tests to pass first.

## Next steps

1. A: give the tables of the Rattle build enough address space when `ulimit -v` is small.
2. A: use fewer page faults: 8 to 9 times those of the baseline. Try larger steps with `MAP_POPULATE`, or huge pages.
3. D: decide if `-`, `*`, `/` and `<` must count for the call depth. It needs a check in each of these operations.
4. C, D: the two traces above with a selection.
5. B: decide if the default mode must have the symbol order of Nix.
6. F: downloads. They are the largest part that is missing.
7. Measure again on a quiet machine, and then make the profile build.
