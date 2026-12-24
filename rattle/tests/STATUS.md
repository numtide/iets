# Status

This is the state of `rattle-port` on 2026-12-23, after the merge of the threads (package A of the plan), the tests (package F)
and `scaling.sh`. The oracle is Nix 2.36.0. "Rattle" is `tools/build.sh o3`, and "rustc" is `cargo build --release`. `README.md`
explains the suites and the states of a case.

## Results

By default, 4 threads evaluate one result, and 8 a set of many results. "Small tasks" is 8 threads with `NIXEVAL_START=0
NIXEVAL_BATCH=1`, where nearly each cell is a task of its own.

| Suite | Cases | Rattle: 1 thread | default | 8 threads | small tasks | `--check all` | rustc |
|---|---|---|---|---|---|---|---|
| semantics | 271 | 268 | 268 | 268 | 268 | 268 | 268 |
| review | 78 | 78 | 78 | 78 | 78 | 78 | 78 |
| caches | 20 | 20 | 20 | 20 | 20 | 20 | 20 |
| language tests of Nix | 493 | 493 | 493 | 493 | 493 | 493 | 493 |
| language tests of iets | 364 | 363 | 363 | 363 | 363 | 363 | 363 |
| command line | 591 | 591 | 591 | 591 | 591 | 591 | 591 |
| builtins, 17 files with 1,415 cases | 17 | 17 | 17 | 17 | 17 | 17 | 17 |
| edits, 61 cases with 4 runs each | 244 | 242 | 242 | 242 | 242 | 242 | 242 |
| workloads | 11 | 11 | 11 | 11 | 11 | 11 | 11 |
| nixpkgs, sample | 725 | 725 | 725 | 725 | 725 | 725 | 725 |
| nixpkgs in one process, JSON and warnings | 1 | 1 | | 1 | | | |
| private systems, path and warnings | 37 | 37 | | 37 | | | |
| `limits.sh` | 20 | | 20 | | | | |

- All of nixpkgs and the private systems are also right with 2 and with 4 threads. **The private systems need
  `NIXEVAL_SOURCES`**, folders with the source trees that the flakes lock (`hosts.sh` sets it), because this program downloads
  nothing. Without it, none of the 37 evaluates. Their names and results are not in this repository.
- The suite `ways` runs 31 programs with 1 thread, with 8, with 16 and small tasks, with copies of the process, and with collections
  at many places. The six programs that differ are below.
- With 16 threads, nixos-server was right in 100 of 100 runs, and all of nixpkgs in 10 of 10.
- ThreadSanitizer (`gate.sh races`, a build with rustc, 8 threads and small tasks): all quick suites are good, and no program
  had a race.
- Unit tests: 210 passed with Rattle and 213 with rustc, 0 failed.
- Random programs in one run of `gate.sh`: 3,000 about scopes with both kinds of checks, 3,000 with shared items and 200 with
  packages in each way, 20,000 short ones with 1 and with 8 threads, 800 edits of projects, 80 edits of systems, 1,000 TOML
  documents, and 39,996 of the fuzz tool. The only difference is `random/items` below. One more run of 100,000 short programs
  with 8 threads and small tasks had no wrong value or error; 26,627 of them started again.

`quick.sh` has no case that is not in the files `known` or `starts`.

## Cases that fail

The file `known` has them. Each other difference makes `quick.sh` and `gate.sh` bad.

| Case | State | Cause |
|---|---|---|
| ways `depth-of-a-chain`, with small tasks | exit | **A value where Nix has "max-call-depth exceeded".** A helper computed a part of the chain at a lower depth. With larger tasks, only the position differs in most runs |
| edits `links-of-a-chain` | exit | A file behind more than 40 links. Nix follows 1,024, but the system follows 40 when the program opens the file |
| semantics `trace-caught-then-thrown`, ways `error-of-caught-value`, `random/items` | place | An error that `tryEval` caught, and that is thrown again, has the traces of its first evaluation in Nix. Here it has only a part |
| semantics `ctx-errors-path` | place | `path + string` with a context: the position |
| semantics `rec-eq-deep-over` | place | `==` of lists that are nested 10,100 deep: there is no position |
| ways `cycle-of-items`, `depth-of-a-chain` | place | The position of "max-call-depth exceeded": Nix counts `elemAt` and `+` in another way |
| ways `unneeded-endless-memory`, only with `SLOW=1` | memory | Helpers work on a value that nobody needs in the end: 1.7 GB with 8 threads, and 0.7 GB with one |
| ways `one-warning` | again | See below |
| iets `eval-fail-regex-backtracking` | unknown | Nix does not end in 20 s, so there is nothing to compare. We give a value |

