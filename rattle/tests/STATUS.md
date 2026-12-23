# Status

This is the state of `rattle-port` on 2026-12-23, after the merge of the branches V1, V2, V3 (correct results), S1, S2 and S3
(memory, checks, speed). The oracle is Nix 2.36.0. "Rattle" is `tools/build.sh o3`, "profile" is the same with a profile
(`tools/README.md`), and "debug" is `cargo build`, which verifies each unit of code. `README.md` explains the suites.

## Results

| Suite | Cases | Rattle | profile | debug |
|---|---|---|---|---|
| semantics | 246 | 246 | 246 | 246 |
| language tests of Nix | 493 | 493 | 493 | 493 |
| language tests of iets | 364 | 363 | 363 | 363 |
| command line | 435 | 435 | 435 | 435 |
| workloads | 11 | 11 | 11 | 11 |
| nixpkgs, sample | 725 | 725 | 725 | 725 |
| nixpkgs, all names at the top | 28,967 | 28,967 | 28,967 | |
| nixpkgs, 12 package sets | 85,912 | 85,912 | 85,912 | |
| private hosts, one process each | 37 | 37 | 37 | |
| private hosts, all of a repository in one process | 36 | 36 | 36 | 7 of 7 |
| builtins with traces, `src/cases/run.sh` | 1,315 | 1,315 | 1,315 | |
| `limits.sh` | 20 | 20 | 20 | |
| `front.sh suite` | 55 | 55 | | |
| `front.sh trees` | 45,800 | 45,800 | | |

- The first six rows are the same with `--check helpers`, `all` and `cached`. With Rattle and with the profile, they are also
  the same with a copy of the process for each attribute (`NIXEVAL_HEAP_STEP=0`).
- The one case that fails is `eval-fail-regex-backtracking`. It has no result to compare: Nix does not end in 5 s.
- Unit tests: 186 passed with Rattle and 189 with rustc, 0 failed. One test is ignored: it needs nixpkgs.
- Random programs, `fuzz/run.sh`: 620,000 with 8 new seeds. Two differed. One is repaired. The other was a trace line that
  only the test program for many programs lost; the command line is right. The last 200,000 ran on this state: 0 different.
- Random programs, `random-programs.py`: 30,000, each with two modes. One differed: how often a value that contains itself is
  shown.
- Random texts for the checks, `front.sh fuzz`: 280,000, 0 different. The last 80,000 ran on this state.
- The package sets are python3Packages, perlPackages, kdePackages, linuxPackages, haskellPackages, rPackages, vimPlugins,
  emacsPackages, ocamlPackages, texlivePackages, rubyPackages and luaPackages. A name is equal if its `drvPath` or its error
  is equal.
- The private hosts are compared by their `drvPath`. Their names and results are not in this repository.
- ThreadSanitizer, AddressSanitizer and Miri found nothing in V3, before the merge of S1, S2 and S3. They did not run again.

## Several threads

This part is from the branch `rattle-A` on 2026-12-23. The tables above and below are from the state before it, with one thread.
By default, 4 threads evaluate one result, and 8 a set of many results. Equal means: the same bytes as Nix.

| Test | Threads | Result |
|---|---|---|
| `quick.sh`, each cell a task (`NIXEVAL_START=0 NIXEVAL_BATCH=1`) | 8; 16 | 4 and 2 runs: as with one thread |
| `quick.sh` with the defaults | 1; 4 | 1 and 4 runs: as with one thread |
| `quick.sh` with ThreadSanitizer, each cell a task | 8 | as with one thread, 0 races |
| nixos-server | 16 | 100 of 100 runs equal |
| nixpkgs, all names at the top, `--json` | 16 | 10 of 10 runs equal, also the messages |
| the same | 1, 4, 8 | equal |
| private hosts, one process each | 1, 4, 8 | 37 of 37 |
| private hosts, 29 in one process | 1, 4, 8, 16 | the same result |

- **New starts.** No workload and no name of nixpkgs starts again with one thread. In the small tests, 113 runs do: they print
  or trace a set with cells that have no value yet. A warning below `deepSeq` of a large set does it, too.
- **Errors.** The second pass costs less than 1 % on nixos-server.
- **Call depth.** With several threads, a recursion that ends just below `max-call-depth` can give a value where Nix has the
  overflow, because a helper computed a part of it at a lower depth.
- **Memory.** A helper can work on a value that nobody needs in the end. In the worst test, with strings that double, this takes
  14 GB where one thread takes 0.9 GB. If the heap is full, the helper stops, and the main thread goes on.
- **Memory of `--json`.** With several threads, there are no copies of the process. So the 29 hosts need 6.7 GB and not 1.7 GB.

`wall.py`, 10 rounds, 16 processors, a load of 8 to 13 from other programs, no cache, medians:

