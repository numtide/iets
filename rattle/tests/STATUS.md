# Status

This is the state of 2026-12-24, after the second package for the threads (A2). The parts about the caches and wide inputs are
from 2026-12-23. The oracle is Nix 2.36.0. "Rattle" is `tools/build.sh o3`, and "rustc" is `cargo build --release`. `README.md`
explains the suites and the states of a case.

## Results

By default, 8 threads evaluate. "Small tasks" is 8 threads with `NIXEVAL_START=0 NIXEVAL_BATCH=1`, where nearly each cell is a
task of its own.

| Suite | Cases | Rattle: 1 thread | default | 8 threads | small tasks | `--check all` | rustc |
|---|---|---|---|---|---|---|---|
| semantics | 278 | 275 | 275 | 275 | 275 | 275 | 275 |
| review | 78 | 78 | 78 | 78 | 78 | 78 | 78 |
| caches | 20 | 20 | 20 | 20 | 20 | 20 | 20 |
| language tests of Nix | 493 | 493 | 493 | 493 | 493 | 493 | 493 |
| language tests of iets | 364 | 363 | 363 | 363 | 363 | 363 | 363 |
| command line | 593 | 593 | 593 | 593 | 593 | 593 | 593 |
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
- The suite `ways` runs 35 programs with 1 thread, with 8, with 16 and small tasks, and with copies of the process. The six
  programs that differ are below.
- The suite `garbage` runs 60 programs that make much garbage. Two of them need more memory than Nix with one thread:
  `loop-fold` (467 MB and 466 MB) and `loop-try` (110 MB and 80 MB). A collector can repair both.
- With 16 threads, nixos-server was right in 100 of 100 runs, and all of nixpkgs in 10 of 10.
- ThreadSanitizer (`gate.sh races`, a build with rustc, 8 threads and small tasks): five runs during package A2, the last two
  with its final code. Four had no report. The fourth had one: the exchange in `par::replace` that fails, against a later
  plain read of the slot (`fill_all`). That is no race, because a failed exchange writes nothing. A small C program gives the
  same report. All quick suites were good, except `edits/time` in the last run: with a load above 100, more than 3 s went by
  before the first result.
- Unit tests: 216 passed with Rattle and 219 with rustc, 0 failed.
- Random programs in one run of `gate.sh`: 3,000 about scopes with both kinds of checks, 3,000 with shared items and 200 with
  packages in each way, 20,000 short ones with 1 and with 8 threads, 800 edits of projects, 80 edits of systems, 1,000 TOML
  documents, and 39,996 of the fuzz tool. The only difference is `random/items` below. One more run of 100,000 short programs
  with 8 threads and small tasks had no wrong value or error; about 12 % of them start again.

`quick.sh` has no case that is not in the files `known` or `starts`.

## Cases that fail

The file `known` has them. Each other difference makes `quick.sh` and `gate.sh` bad.

| Case | State | Cause |
|---|---|---|
| edits `links-of-a-chain` | exit | A file behind more than 40 links. Nix follows 1,024, but the system follows 40 when the program opens the file |
| ways `garbage-20-gb`, only with `SLOW=1` | exit | "evaluator heap is full": there is no collector yet |
| semantics `trace-caught-then-thrown`, ways `error-of-caught-value`, `random/items` | place | An error that `tryEval` caught, and that is thrown again, has the traces of its first evaluation in Nix. Here it has only a part |
| semantics `ctx-errors-path` | place | `path + string` with a context: the position |
| semantics `rec-eq-deep-over` | place | `==` of lists that are nested 10,100 deep: there is no position |
| ways `cycle-of-items`, `depth-of-a-chain` | place | The position of "max-call-depth exceeded": Nix counts `elemAt` and `+` in another way |
| ways `one-warning` | again | See below |
| iets `eval-fail-regex-backtracking` | unknown | Nix does not end in 20 s, so there is nothing to compare. We give a value |

## Several threads

