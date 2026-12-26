# Status

## The branch `core-tables`

`evaluator` (d2b90b96) and the work on the tables that never became smaller: see "Memory". MEASURED on 2026-12-25 against Nix 2.36.0:

- `quick` with 1, 2 and 8 threads and with small tasks: 3,610 cases each, and all are good. The 82 programs of `garbage` stay below 1.3 times the
  memory of Nix with one thread and 1.5 times with several, in each of these runs.
- `collections`: 7,220 cases, good. `heap`: 3,000 programs in 5 ways, no difference. `checks`: the same with 300 programs and a debug build.
- All of nixpkgs in one process and the 37 private systems are equal with 1 and 8 threads. `library`: all 13 parts are good. `units`: 251 tests pass.
- `races` with a collection at each fifth safe point, in parts: it found one race, the count of origins. After the repair there is none.
- Instructions with one thread against `evaluator`: hello -0.33 %, server -0.05 %, plasma -0.12 %, and the four small programs at most +0.20 %.
- One wrong value is repaired: with one thread and several results, `[ b ] == [ c ]` gave true for two functions of their own, after the way back
  to an older heap. `ways/aliases-of-results` shows it, and `evaluator` still has it.

## The branch `evaluator`

One compiler (rustc), and no C. The branch joins `rattle-port` (798f5abf), `rattle-S` (40702043), `rust-R1` (75ea7e6b: the C files in
Rust) and `rust-R2` (a751cd98: speed for rustc). Each number is MEASURED on 2026-12-25 against Nix 2.36.0.

Millions of instructions with one thread, and a cache of checked files:

| After | hello | server | plasma | calls |
|---|---|---|---|---|
| step 1: one test program | 307.79 | 4,110.96 | 6,289.79 | 25.89 |
| step 2: one compiler | 307.80 | 4,111.5 | 6,291.6 | 25.92 |
| step 3: no C | 308.38 | 4,117.3 | 6,299.8 | 25.92 |
| step 4: speed | 301.20 | 3,869.6 | 5,963.8 | 21.63 |

The parts of `gate.sh`, some at a time on 5 to 10 processors beside much other work (`SLOWER=2`), so the times mean nothing. `one-thread`,
`four-threads`, `eight-threads`, `slow`, `items`, `threads`, `packages`, `systems`, `old-processor`, `fuzz`, `fuzz-state`, `repeat-*`, `races`, `miri`,
`nixpkgs` and `hosts` ran with `6677d437`, and all others with `56614c5c`. Between these two, only the text of two messages changed.

- `quick`, `one-thread`, `four-threads`, `eight-threads`, `small-tasks` and `old-processor` have 3,459 to 3,462 cases each, `order` 3,038 and
  `slow` 508. `collections` has 6,924. No case is bad that is not in `known` or `starts`. Under load, one case of `garbage` went over its
  limit of memory in one run, and `eval-okay-fromjson-deep` over its time in one run of `collections`. Both were right in the next run.
- `library` and `one-processor` (in a program with the libraries of Nix): all 13 parts are good. `pipes` is new.
- `races`: ThreadSanitizer finds no race, with the code for AVX2 that we ship, in all quick suites with 8 threads and small tasks.
- `miri`: the 96 tests of the file `miri` pass. `units`: 269 tests pass.
- `faults`: 60 faults on purpose. The tests find the 50 that have an effect. The list says why the others have none.
- `access`: 1,292 answers. 1,148 are equal, and 144 have another name of a file (see below). None gives more than Nix.
- `files`: 20,000 damaged files in the gate, and 110,000 more by hand. The gate has no difference. One TOML file of the others gives another
  message: Nix ends with a stack overflow there, because toml11 has a recursion without an end, and we give an error.
- `scopes`, `growth`, `items`, `threads`, `tables`, `edits`, `systems`, `fuzz`, `fuzz-state`, `limits`, `nixpkgs`, `hosts`, `repeat-server` (100
  of 100) and `repeat-nixpkgs` (10 of 10) are good.
- **`packages` is `BAD`**, as in the base (`fafbbcc8`). Its 200 expressions are right, but the way `back` goes back 0 times there, and its line in
  `ways` asks for more than 50. An expression would need hundreds of packages for that.
- `scaling` has not run: other programs used the computer.

The package of Nix with this source: 227 functional tests of Nix pass, 0 fail, and 7 do not run here. `same.sh -F -C` compares 138 rows with Nix:
136 are equal, and 137 with `-c second`. The others were equal in other runs: `terminal/error` (the order of two writes to a terminal),
`flake/eval-impure` (only Nix said "Broken pipe") and `core/what-a-program-inherits`. The last one lists the open files of a shell while the
shell starts a pipeline: 35 of 3,000 runs of that line without any Nix show the pipe, too. `race.sh` finds no race in 12 commands.