| | nixpkgs-hello | nixos-minimal | nixos-server | nixos-plasma |
|---|---|---|---|---|
| iets, 1 worker | 67 ms, 103 MB | 642 ms, 561 MB | 822 ms, 656 MB | 1,454 ms, 782 MB |
| Rattle, 1 thread | 50 ms, 32 MB | 405 ms, 221 MB | 548 ms, 269 MB | 1,056 ms, 376 MB |
| iets, 4 workers | 47 ms, 155 MB | 247 ms, 650 MB | 336 ms, 751 MB | 565 ms, 954 MB |
| Rattle, 4 threads | 45 ms, 66 MB | 193 ms, 319 MB | 282 ms, 346 MB | 445 ms, 512 MB |

| | 1 thread | 4 | 8 | 16 |
|---|---|---|---|---|
| nixpkgs, all names at the top, `--json` | 21.5 s, 3.8 GB | 4.6 s, 5.6 GB | 2.7 s, 5.7 GB | 2.2 to 2.9 s, 5.8 GB |
| 29 private hosts, `--json` | 14.0 s, 1.7 GB | 5.5 s, 6.7 GB | 4.1 s, 6.7 GB | 3.5 s, 6.8 GB |

With one thread, nixos-server needs 2 % more instructions than before the threads, and the same time (578 ms, 15 rounds).

## Wide inputs

"Same error" is a name that fails in both programs with the same message. The rest is in the last column. This comparison
is from V2, before the merges. Only the first row ran again (`drvPath`).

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

## Known differences

No wrong value is known, except at the last level of the call depth.

- **Call depth.** At exactly the limit, a value or another error can come where Nix has the overflow: 2 of 40,000 random
  programs with `max-call-depth = 30`, and none with 1000. The last call of a builtin that calls nothing is not counted.
- **«repeated».** A list or set that contains itself can be shown one level deeper or less deep, in a trace, an error or a
  deep force. 5 of 200,000 programs.
- **Late check.** Without `--check all`, a `trace` can print a line before the syntax error of an imported file (DECISIONS.md,
  point 1). A program that never ends does not report such an error. If the end of a value was not clear, the evaluation
  starts again, and each `trace` prints a second time (V3 found this; it did not occur in the tests).
- **Positions.** 21 of 5,878 errors of random programs have another position or trace. Nearly all are overflows of the stack.
- The order of names in `fromTOML` and `fetchTree` comes from a hash table of C++ in Nix. Only errors and traces show it.
- `-vv` has no lines "hashing" and "copying": in Nix they depend on a cache. `-vvv` writes no more than `-vv`.
- Lines that `git` itself writes can differ.
- With `NIX_REMOTE=dummy://`, Nix says "is not valid" for a path that it would add. This program reads the file.
- A FIFO gives an error at once; Nix waits for a writer.
- With `ulimit -s 64`, the Rattle build ends with status 133 before `main`. It starts with `ulimit -v 2800000`, but not with
  2500000. Nix starts with 2000000.
- More than about 16.7 million different constants in one program give "table of constants is full".

## Not supported

These give an error that starts with "not supported yet": downloads (also `fetchTarball` and `fetchurl` without a known hash,
and flakes that are not local), builds during the evaluation, the fetch of a Mercurial repository, `fetchClosure`, `outputOf`,
submodules and LFS of Git, Git URLs of the form `host:path`, `restrict-eval`, and `nix-instantiate` without `--eval`, `--parse`
or `--find-file`. A flake with inputs needs a complete `flake.lock`: this program never makes one. An entry of `NIX_PATH` that
is a URL is ignored with the warning that Nix writes when a download fails.

## Speed

The machine has 32 processors and was quiet: a load of 2 to 7, most of it from these runs. The baseline is
`iets-rust-c3427aca`. Its default is 4 workers. "Cold" is without any cache. "Warm" has the check cache here, and the compiled files (`ir`) in iets.

These numbers are from before the threads: this program evaluates with one thread here, and only the check of files has helper
threads. Then iets with 4 workers needs less time: 0.5 to 0.6 times on NixOS systems. See "Several threads" for now.

`wall.py`, 10 rounds, 16 processors, medians: wall time, processor time, peak RSS.