- **New starts.** Some results need the order of a sequential evaluation. Then the program starts again with one thread, and
  all work is done two times. The file `starts` lists the 40 cases that can do it: they have an error in a set whose order
  counts, a text whose order only one thread knows, or a printed cell whose state in Nix is not known. With the default, 11 of
  the 2,933 quick cases do it, and before package A2 it was 190. No workload, no private system and no name of nixpkgs starts
  again.
- **A print of a set or a list without `--strict`** starts again only if a helper took part, and the main thread used something
  in another order than Nix. Before the first helper starts, the order is that of Nix.
- **The depth of a thunk.** A helper writes to each thunk how many calls its evaluation needed (`height.rs`). If this is too much
  at the place where the main thread uses the value first, the program starts again and gives the error of Nix. A short
  evaluation has an estimate that can be too high, so a chain of more than 1,000 thunks can start again without need. The
  largest height in nixos-server and nixos-plasma is 1,933 calls, and an estimate gives at most 4,600 there. The limit is
  10,000.
- **A long comparison starts again.** Without a sequential order, nobody knows if `==` of sets that contain themselves ends.
  So a comparison with very many pairs, after one that is different, starts again.
- **Errors.** After an error, one thread evaluates again what failed, to find the first error of Nix with all its text. After
  nixos-server this took no time that could be measured (275 ms against 273 ms, the best of 15 runs).
- **Memory.** In the worst test, with strings that double and that nobody needs, a helper takes 14 GB where one thread takes
  0.9 GB. If the heap is full, the helper stops, and the main thread goes on.
- **Memory of ordinary systems.** 4 threads need more memory than one, because up to 28 helpers exist, and about 1 MB for each
  one. MEASURED with `--check off` at a load of 40, one thread and the median of 4 threads: nixpkgs-hello 29 and 43 MB (79 MB
  before the caches went with the turn), nixos-server 262 and 300 MB (335), nixos-plasma 355 and 416 MB (485).
- **Memory.** A helper gives up a task that takes more than 512 MB, or more than the main thread has, if the main thread does not
  wait for it. The tasks that it gave away end, too. In the worst test (`unneeded-doubling`, strings that double and that nobody
  needs), 8 threads take 3.7 GB, and one thread 2.5 GB. Before, they took 15.2 GB. An endless recursion through many items
  (`cycle-of-items`) takes 5.5 GB with 8 threads and 2.1 GB with one.
- **Copies of the process.** Only one thread uses them: above 512 MiB of heap, a copy writes each part of a `--json`, and its
  memory goes back at its end. A value that many parts share is computed again in each copy. If the evaluation ends with an
  error after a copy, or shows a cell without a value, it starts again without copies. `NIXEVAL_HEAP_STEP=100000` turns them
  off.
- **Small address spaces.** With `ulimit -v`, there is one thread, because each thread needs its own part of the addresses.
- **A filter that traces.** `builtins.path` gives files to the helpers while its filter runs, in a tree of 64 files or more. If
  the filter prints a trace, or if a file cannot be read, the program starts again with one thread.
- **One thread pays for it**: 2.1 to 2.4 % more instructions for nixpkgs-hello, nixos-server and nixos-plasma than before the
  threads, and at most 3.3 % in the small programs of `synthetic`. PLAN2.md accepts 2 %. Package Q took away 3.2, 3.9 and 10.5 %
  after that, or 10.5, 11.7 and 20.7 % in the build of rustc.
- **One thread pays for it.** Against `c74ca792`, the last program without threads, it needs 3.1 % more instructions for
  nixpkgs-hello, 3.3 % for nixos-server and 3.2 % for nixos-plasma. Two small programs of `synthetic` are above the 3.5 % that
  DECISIONS.md, point 48, accepts: `strings` has 5.1 % and `attrs` 4.6 %. Package A2 added 0.7 to 1.8 % of that.
- **The number of bodies has a limit** (`par::MAX_BODIES`). With more than 3.1 million, the program starts again with one
  thread. All of nixpkgs has 1.28 million with several threads, because each thread leaves a part of its blocks empty.