- The program for x86-64-v2 needs 5.9 % (hello), 5.4 % (server) and 8.4 % (plasma) more instructions than the one for x86-64-v3.
- The checks of `heap.rs` and `set.rs` that only a debug build has cost 9.7 % (hello), 20.7 % (server) and 19.0 % (plasma) if a release
  has them, too. So it does not have them.
- Miri found one fault: `Heap` changed the item of a list through a reference that another one had made invalid. It is repaired.
- `random/files.py` found a panic: the text of a damaged derivation that ends with a backslash. It is repaired. It also found two wrong messages:
  a form feed at the end of a line, and TOML with an open array inside an array. Both are repaired.
- `same.sh` found that Nix opened a pipe two times for `readFile` or `hashFile`, and then waited without an end. The base did it, too. Now the
  core keeps the answer. If the core gives the whole evaluation back to Nix, Nix still opens the pipe again.
- `access/run.sh` found that a pure or restricted evaluation could not read the object of `builtins.path { sha256 = ...; }` if the store
  had it already. It is repaired. One difference is left, in `access/known`: an error in a flake in a Git repository shows the store path
  of a file where Nix shows its place in the repository.

With a host, there is still no collection. INTERFACES.md, "The host", says what a collector with a host needs first.

## Before the branch `evaluator`

This is the state of 2026-12-25 for `31c8cd66`: the repair of the words that tables kept, and the collector on all threads, together.
The parts about wide inputs are from 2026-12-23. The oracle is Nix 2.36.0. "Rattle" is another
compiler, which this source does not use any more, and "rustc" is `cargo build --release`. `README.md` explains the suites and the states of
a case.

## Results

By default, 8 threads evaluate. "Small tasks" is 8 threads with `NIXEVAL_START=0 NIXEVAL_BATCH=1`, where nearly each cell is a
task of its own.

| Suite | Cases | Rattle: 1 thread | default | 8 threads | small tasks | `--check all` | rustc |
|---|---|---|---|---|---|---|---|
| semantics | 284 | | 281 | | | | 281 |
| review | 78 | 78 | 78 | 78 | 78 | 78 | 78 |
| caches | 20 | 20 | 20 | 20 | 20 | 20 | 20 |
| language tests of Nix | 493 | 493 | 493 | 493 | 493 | 493 | 493 |
| language tests of iets | 364 | 363 | 363 | 363 | 363 | 363 | 363 |
| command line | 594 | 594 | 594 | 594 | 594 | 594 | 594 |
| builtins, 17 files with 1,415 cases | 17 | 17 | 17 | 17 | 17 | 17 | 17 |
| edits, 61 cases with 4 runs each | 244 | 242 | 242 | 242 | 242 | 242 | 242 |
| garbage, 71 programs with 1 thread and with the default | 142 | 142 | 142 | 138 | 136 | | 141 |
| ways, 59 programs in 7 ways, and 16 of them in 2 more | 453 | 429 | 429 | 429 | 429 | | 429 |
| workloads | 11 | 11 | 11 | 11 | 11 | 11 | 11 |
| nixpkgs, sample | 725 | 725 | 725 | 725 | 725 | 725 | 725 |
| nixpkgs in one process, JSON and warnings | 1 | 1 | 1 | 1 | | | |
| private systems, path and warnings | 37 | 37 | 37 | 37 | | | |
| `limits.sh` | 25 | | 25 | | | | |

- These are the numbers of the program. The library (`crates/embed`) has its own tests in `tests/host/run.sh`.
- All of nixpkgs and the 37 private systems are right with 1, 2, 4, 8 and 16 threads. **The private systems need
  `NIXEVAL_SOURCES`**, folders with the source trees that the flakes lock (`hosts.sh` sets it), because this program downloads
  nothing. Without it, none of the 37 evaluates. Their names and results are not in this repository.
- The suite `ways` runs 59 programs with 1 thread, with 8, with 16 and small tasks, with copies of the process, and with collections
  at many places, with 1 and with 8 threads. 3 more programs are only in `gate.sh slow`. The programs that differ are below.