## Several threads

- **New starts.** Some results need the order of a sequential evaluation. Then the program starts again with one thread, and
  all work is done two times. The file `starts` lists the 192 cases that can do it: they print or trace a set or a list
  without `--strict`, or they have an error in a set whose order counts. With the default, 190 of the 2,933 quick cases do it.
  No workload, no private system and no name of nixpkgs starts again.
- **Each command that prints a set or a list without `--strict` starts again**, also with `--json`. For a large evaluation
  this costs more than one thread alone.
- **A long comparison starts again.** Without a sequential order, nobody knows if `==` of sets that contain themselves ends.
  So a comparison with very many pairs, after one that is different, starts again. Before `de687017`, the limit counted all
  comparisons of a thread, and all of nixpkgs started again with 2 threads.
- **Errors.** After an error, one thread evaluates again what failed, to find the first error of Nix with all its text. After
  nixos-server this took no time that could be measured (275 ms against 273 ms, the best of 15 runs).
- **Memory.** If the heap is larger than about 0.5 GB and 50 MB for each thread, the helpers end their tasks, and the main thread
  frees what nobody needs. See "Memory".
- **Copies of the process** are only for a small `NIXEVAL_HEAP_STEP`, which the tests use. One thread goes back to an older heap
  now, which needs no second process.
- **Small address spaces.** With `ulimit -v`, there is one thread, because each thread needs its own part of the addresses.
- **One thread pays for it**: 2.1 to 2.4 % more instructions for nixpkgs-hello, nixos-server and nixos-plasma than before the
  threads, and at most 3.3 % in the small programs of `synthetic`. PLAN2.md accepts 2 %.

## Memory

`collect.rs` frees dead values inside of one evaluation. It starts when the heap has 512 MiB, so an ordinary system does not need
it: the code for it costs 0.5 % more instructions for nixpkgs-hello, 0.9 % for nixos-server and 0.8 % for nixos-plasma. Peak in
MiB, `f6de4c38` before and this program after it, each value equal to the one of Nix:

| Program | Nix | before | 1 thread | 4 threads | 8 threads |
|---|---|---|---|---|---|
| sum of 80,000 texts with `foldl'` | 443 | 11,218 | 545 | 711 | 911 |
| the same with 1,000,000 texts | 445 | | 594 | | |
| `foldl'` with `++`, 40,000 items | 441 | 3,064 | 543 | 711 | 911 |
| `foldl'` with `//` | 154 | 19 | 19 | | |
| `genList` with large values that die | 466 | 1,382 | 551 | 969 | 1,007 |
| a tail recursion with 100,000,000 steps | 487 | 3,060 | 543 | 788 | 992 |
| a tree of sums, 2^24 leaves | 470 | 7,946 | 652 | 888 | 1,144 |
| 8,000 lists with 5,000 items, only their lengths live | 464 | 926 | 607 | 1,012 | 998 |
| the same in a `--json` | 467 | 926 | 603 | 1,410 | 1,799 |
| `==` of two such lists of lists | 463 | 1,842 | **1,914** | | |

Large evaluations in one process, wall time and peak, with other programs on up to 40 % of the machine. Without copies of the
process, except where the table says so:

| Program | Nix | before, 1 thread | 1 thread | before, 4 | 4 threads | before, 8 | 8 threads |
|---|---|---|---|---|---|---|---|
| 29 private hosts | 89 s, 13.6 GB | 11.5 s, 6.3 GB | 12.4 s, 2.3 GB | 5.4 s, 6.8 GB | 4.8 to 10 s, 6.5 to 6.9 GB | 5.1 s, 6.9 GB | 6.4 s, 5.9 GB |
| all of nixpkgs | 67 s, 9.7 GB | 14 to 16 s, 5.4 GB; with copies 22 s, 4.0 GB | 20 s, 3.5 GB | 4.0 s, 5.8 GB | 7.3 s, 4.1 GB | 3.0 s, 5.8 GB | 3.3 s, 5.5 GB |

- With one thread, the evaluator goes back to an older heap between two hosts: `collect/results.rs`. With more threads it
  cannot, because the helpers have parts of the next hosts. In all of nixpkgs there are messages in between, so it cannot either.
