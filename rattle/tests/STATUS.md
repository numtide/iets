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
| command line | 282 | 280 | 280 | 280 | 280 |
| workloads | 11 | 11 | | | |
| nixpkgs, sample | 725 | 725 | | | |
| nixpkgs, all names at the top | 28,967 | 28,967 | | | |
| nixpkgs, 12 package sets | 85,912 | 85,912 | | | |
| private hosts | 37 | 37 | | | |
| builtins with traces, `src/cases/run.sh` | 1,128 | 1,128 | | | |
| `front.sh suite` | 55 | | | 55 | |
| `front.sh trees 20` | 2,290 | | | 2,290 | |
| `limits.sh` | 8 | 8 | | 8 | |

- Unit tests: 157 passed with Rattle and 159 with rustc (debug), 0 failed. One test is ignored: it needs nixpkgs.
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
| | peak RSS | 658 MB | 266 MB | 0.404 | 260 MB | 0.395 |
| | page faults | 2,359 | 4,702 | 2.0 | 4,310 | 1.8 |
| | time, all cores | 843 ms | 558 ms | 0.662 | 597 ms | 0.708 |
| nixos-plasma | instructions | 10,918 M | 7,645 M | 0.700 | 8,535 M | 0.782 |
| | cycles | 5,132 M | 3,431 M | 0.669 | 3,772 M | 0.743 |
| | time | 1,214 ms | 886 ms | 0.729 | 958 ms | 0.799 |
| | peak RSS | 788 MB | 363 MB | 0.461 | 356 MB | 0.452 |
| | page faults | 2,890 | 5,875 | 2.0 | 5,425 | 1.9 |
| | time, all cores | 1,234 ms | 808 ms | 0.655 | 883 ms | 0.716 |

- The rows for memory and page faults are newer than the others. With the changes for them, nixos-server needs 5,379 M
  instructions and nixos-plasma 7,716 M (Rattle).
- Page faults and "time, all cores" are medians of 10 runs that were free to use each core, at a load of about 17.
- With `--check off`, the main thread alone needs 4,272 M (server) and 6,532 M (plasma) instructions.
- The peak RSS of the baseline changes between runs: 593 to 658 MB for nixos-server.
- There is no profile build yet. DECISIONS.md 10 wants all tests to pass first.

## Memory

At the end of a run, in MB (Rattle, `--stats` and `/proc/PID/smaps`):

| | nixos-server | nixos-plasma |
|---|---|---|
| objects | 121 | 178 |
| thunks | 55 | 72 |
| texts of small files | 19 | 22 |
| tables: code, shapes, symbols, contexts, positions and others | 38 | 56 |
| helper threads, the heap library, room at the ends of areas | 27 | 30 |
| mapped files and the program | 6 | 5 |
| all | 266 | 363 |

- A table takes its memory in steps with `MADV_POPULATE_WRITE`. This removes page faults, but the system time stays the same
  (0.09 s for nixos-server): most of it is for the zeros in new pages, not for the faults.
- The heap library of Rattle keeps freed blocks with their pages. `table::give_back` returns the pages first.
- A collector does not pay. An experiment marked the heap in a flake with many NixOS systems, after each of the first 8 and
  after number 15. Each time, 53 to 54 % of the bytes for objects and 64 to 65 % of those for thunks were still reachable:
  each result is an attribute of the flake. Only 8 to 9 % of the pages with objects had nothing that is reachable.
- So `--json` uses copies of the process (`json/write.rs`). When the heap has more than 512 MiB, a copy evaluates the next
  attributes or items, and ends when its heap grew by 512 MiB. The same flake, all systems in one command (peak
  RSS of the largest process; for the default, all processes together have a peak of 1.7 GB):

| `NIXEVAL_HEAP_STEP` in MiB | peak RSS | instructions |
|---|---|---|
| no copies | 6.2 GB | 116.9 G |
| 1024 | 2.8 GB | 121.5 G |
| 512, the default | 1.8 GB | 123.2 G |
| 256 | 1.1 GB | 124.8 G |
| 128 | 0.9 GB | 126.5 G |

- The other formats, and a part that is large itself, use no copies. A part that prints a message or fails in a copy is
  evaluated again. A very large `NIXEVAL_HEAP_STEP` turns the copies off.

## Next steps

1. D: decide if `-`, `*`, `/` and `<` must count for the call depth. It needs a check in each of these operations.
2. C, D: the two traces above with a selection.
3. B: decide if the default mode must have the symbol order of Nix.
4. F: downloads. They are the largest part that is missing.
5. Measure again on a quiet machine, and then make the profile build.