- The suite `garbage` runs 71 programs that make much garbage. The limit of 9 of them is 605 MB, and of `list-live` 1,505 MB: this is 1.3
  times the memory of Nix. `loop-fold` and `loop-try` also need more than Nix. **This suite is `BAD` with 8 threads and with small
  tasks.** All values are right, but some peaks are over the limit. The numbers in the table are from runs beside other suites:
  - 8 threads, Rattle: `list-equal` 627, `set-of-elements` 613, `text-first-line` 617 and `text-part-of-split` 634 MB.
  - Small tasks, Rattle: the same four with 606 to 635 MB, `text-part-of-match` 816 MB, and `loop-fold` 636 MB, whose limit is 520.
  - rustc: `list-equal` 634 MB with the default, and `loop-fold` 591 MB with small tasks.
  - Alone, with the default: rustc had only `set-of-elements` over the limit, with 606 MB in 2 of 6 runs. Rattle had it in 6 of 6
    runs, with 609 to 629 MB, and in some also `list-equal` (653 MB) or `text-first-line` (612 MB).
  - Alone, with small tasks: `loop-fold` was over the limit in each run, 582 to 636 MB.
- With 16 threads, nixos-server was right in 100 of 100 runs, and all of nixpkgs in 10 of 10.
- `gate.sh collections` runs all quick suites with a collection at each safe point (1 thread), and at each third one (8 threads and
  small tasks). For `8f19af54`, the sample of nixpkgs, the workloads and the 37 private systems were also right with a collection at
  each 1st, 3rd, 7th, 30th and 100th safe point, with 1 and with 8 threads.
- ThreadSanitizer: no race in two runs of all quick suites with 8 threads and small tasks (a build with rustc). The
  second run had a collection at each third safe point. The same again for `31c8cd66`, with one at each fifth safe point. There,
  `garbage` ran in two parts: 21 of its programs in the suite and the other 50 after it.
- Unit tests: 250 passed with Rattle and 253 with rustc, 0 failed.
- Random programs for `31c8cd66`: 3,000 about scopes, 1,000 with texts and lists that grow, 3,000 with shared items, 20,000 short ones
  with several threads, 200 with packages, 800 edits of projects, 80 edits of systems, 1,000 TOML documents, and 39,996 of the fuzz
  tool. The only difference is `random/items` below. For `043554b5`, with another seed, `gate.sh packages` was
  `BAD` with one program: `random/packages` below. Earlier builds give the same trace.

`quick.sh` has no case that is not in the files `known` or `starts`.

**`gate.sh items` is good only because of these two files.** Of 3,000 programs, 17 have another trace than Nix (`known`). With 8 threads
105 start again, with small tasks 686, and after a collection 20 to 41 (`starts`). The values are right. `f6de4c38` had the
same 17 and 686, and 694 with 8 threads. Package A2 had taken the lines out of `starts`, and this merge puts them back and adds the new ways.

## Cases that fail

The file `known` has them. Each other difference makes `quick.sh` and `gate.sh` bad.

| Case | State | Cause |
|---|---|---|
| edits `links-of-a-chain` | exit | A file behind more than 40 links. Nix follows 1,024, but the system follows 40 when the program opens the file |
| semantics `trace-caught-then-thrown`, ways `error-of-caught-value`, `random/items`, `random/packages` | place | An error that `tryEval` caught, and that is thrown again, has the traces of its first evaluation in Nix. Here it has only a part |
| semantics `ctx-errors-path` | place | `path + string` with a context: the position |
| semantics `rec-eq-deep-over` | place | `==` of lists that are nested 10,100 deep: there is no position |
| ways `depth-of-a-chain` | place | The position of "max-call-depth exceeded" |
| ways `one-warning` | again | See below |
| iets `eval-fail-regex-backtracking` | unknown | Nix does not end in 20 s, so there is nothing to compare. We give a value |

## Several threads

- **New starts.** Some results need the order of a sequential evaluation. Then the program starts again with one thread, and
  all work is done two times. The file `starts` lists the cases that can do it: they have an error in a set whose order
  counts, a text whose order only one thread knows, or a printed cell whose state in Nix is not known. No workload, no private
  system and no name of nixpkgs starts again.
- **A print of a set or a list without `--strict`** starts again only if a helper took part, and the main thread used something
  in another order than Nix. Before the first helper starts, the order is that of Nix.
- **The depth of a thunk.** A helper writes to each thunk how many calls its evaluation needed (`height.rs`). If this is too much
  at the place where the main thread uses the value first, the program starts again and gives the error of Nix. A short
  evaluation has an estimate that can be too high, so a chain of more than 1,000 thunks can start again without need. The
  largest height in nixos-server and nixos-plasma is 1,933 calls, and an estimate gives at most 4,600 there. The limit is
  10,000.
- **Values that are too deep for a helper.** After 8 such values, nobody gives work to the helpers until the main thread has nothing
  more to do. Before, a chain of 3,300 derivations took more than 40 s with 4 threads. Now 5,000 take 0.3 s with 1 to 16 threads
  (`ways/chain-of-derivations`).