- **A collection needs about 2 s for each GB that lives**, and it has one thread while the others wait. So with more threads, and
  if much of the new data lives, the next one comes later (`set_goal_after`).
- A stop of the helpers takes 0.01 to 0.3 ms, and at most 4 ms were seen.
- **Not freed:** what one `==`, one `derivationStrict` or the output of one XML makes, symbols, contexts, shapes, origins,
  derivations, imported files, and everything that is there at a `scopedImport`.
- With one thread and with 8, all values of the quick suites were right with a collection at nearly each safe point
  (`NIXEVAL_COLLECT_STRESS=1`). A few cases with a deep recursion needed more than the limit of time.
  1,800 random programs were right with 8 and with 16 threads and collections at random places, and 1,750 with one thread.

## Do the tests find a fault?

`random/faults.py` changed one place of the source in 233 copies that could be built, before the merge of the threads, and the
quick suites had to find it.

- At first they found 150. The missed ones showed holes: the form `eval`, flakes with inputs, characters from U+D000 on in JSON,
  the context of texts from TOML, pipes without spaces, floating outputs, the names of store objects, two revisions in a flake
  reference, and more. Each has a case now, and the suites find 165.
- The other 68 are for a reader: the speed, the memory, counters, probes, and the fast parser, whose doubts go to the exact one.
  No one has proved that each of them is harmless.
- In the prototypes of the plan, `random/items.py` found 14 of 40 faults in the threads and 26 of 40 in the collector, and
  `random/edits.py` 12 of 37 in the images. Most of the others are limits, counters and settings. So a change of the threads
  also needs a reader who looks for races.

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

- This table is from a branch before the merges. Each repair changed the program. After the merge of the threads, only the first
  row ran again (`drvPath`).
- 12 package sets with 85,912 names (python3Packages, perlPackages, kdePackages, linuxPackages, haskellPackages, rPackages,
  vimPlugins, emacsPackages, ocamlPackages, texlivePackages, rubyPackages, luaPackages) had equal `drvPath`s before the threads.

## Known differences

The random programs and the review found wrong values that no test had noticed. So do not read this list as complete.

- **Call depth.** At exactly the limit, a value or another error can come where Nix has the overflow: 60 of 20,000 random
  programs with `max-call-depth = 7`, and none of 20,000 with 30. The last call of a builtin that calls nothing is not counted.
  With several threads, this can also occur just below the limit.
- **«repeated».** A list or set that contains itself can be shown one level deeper or less deep, in a trace, an error or a
  deep force. 5 of 200,000 programs.
- **Late check.** Without `--check all`, a `trace` can print a line before the syntax error of an imported file (DECISIONS.md,
  point 1). A program that never ends does not report such an error.
- A command that succeeds can write its traces and warnings in another order than Nix, without `--check all`.
- **An error a second time.** If a value fails in `tryEval` and then again, the second trace has no lines "while calling the
  'X' builtin" from the first time. The same is true for a second import of a file with an error.
- **The heap has a limit**: 16 GiB for objects and 8 GiB for thunks that are live, or that a collection cannot free.
- **Positions.** The position of a set after `removeAttrs` or `intersectAttrs` that keep all names, and of some sets with
  computed names. In an earlier state, 21 of 5,878 errors of random programs had another position or trace.
- A trace inside a dynamic name is not always repeated as often as in Nix.
- The order of names in `fromTOML` is that of Nix with the C++ library of GCC on 64 bits. With another library, such as on
  macOS, Nix itself has another order.
- `-vv` has no lines "hashing" and "copying": in Nix they depend on a cache. `-vvv` writes no more than `-vv`.
- With `NIX_REMOTE=dummy://`, Nix says "is not valid" for a path that it would add. This program reads the file.
- Lines that `git` itself writes, and the warning "could not read HEAD ref" for a folder that is no repository.
- A flake whose lock file is not complete gives no warning "not writing modified lock file".
- A FIFO gives an error at once; Nix waits for a writer.
- With `ulimit -s 64`, the Rattle build ends with status 133 before `main`. It starts with `ulimit -v 2800000`, but not with
  2500000. Nix starts with 2000000.
- More than about 16.7 million different constants in one program give "table of constants is full". More than about 3 million
  functions in one program start the evaluation again with one thread.