| | nixpkgs-hello | nixos-minimal | nixos-server | nixos-plasma |
|---|---|---|---|---|
| iets, 1 worker, cold | 60 ms, 60, 103 MB | 614 ms, 612, 561 MB | 772 ms, 769, 658 MB | 1,147 ms, 1,141, 781 MB |
| iets, 1 worker, warm | 51 ms, 51, 81 MB | 500 ms, 498, 505 MB | 656 ms, 653, 614 MB | 1,026 ms, 1,021, 790 MB |
| iets, 4 workers, cold | 42 ms, 109, 155 MB | 226 ms, 781, 646 MB | 302 ms, 1,019, 764 MB | 397 ms, 1,403, 957 MB |
| iets, 4 workers, warm | 33 ms, 89, 141 MB | 192 ms, 662, 575 MB | 266 ms, 884, 687 MB | 361 ms, 1,267, 893 MB |
| Rattle, cold | 46 ms, 51, 32 MB | 358 ms, 395, 224 MB | 478 ms, 520, 265 MB | 753 ms, 800, 377 MB |
| Rattle, warm | 45 ms, 45, 30 MB | 356 ms, 336, 215 MB | 472 ms, 452, 263 MB | 750 ms, 727, 371 MB |
| profile, cold | 43 ms, 48, 31 MB | 342 ms, 378, 223 MB | 453 ms, 492, 264 MB | 718 ms, 763, 376 MB |
| profile, warm | 42 ms, 42, 30 MB | 338 ms, 318, 214 MB | 452 ms, 430, 263 MB | 715 ms, 692, 371 MB |

- The first run with an empty check cache, which also writes it, is as fast as one without a cache.
- With more than one core, the check cache saves processor time, but almost no wall time: the checks run beside the evaluation.

`bench.sh`, 8 rounds, one core, iets with 1 worker. The ratios are this program to iets with the same kind of cache.

| | instructions | iets | ratio | with profile | cycles, ratio | with profile |
|---|---|---|---|---|---|---|
| nixpkgs-hello, cold | 331 M | 462 M | 0.72 | 0.67 | 0.74 | 0.70 |
| nixpkgs-hello, warm | 292 M | 332 M | 0.88 | 0.83 | 0.89 | 0.82 |
| nixos-minimal, cold | 3,520 M | 6,144 M | 0.57 | 0.56 | 0.59 | 0.55 |
| nixos-minimal, warm | 2,949 M | 4,529 M | 0.65 | 0.64 | 0.66 | 0.62 |
| nixos-server, cold | 4,407 M | 7,565 M | 0.58 | 0.57 | 0.60 | 0.57 |
| nixos-server, warm | 3,820 M | 5,909 M | 0.65 | 0.64 | 0.67 | 0.62 |
| nixos-plasma, cold | 7,012 M | 10,919 M | 0.64 | 0.63 | 0.65 | 0.61 |
| nixos-plasma, warm | 6,388 M | 9,191 M | 0.70 | 0.68 | 0.69 | 0.65 |

All hosts of a private repository in one process, `--json`, medians of 3 runs, no iets cache, warm check cache:

| | 7 hosts | processor time | memory | 29 hosts | processor time | memory |
|---|---|---|---|---|---|---|
| iets, 1 worker | 4.92 s | 4.88 s | 3.2 GB | 19.6 s | 19.5 s | 12.3 GB |
| iets, 4 workers | 1.53 s | 5.7 s | 3.5 GB | 6.3 s | 23.2 s | 12.9 GB |
| Rattle | 2.67 s | 2.66 s | 1.3 GB | 10.3 s | 10.3 s | 1.8 GB |
| profile | 2.56 s | 2.54 s | 1.3 GB | 10.0 s | 9.9 s | 1.8 GB |

- The memory is the peak RSS of the largest process. Above 512 MiB of heap, this program evaluates each part of a `--json`
  in a copy of itself, and the copy ends. `NIXEVAL_HEAP_STEP=100000` turns the copies off. Then the 7 hosts need 1.5 GB, and
  the 29 hosts 6.3 GB. The time is about the same.
- The profile gives 5.5 % fewer cycles and 5 % less wall time than the same build without it. On nixos-server, 5 placements of
  the code gave 1,929 M cycles against 2,040 M. The step takes 10 s, but it needs a changed compiler, and an old profile gives
  less. So use it for a release and for a comparison with other programs, not for each commit.
- nixos-server has 17,700 page faults (iets: 2,300), but only 7,400 of them are traps. I think that the rest are the pages
  that `MADV_POPULATE_WRITE` prepares. Both programs use huge pages. The system time is 0.08 s here and 0.10 s in iets.
- About 20 ms of each NixOS run wait for the Nix daemon. A text of nixpkgs has parts that look like hashes of store
  paths, so `readFile` asks for the references of nixpkgs.
- nixos-plasma pays about 900 M instructions for the exact order of names. Without that order, one case of `==` had a wrong value.

## Next steps

`design/PLAN2.md` has the plan: more threads for one evaluation, memory that one process frees, and images of an evaluation.
These come from this merge:

1. The order of names: evaluate first, and look for the order only after an error, a message or a `false`. I guess that this
   saves 10 % on nixos-plasma.
2. Ask the daemon on the helper thread, before the result is needed.
3. Downloads, submodules, and a lock file in memory. They are the largest part that is missing.
4. Run the sanitizers again on this state.
5. Old files of the check cache stay in `$XDG_CACHE_HOME/nixeval`. Each is smaller than 1 MB, and nothing deletes them.