- **Comparisons.** If the first difference of two sets is not known, helpers evaluate the pairs, and the main thread waits. If this does
  not decide the result, the program starts again with one thread.
- **Errors.** After an error, one thread evaluates again what failed, to find the first error of Nix with all its text.
- **Work that nobody needs.** `ahead.rs` has the rule. All helpers together may be 64 MB and twice the memory of the main thread ahead of
  it, but at most 1 GB. So after much useful work, the program can need up to 1 GB more than Nix for work that nobody needs.
- **Work in another order.** At this limit, the helpers rest until the main thread has used what they made. If it needs other values
  first, the program is as slow as with one thread. All of nixpkgs as JSON needed 21 s instead of 3.5 s in 8 of 19 runs, before the
  helpers took the names in the order of the main thread. So a new walk over many cells has to offer them in its own order.
- **Messages in an unknown order.** `deepSeq` of a set with several warnings starts again with one thread. With all of nixpkgs, this
  takes 18 s with any number of threads.
- **Very many tiny tasks.** With 2 to 8 threads, such a program can need 15 to 40 % more time than with one: the evaluator with several
  threads is slower for each step, also if no helper works. Before, it was up to 9 times.
- **Copies of the process** are only for a small `NIXEVAL_HEAP_STEP`, which the tests use. One thread goes back to an older heap
  now, which needs no second process.
- **Small address spaces.** With `ulimit -v`, there is one thread, because each thread needs its own part of the addresses.
- **A filter that traces.** `builtins.path` gives files to the helpers while its filter runs, in a tree of 64 files or more. If
  the filter prints a trace, or if a file cannot be read, the program starts again with one thread.
- **The number of bodies has a limit** (`par::MAX_BODIES`). With more than 3.1 million, the program starts again with one
  thread. All of nixpkgs has 1.28 million with several threads, because each thread leaves a part of its blocks empty.
- **What uses processor time.** With 8 threads, nixos-server needs 1.9 times the cycles of one thread, but 24 % more
  instructions. In a profile of 4,600 million cycles, 160 million were waits for locks, and 200 to 300 million were helpers
  that look for a task before they sleep. The rest is slower instructions, probably from misses in the caches and from two threads
  on one core. This profile is from package A2.

## Memory

**The library does not collect** (`Collector::is_off`): Nix has words of values from an answer or from a question inside of
another one, and the collector does not know them. All other savings below work there, too.

`collect.rs` frees dead values inside of one evaluation. The first collection comes when the heap has 512 MiB, with several threads
24 MiB more, so an ordinary system does not need it. After that, the goal is what Nix would need for the live values. It does not
grow with the number of threads. A text or a list that a loop makes longer grows in place (`heap/views.rs`). Time and peak for
some programs of `garbage`, from `garbage/run.sh compare` for the branch `core-tables`, beside other work (load 6 to 10). Each value is
equal to the one of Nix. The limit is 1.3 times the peak of Nix with one thread and 1.5 times with several, and no program is above it:

| Program | Nix | 1 thread | default (8) |
|---|---|---|---|
| `text-append` | 1.23 s, 443 MB | 0.01 s, 14 MB | 0.01 s, 14 MB |
| `text-append-kept` | 0.47 s, 967 MB | 0.16 s, 341 MB | 0.16 s, 358 MB |
| `text-versions` | 1.18 s, 469 MB | 0.44 s, 192 MB | 0.46 s, 207 MB |
| `text-part` | 6.66 s, 469 MB | 3.32 s, 578 MB | 0.80 s, 554 MB |
| `text-first-line` | 5.28 s, 466 MB | 3.38 s, 564 MB | 0.87 s, 534 MB |
| `text-part-of-split` | 19.32 s, 466 MB | 3.91 s, 544 MB | 0.89 s, 535 MB |
| `text-part-short` | 1.83 s, 469 MB | 1.12 s, 564 MB | 1.75 s, 604 MB |
| `text-ends` | 3.23 s, 466 MB | 1.92 s, 542 MB | 0.61 s, 533 MB |
| `list-append` | 1.85 s, 3,566 MB | 0.00 s, 9 MB | 0.00 s, 10 MB |
| `list-pipeline` | 0.85 s, 463 MB | 0.31 s, 131 MB | 0.46 s, 273 MB |
| `list-drop` | 1.11 s, 484 MB | 0.28 s, 356 MB | 0.32 s, 364 MB |
| `list-equal` | 4.21 s, 466 MB | 1.83 s, 557 MB | 5.87 s, 571 MB |
| `list-live` | 6.66 s, 1,159 MB | 1.61 s, 962 MB | 2.76 s, 843 MB |
| `loop-count` | 2.07 s, 491 MB | 0.57 s, 340 MB | 0.60 s, 362 MB |
| `loop-primes` | 1.16 s, 473 MB | 0.20 s, 10 MB | 0.39 s, 141 MB |
| `loop-long-chains` | 10.65 s, 1,253 MB | 0.72 s, 818 MB | 0.62 s, 698 MB |
| `loop-late` | 5.92 s, 470 MB | 3.13 s, 556 MB | 4.08 s, 548 MB |
| `loop-fold` | 0.91 s, 467 MB | 0.30 s, 467 MB | 0.42 s, 513 MB |
| `loop-try` | 1.64 s, 81 MB | 0.12 s, 44 MB | 0.17 s, 113 MB |
| `loop-try-text` | 23.76 s, 185 MB | 1.33 s, 90 MB | 1.52 s, 166 MB |
| `loop-try-context` | 15.58 s, 109 MB | 1.48 s, 72 MB | 1.77 s, 120 MB |
| `set-tree` | 0.84 s, 444 MB | 0.20 s, 185 MB | 0.22 s, 212 MB |
| `set-of-elements` | 7.80 s, 469 MB | 4.76 s, 394 MB | 26.47 s, 530 MB |
| `set-equal` | 3.97 s, 468 MB | 1.94 s, 595 MB | 2.62 s, 598 MB |
| `set-names` | 1.43 s, 597 MB | 1.76 s, 249 MB | 2.12 s, 352 MB |
| `set-names-of-fold` | 13.75 s, 466 MB | 2.26 s, 252 MB | 2.27 s, 323 MB |
| `set-updates` | 1.16 s, 545 MB | 2.10 s, 305 MB | 2.51 s, 385 MB |

**`set-of-elements` and `list-equal` were much slower with 8 threads than with one** when this table was made: they have very many tiny
tasks. Now they need 5.1 and 2.0 s with 8 threads, and 5.0 and 1.8 s with one. Tasks that cost less than 10 µs, and cells that cost less
than 0.25 µs, stay with the main thread (`par/costs.rs`).

Large evaluations in one process, medians of 3 rounds, load average 1 to 4. "Without" is the same program with no collection. The JSON is
equal to the one of Nix. This table is for `6b2bfcd2`; "Speed" has the numbers for `31c8cd66` and for Nix:

| Program | Threads | without | with collections | time | instructions |
|---|---|---|---|---|---|
| 16 NixOS systems (`systems`) | 1 | 4.37 s, 1.37 GB | 4.01 s, 0.84 GB | -8 % | -5 % |
| | 4 | 2.03 s, 2.92 GB | 2.28 s, 0.95 GB | +12 % | +6 % |
| | 8 | 1.65 s, 2.96 GB | 1.96 s, 1.15 GB | +19 % | +13 % |
| all of nixpkgs | 1 | 14.25 s, 3.73 GB | 14.59 s, 4.16 GB | +2 % | +11 % |
| | 4 | 5.51 s, 5.53 GB | 4.91 s, 4.05 GB | -11 % | +32 % |
| | 8 | 3.55 s, 5.58 GB | 3.47 s, 4.37 GB | -2 % | +34 % |

With one thread, "without" uses copies of the process to free memory, and its number is the peak of the largest one.

- **With 4 and 8 threads, `systems` pays more than 10 % for its collections.** Of the 0.31 s with 8 threads, about 0.15 s are pauses.
  In the rest, the main thread often works alone, because it is too deep for a collection and the helpers have no more room.
- **More than 1.3 times the memory of Nix:** 200,000 errors that thunks keep need 1.06 times with one thread and 1.56 times with 8 (193 against
  124 MB: each thread takes at least 2 MB of the heap at a time).
- `set-names` and `set-updates` need less memory than Nix, but more time: they make a new list of names for each set.
- With one thread, the evaluator goes back to an older heap between two hosts: `collect/results.rs`. With more threads it
  cannot, because the helpers have parts of the next hosts. In all of nixpkgs there are messages in between, so it cannot either.
- **A collection needs 0.4 to 0.8 s for each GB that lives**, with 4 or 8 threads together, and 2 to 3.4 s of processor time.
  `design/next/parallel-collection.md` has the time of each step.
- A stop of the helpers takes 0.01 to 0.9 ms. If one is inside of a long call of a builtin, it took up to 380 ms.
- **Not freed:** what one `derivationStrict` or the output of one XML makes, and everything that is there at a `scopedImport`. The attributes
  of a derivation can go with `--readonly-mode`.
- What a builtin has when it calls a function stays until this call ends. So garbage from before a long `foldl'` can stay.