## Not supported

These give an error that starts with "not supported yet": downloads (also `fetchTarball` and `fetchurl` without a known hash,
and flakes that are not local), builds during the evaluation, the fetch of a Mercurial repository, `fetchClosure`, `outputOf`,
submodules and LFS of Git, Git URLs of the form `host:path`, repositories without a work tree, rules for `export-ignore`
that `git` and libgit2 can read differently, `restrict-eval`, and `nix-instantiate` without `--eval`, `--parse`
or `--find-file`. A flake with inputs needs a complete `flake.lock`: this program never makes one. An entry of `NIX_PATH` that
is a URL is ignored with the warning that Nix writes when a download fails.

## Stores

`--store` comes before the setting `store`, and this before `NIX_REMOTE`. Without them it is `auto`. The first question opens
the store.

- `auto`: the database in the state folder, if this user can write there. Else the daemon, if its socket exists.
- `daemon` and `unix://PATH`, with `NIX_DAEMON_SOCKET_PATH` and `NIX_STATE_DIR`: the daemon.
- `local`: this program reads the SQLite file itself, also while others write to it. Nix writes to it at the start. So
  `local` works here for a user without the right to write, where Nix stops with "Permission denied".
- `dummy://`: a store without objects.
- Other stores (`ssh`, `http`, `file`, `s3`, `local-overlay`) give "not supported yet" at the first question.

A store with an error, or without a daemon, gives a text from `readFile` no references, as in Nix. All other questions fail
with the message of Nix. So a NixOS system evaluates without a daemon with `dummy://`, and also with `daemon`.

An error in the address of a store, such as a relative path or an unknown word after `?`, is not seen. Nix stops, or warns.

The SQLite reader takes no lock. It reads again if a file changed meanwhile, and it sees this from the size and the time. 84
reads beside a program that wrote 1,040 paths were right.

The files of a store with another `root` are not found. A socket path with more than 107 bytes is an error here.


## Speed

iets is `iets-rust-c3427aca`: "1" has `--workers 1`, and its default is 4 workers. The new program uses 4 threads for one
result, and 8 for all of nixpkgs. Both have no cache in the first two tables. The machine has 16 cores with 2 threads each,
and other programs always ran there too.

Time in ms against the number of threads, from `scaling.sh` for `b26767d1`: the median of up to 10 rounds. Other programs used
1 to 17 % of the machine, and for all of nixpkgs 14 to 42 %. `scaling.csv` has all numbers.

| | 1 | 2 | 3 | 4 | 6 | 8 | 12 | 16 | 24 | 32 | best gain |
|---|---|---|---|---|---|---|---|---|---|---|---|
| nixpkgs-hello | 57 | 57 | 56 | 52 | 46 | 49 | 51 | 59 | 65 | | 1.2 |
| iets | 72 | 60 | 57 | 45 | 54 | 54 | 59 | 64 | 70 | 78 | 1.6 |
| nixos-minimal | 371 | 278 | 230 | 204 | 205 | 196 | 196 | 208 | 222 | 252 | 1.9 |
| iets | 631 | 373 | 287 | 245 | 214 | 209 | 212 | 220 | 230 | 243 | 3.0 |
| nixos-server | 519 | 383 | 326 | 289 | 326 | 331 | 302 | 284 | 293 | 315 | 1.8 |
| iets | 820 | 482 | 383 | 338 | 305 | 304 | 298 | 305 | 315 | 325 | 2.8 |
| nixos-plasma | 844 | 528 | 435 | 394 | 459 | 455 | 405 | 378 | 373 | 402 | 2.3 |
| iets | 1,201 | 704 | 547 | 437 | 371 | 356 | 344 | 344 | 352 | 365 | 3.5 |
| systems (16 hosts) | 4,759 | 2,948 | 2,348 | 2,308 | 2,171 | 2,141 | 2,329 | 2,156 | 2,439 | 2,819 | 2.2 |
| iets | 7,841 | 4,374 | 3,048 | 2,380 | 1,794 | 1,480 | 1,230 | 1,145 | 1,162 | 1,253 | 6.9 |
| all of nixpkgs | 17,570? | | 5,470? | 4,330 | 3,165 | 2,918 | 2,445 | 2,140? | 2,290? | 2,375 | 7 to 8 |
| iets | 27,440? | 16,160? | 11,830 | 10,443 | 8,630? | 7,723? | 7,673 | 7,723? | 8,648? | 8,444 | 3.6 |