- **What uses processor time.** With 8 threads, nixos-server needs 1.9 times the cycles of one thread, but 24 % more
  instructions. In a profile of 4,600 million cycles, 160 million were waits for locks, and 200 to 300 million were helpers
  that look for a task before they sleep. Before each thread had its own blocks of code, a third of all cycles were waits for
  the lock of the code. The rest is slower instructions, probably from misses in the caches and from two threads on one core.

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
- **The heap has a limit**: 16 GiB for objects and 8 GiB for thunks, and one process never frees memory. A long loop ends with
  "evaluator heap is full" where Nix gives a value with 0.5 GB. A text or list that a loop makes longer grows in place
  (`heap/views.rs`), so it needs little memory. Numbers, sets and lists that nobody needs any more still stay.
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
  Then references come from the database first, if this user can read it, and from the daemon if they are not there.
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

iets is `iets-rust-c3427aca`: "1" has `--workers 1`, and its default is 4 workers. The new program uses 8 threads. Both have no
cache in the first two tables. The machine has 16 cores with 2 threads each, and other programs always ran there too.

Time in ms against the number of threads, from `scaling.sh` for `338d3aa0`: the median of up to 8 rounds. **Other programs used
30 to 49 % of the machine**, so the times are too long, and the gains with many threads too small. `scaling.csv` has all numbers.

| | 1 | 2 | 4 | 8 | 16 | gain with 8 | processor time: 1 / 8 | memory: 1 / 8 |
|---|---|---|---|---|---|---|---|---|
| nixpkgs-hello | 52 | 56 | 51 | 55 | 64 | 1.0 | 58 / 127 ms | 32 / 124 MB |
| iets | 72 | 54 | 53 | 59 | 70 | 1.2 | 72 / 219 ms | 93 / 215 MB |
| nixos-minimal | 411 | 295 | 214 | 199 | 204 | 2.1 | 479 / 946 ms | 222 / 326 MB |
| iets | 755 | 435 | 283 | 258 | 268 | 2.9 | 753 / 1,400 ms | 571 / 730 MB |
| nixos-server | 601 | 433 | 328 | 294 | 323 | 2.0 | 686 / 1,280 ms | 265 / 395 MB |
| iets | 933 | 570 | 409 | 393 | 403 | 2.4 | 929 / 2,027 ms | 660 / 849 MB |
| nixos-plasma | 898 | 505 | 412 | 342 | 339 | 2.6 | 967 / 1,617 ms | 380 / 505 MB |
| iets | 1,328 | 771 | 464 | 400 | 401 | 3.3 | 1,321 / 2,274 ms | 792 / 1,061 MB |

- **With each number of threads, this program is faster than iets for the three systems.** iets gains more from threads.
- **nixos-server and nixos-minimal gain only 2.0 to 2.3 times from 8 threads.** The aim was 2.5. In 28 % of the time at most two
  threads have work: at the start, and in two parts of about 20 ms in the middle. nixpkgs-hello gains nothing, and takes 4 times
  the memory of one thread.
- The new default against the old one (`f6de4c38` with 4 threads), 11 alternating rounds with `--check off`, others used 39 to
  58 %: nixos-server 383 ms instead of 493 ms, nixos-plasma 384 ms instead of 658 ms. The processor time is 1,303 ms instead of
  1,236 ms, and 1,607 ms instead of 1,764 ms. The memory is 381 MB instead of 340 MB, and 486 MB instead of 485 MB.

With the caches, from `bench.sh` for `de687017`, where the default was 4 threads: the median of 10 rounds, and 3 for all of
nixpkgs. **Other programs used 32 to 62 % of the machine**, so the times are too long, and only the instructions are exact.
"Warm" is the same question again, and "edit" is a new `networking.hostName`.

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

1. A collector (`garbage-20-gb`). It makes the line `borders` in `ways/ways` active.
2. Downloads, submodules, and a lock file in memory. They are the largest part that is missing.