A collection also frees shapes (the names of a set, their order, the plans for `//` and patterns), origins (positions) and errors that nothing
has. The other tables only grow. "Worst" is the peak against Nix for a program that does only this, with 1 and 8 threads:

| Table | Grows with | Worst |
|---|---|---|
| Symbols (`sym.rs`), and the log of their order (`rank.rs`) | each new name of an attribute. Parts of texts make at most 131,072 for each thread | 1.23, 1.31. Nix frees none of them, too |
| The numbers of shapes (`shape.rs`). The pages of dead ones go back to the system | each new list of names | 0.54, 0.69 |
| Contexts (`ctx.rs`) and their unions | each new set of store paths | 0.61, 0.71 |
| Derivations (`drv.rs`) | each `derivationStrict` | 0.62, 0.67 |
| Regular expressions | each new expression | 0.56, 0.56 |
| Code, literals, files and their texts, uses of variables | each file, and each `scopedImport` | 0.18, 0.18. Nix keeps the syntax trees, too |
| Hosts of the library: calls, answers, numbers, errors | each question to Nix | not measured |

**With a host, shapes, origins and errors also stay**, because it has no collection. There, only the limit for parts of texts helps. The
memory against Nix is 10.1 times for 25,000 new names in one set, 7.3 times for 6 M errors, 3.0 times for many `//`, and 7.2 times for
a list that loses its first item in each step. 17.5 M sets from `//` fill the table of origins (2^24 entries): the core gives up, and Nix
evaluates alone. In the program itself, this table is full only if so many origins live at the same time.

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

After the merge of the collector, a review put 28 faults into places that keep words, and the suites did not find 13 of them. It also
found three faults that were there. The programs of `ways` whose names end in `garbage`, `results` or `items`, and some more, are for
them. 37 faults, one at a time in a build with rustc:

| Fault | Found by |
|---|---|
| The three of the review: `elem`, the hash of a long text, the origin in `peeled_more` | `ways` |
| Two that were there, too, and that the list in `collect/tables.rs` showed: the copy of the heap after an inner collection, and `scopedImport` in a helper | `ways`, and for the second one a unit test, because `ways` sees it only in 2 of 16 runs |
| A word that a safe point does not name: the separator, the long text, `found`, the keys, `seen` | `ways` |
| A table that `move_tables` leaves out: searches, plans of `removeAttrs`, hashes, texts, origins; and all of them after a way back | `ways` |
| The same for failed thunks and their recipes, and for the tasks of helpers | `ways`, in 5 to 9 of 12 runs, so `gate.sh` with its many runs |
| The word of `tryEval`, handles, `keep_all`, cells of files and messages at a way back, the depth of a value from a helper, two faults in growing views | `ways` |
| Aliases, words on the stack, literals, the identity of a function | `gate.sh collections` |
| A view in the old part of the heap with an owner in the new part | the unit test `an_old_view_keeps_a_new_owner` |
| A `publish` without `Release` | `gate.sh races` only |

After the merge with the collector on all threads, 11 faults in its new code. At first, `ways` found three of them: garbage has to lie
before a list or a set, or a collection does not move it. Two programs are stronger now, and four are new.

| Fault | Found by |
|---|---|
| In `==` and `<` of lists: the words from before the safe point, and a fence that leaves out one operand | `ways` |
| The old word of the attributes in `Drvs::first`; the place of a part that lives alone; a number of an origin that is free two times; an origin that nothing keeps | `ways` |
| Memory that is not clean before a thread uses it | `garbage` |
| The attributes of a dead derivation stay; those in `Drvs::known` keep their old word | only the check of a debug build |
| An entry of a dead origin in the index; the word of a cut owner in a table | nothing, and both have no effect: the index and the texts are compared by content |

Of the first 37, four have no effect that a test could see. `Errors::cycle` always lies before the fence, because only a native call runs while an error is on
its way. A helper never uses its old errors. Tasks that stay after a caught error cost only time. `elem` also looks again after a
collection at an item that has a value: this counts only if another thread makes the symbol at that moment.

After the collector also freed shapes, origins and errors, 14 faults in this code. The suites found two of them. Seven new programs of `ways` and
a unit test find 11, and `faults/faults_list.py` says why the other three do nothing. Two changes of the test mode helped: the entry of a dead
shape changes, and a collection waits for a place that has garbage. With 8 threads there are up to 46 times more collections. `gate.sh heap`
runs `random/heap.py`: 1,200 programs in 5 ways with a release build, and 200 with a debug build, had no difference.