"?": less than two runs without much foreign load.

- **Against iets with the same number of threads**, this program is faster up to 4 threads, except for nixpkgs-hello with 4.
  **With 6 threads or more, iets is faster for nixos-plasma and for many hosts, and from 6 to 12 for nixos-server.** For all
  of nixpkgs, this program is 2.4 to 3.8 times faster with 4 threads and more.
- **One system does not gain from more than 4 threads.** Only the main thread starts more helpers when some wait, and it can
  wait itself. A build that starts all helpers at once has 270 ms instead of 320 ms for nixos-server with 8 threads, and 339
  ms instead of 430 ms for nixos-plasma (medians of 15 and 9 alternating rounds, load 8). It needs 34 to 42 % more processor
  time and 21 to 26 % more memory. The next package must do this better.
- **The merged program is not clearly slower than prototype P** (`d43edcc1`), which PLAN2.md measured with a gain of 1.87. In
  two series of alternating runs with `--check off`, nixos-server had 542 and 526 ms in P with one thread, and 528 and 524 ms
  here. With 4 threads, P had 291 and 295 ms, and this program 318 and 292 ms. So the gain is 1.86 and 1.78 for P, and 1.66
  and 1.79 here. With 8 threads P is 13 to 20 % faster, for the reason above.

With the caches, from `bench.sh` for `de687017`: the median of 10 rounds, and 3 for all of nixpkgs. **Other programs used 32
to 62 % of the machine**, so the times are too long, and only the instructions are exact. "Warm" is the same question again,
and "edit" is a new `networking.hostName`.

| Workload | Cache | 1 thread | default | iets 1 | iets default | instructions: 1 / iets 1 |
|---|---|---|---|---|---|---|
| `1 + 1` | none | 3.7 ms, 14 MB | 4.6 ms, 17 MB | 5.4 ms, 26 MB | 6.6 ms, 52 MB | 0.67 |
| nixpkgs-hello | none | 56 ms, 33 MB | 56 ms, 81 MB | 74 ms, 103 MB | 60 ms, 155 MB | 0.74 |
| | cold / warm | 70 / 64 ms | 67 / 69 ms | 118 / 9 ms | 108 / 8 ms | |
| nixos-server | none | 614 ms, 269 MB | 414 ms, 361 MB | 943 ms, 675 MB | 440 ms, 753 MB | 0.60 |
| | cold / warm | 588 / 538 ms | 295 / 413 ms | 1,174 / 19 ms | 588 / 17 ms | |
| | edit | 579 ms | 360 ms | 832 ms | 418 ms | |
| nixos-plasma | none | 955 ms, 379 MB | 468 ms, 508 MB | 1,368 ms, 792 MB | 500 ms, 955 MB | 0.66 |
| | cold / warm | 920 / 923 ms | 420 / 451 ms | 1,650 / 19 ms | 995 / 18 ms | |
| | edit | 938 ms | 438 ms | 1,251 ms | 456 ms | |
| all of nixpkgs | none | 22.6 s, 4.0 GB | 3.6 s, 5.8 GB | 38.0 s, 10.1 GB | 14.0 s, 10.7 GB | 0.55 |
| | cold / warm | 18.7 / 20.8 s | 3.6 / 3.7 s | 28.4 / 0.05 s | 16.9 / 0.06 s | |

- **The same question again takes 8 to 60 ms in iets**, because it keeps results. This program has nothing like that.
- The rows "none" of nixpkgs-hello and of the two systems are from a second series of 15 rounds. Compare only the programs in
  one row: the load changed between the rows. The table above has better times.
- All of nixpkgs with 2 threads needs 112.7 G instructions since `de687017`, and 157.5 G before, when it started again.
- A profile gave 5.5 % fewer cycles before the threads. It is not measured again.

## Next steps

`design/PLAN2.md` and `design/DECISIONS.md` have the plan. These come from this merge:

1. Better scaling for one system: each thread can start a helper, all threads stay on one L3 cache (DECISIONS.md, point 36).
2. A command that prints a set or a list without `--strict` can start with one thread at once. Today it does all its work twice.
3. A depth for each thunk, so that `depth-of-a-chain` is right with small tasks.
4. A safe point in `==`, and a collection that several threads do together.
5. Downloads, submodules, and a lock file in memory. They are the largest part that is missing.