The whole list was run again on `core-tables`: 74 faults, and the tests find the 61 that have an effect. At first they missed seven, because the
better fences and the copies of short parts changed what the old programs did. `ways/results-that-move-the-copy` and
`ways/list-that-its-items-need` are new for two of them. The others needed another test mode: a place with nothing new does not lose its turn.
`pairs-unnamed` and `late-fences` depend on the order of the threads, so their tests run up to 8 and 12 times.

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
- **The heap has a limit**: 16 GiB for objects and 8 GiB for thunks that are live, or that a collection cannot free. A text or list
  that a loop makes longer grows in place (`heap/views.rs`), so it needs little memory.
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
cache in the first table. The machine has 16 cores with 2 threads each, and other programs always ran there too.

The state after the merge, from `scaling.sh`: medians of 10 rounds, 5 for the systems and 3 for nixpkgs. The load average was 1.8 to 3.8,
and other programs used at most 1 % of the machine. Time in ms and memory in MB (10^6 bytes) with 1, 4 and 8 threads:

| | nixos-server | nixos-plasma | 16 systems | all of nixpkgs |
|---|---|---|---|---|
| `31c8cd66`, rustc | 486 / 272 / 216 | 747 / 363 / 295 | 4,181 / 2,399 / 2,085 | 14,299 / 5,008 / 3,376 |
| `31c8cd66`, Rattle | 482 / 265 / 215 | 752 / 343 / 296 | 4,245 / 2,403 / 2,106 | 14,570 / 4,953 / 3,184 |
| `8f19af54`, Rattle | 479 / 264 / 221 | 741 / 346 / 303 | 5,292 / 3,021 / 2,185 | 17,852 / 6,740 / 4,114 |
| `f6de4c38`, Rattle | 494 / 298 / 311 | 782 / 378 / 435 | 4,607 / 2,245 / 2,259 | 14,568 / 5,291 / 3,672 |
| iets | 785 / 323 / 292 | 1,147 / 419 / 339 | 9,008 / 2,928 / 1,922 | 23,808 / 9,466 / 7,149 |
| Nix, one thread | 2,020 | 3,060 | 20,110 | 60,230 |
| Memory: `31c8cd66`, rustc | 261 / 331 / 354 | 371 / 438 / 462 | 880 / 989 / 1,146 | 4,363 / 4,312 / 4,400 |
| `31c8cd66`, Rattle | 265 / 344 / 368 | 377 / 454 / 477 | 897 / 1,023 / 1,250 | 4,433 / 4,338 / 4,276 |
| `8f19af54`, Rattle | 264 / 342 / 370 | 377 / 454 / 480 | 1,502 / 2,227 / 2,689 | 3,426 / 4,331 / 5,562 |
| `f6de4c38`, Rattle | 265 / 342 / 327 | 379 / 508 / 438 | 1,483 / 3,037 / 3,063 | 3,956 / 5,659 / 5,754 |
| iets | 675 / 755 / 847 | 779 / 954 / 1,058 | 5,683 / 5,937 / 6,086 | 10,054 / 10,700 / 10,817 |
| Nix | 704 | 864 | 1,736 | 9,680 |

- The memory of Nix is the median of 3 runs, of 4 for the systems (1,451 to 2,042 MB), and one run for nixpkgs.
- **The systems with 4 threads:** `8f19af54` needs 2.2 GB. An older table here said 3.3 s and 1.68 GB, and this was wrong.
- **What is worse than before:** the systems with 4 threads take 7 % more time than in `f6de4c38`, and nixpkgs with one thread takes
  27 % more memory than in `8f19af54`.
- **For 16 systems with 8 threads, iets is 8 % faster.** It takes 5 times the memory.

The curve for more numbers of threads is older, for `8f19af54`: the median of up to 10 rounds, and 3 for the last two
programs. Other programs used 5 to 17 % of the machine. `scaling.csv` has all numbers.

| | 1 | 2 | 4 | 8 | 16 | gain with 8 | user time: 1 / 8 | memory: 1 / 8 |
|---|---|---|---|---|---|---|---|---|
| nixpkgs-hello | 54 | 51 | 48 | 48 | 57 | 1.1 | 39 / 66 ms | 34 / 62 MB |
| iets | 72 | 54 | 52 | 53 | 62 | 1.4 | 55 / 137 ms | 93 / 210 MB |
| nixos-minimal | 403 | 264 | 185 | 170 | 178 | 2.4 | 398 / 663 ms | 218 / 291 MB |
| iets | 669 | 399 | 257 | 226 | 231 | 3.0 | 609 / 1,097 ms | 572 / 735 MB |
| nixos-server | 533 | 346 | 267 | 223 | 230 | 2.4 | 516 / 882 ms | 264 / 371 MB |
| iets | 841 | 500 | 348 | 307 | 308 | 2.7 | 753 / 1,347 ms | 660 / 835 MB |
| nixos-plasma | 796 | 510 | 364 | 304 | 293 | 2.6 | 762 / 1,224 ms | 376 / 481 MB |
| iets | 1,208 | 707 | 443 | 357 | 351 | 3.4 | 1,102 / 1,806 ms | 791 / 1,046 MB |
| 16 systems | 5,591 | 4,771 | 3,126 | 2,309 | 2,583 | 2.4 | 5,229 / 9,041 ms | 1.5 / 2.7 GB |
| iets | 8,910 | 5,110 | 2,741 | 1,995 | 1,581 | 4.5 | 7,674 / 11,192 ms | 5.7 / 6.1 GB |
| all of nixpkgs | 19,135 | 11,614 | 7,091 | 3,413 | 2,842 | 5.6 | 17,883 / 18,917 ms | 3.4 / 5.6 GB |
| iets | 25,403 | 16,155 | 10,621 | 7,971 | 7,151 | 3.2 | 22,223 / 35,688 ms | 10.1 / 10.8 GB |

- For 16 systems in one process, iets was faster than `8f19af54` with 4 threads or more: 1.6 against 2.3 s at best. `31c8cd66` was
  not measured with 16 threads.
- nixos-server gains 2.4 times from 8 threads. The aim was 2.5. nixpkgs-hello gains almost nothing.
- The gain of nixpkgs with 8 threads is too high: with 1 to 6 threads there are more collections, so the work is not the same.

With the caches, from `bench.sh` for `31c8cd66` with rustc: the median of 8 rounds. Other programs used 1 to 3 % of the machine. The
rows of nixpkgs are older, for `8f19af54` with 3 rounds on a machine with much other work, so their times are too long. "Warm" is
the same question again, and "edit" is a new `networking.hostName`.

| Workload | Cache | 1 thread | default | iets 1 | iets default | instructions: 1 / iets 1 |
|---|---|---|---|---|---|---|
| `1 + 1` | none | 3.9 ms, 13 MB | 4.3 ms, 13 MB | 4.4 ms, 26 MB | 5.2 ms, 51 MB | 0.73 |
| nixpkgs-hello | none | 54 ms, 32 MB | 50 ms, 56 MB | 71 ms, 99 MB | 51 ms, 153 MB | 0.75 |
| | cold / warm | 53 / 54 ms | 47 / 48 ms | 87 / 8 ms | 74 / 8 ms | |
| nixos-server | none | 484 ms, 261 MB | 215 ms, 353 MB | 787 ms, 675 MB | 325 ms, 762 MB | 0.62 |
| | cold / warm | 489 / 481 ms | 219 / 213 ms | 1,029 / 18 ms | 575 / 18 ms | |
| | edit | 484 ms | 215 ms | 701 ms | 297 ms | |
| nixos-plasma | none | 750 ms, 371 MB | 296 ms, 464 MB | 1,149 ms, 779 MB | 418 ms, 944 MB | 0.63 |
| | cold / warm | 753 / 745 ms | 298 / 292 ms | 1,450 / 19 ms | 730 / 20 ms | |
| | edit | 744 ms | 292 ms | 1,059 ms | 399 ms | |
| all of nixpkgs | none | 28.6 s, 3.4 GB | 3.9 s, 5.6 GB | 28.4 s, 10.1 GB | 14.7 s, 10.7 GB | 0.87 |
| | cold / warm | 31.1 / 23.0 s | 4.6 / 3.5 s | 41.3 / 0.04 s | 19.8 / 0.04 s | |

- **The same question again takes 16 to 44 ms in iets**, because it keeps results. This program has nothing like that.
- **`gate.sh instructions` is `BAD` for this merge.** The limit is 0.5 % more, with one thread. Rattle against Rattle:

| | hello | server | plasma | attrs | calls | derivations | strings |
|---|---|---|---|---|---|---|---|
| against `8f19af54` | +0.46 % | +0.92 % | +0.84 % | +2.43 % | +2.97 % | +2.58 % | +1.32 % |
| against `f6de4c38` | -1.38 % | -0.70 % | -7.96 % | +1.86 % | +5.83 % | +2.67 % | -2.56 % |

  The rustc build needs 0.13 to 3.63 % less than the rustc build of `51158178`. There is no rustc build of the other two commits.

## Next steps

`design/PLAN2.md` and `design/DECISIONS.md` have the plan. These come from this merge:

1. A faster evaluator for several threads: claims of thunks need an atomic change also if there is no helper.
2. Less memory over the goal with 8 threads and with small tasks, so that `garbage` is good.
3. Downloads, submodules, and a lock file in memory. They are the largest part that is missing.
