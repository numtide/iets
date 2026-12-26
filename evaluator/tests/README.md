# Tests against Nix 2.36.0

Each expected result comes from Nix 2.36.0, or from its test suite. The scripts need the paths in `lib.sh`. The folder
`NIXEVAL_DATA` has the baseline program, the path of nixpkgs and the path of `perf`. It has no default: a test without it says `not run`. The random tools need Python:
`nix shell nixpkgs#python3`.

    quick.sh [BIN]          all quick suites, in about 15 seconds. Without BIN, it builds the program and runs the unit tests, too
    gate.sh [PART..]        all that has to be right before a merge, one line for each part
    bench.sh BIN            time, instructions and memory of BIN and of iets, with one worker and with the default, cold and warm
    scaling.sh BIN          the same against the number of threads, 1 to 32. QUICK=yes needs about one minute
    status.sh FILE.states.. the cases that fail, by team and state
    code.sh OLD.a NEW.a     whether two builds of the library have the same machine code
    count/count.py run ..   the exact number of instructions of each function, with qemu-user. Its text has all forms

`gate.sh instructions` compares with the numbers in `instructions.txt`, so a new rustc that makes the evaluator slower shows, too.

`gate.sh` and `quick.sh` are good if each case is `ok` or has the state that the file `known` has for it. The file `starts` has the
cases that may have the state `again`, and `random/TOOL/WAY` for the random tools. A part that could not run is `not run`,
which is not good.

## Speed against the number of threads

`scaling.sh BIN [WORKLOAD..]` runs BIN and iets with 1, 2, 3, 4, 6, 8, 12, 16, 24 and 32 threads in alternation. First it proves
that the setting works, for a set of many results and for one result: it counts the threads that run at the same time, and stops
if there are more than N, or only one. The last lines give the best number of threads and the part of the work that is not
parallel (Amdahl's law, up to 8 threads). The workload `systems` is 16 NixOS hosts in one set, and there BIN also runs with
copies of the process, if it can make them.

- `QUICK=yes` is the short form, and `gate.sh scaling` runs it. It is information, never good or `BAD`.
- `PLACE=packed` fills one L3 cache after the other. Without it, the system places the threads. `CPUS=0-7,16-23 PLACE=packed`
  stays in one L3 cache, and takes the second hardware threads after the 8 cores.
- With one thread, the evaluator can also forget the values of finished results if the heap is large. This costs time, so the
  speedup for `systems` and `nixpkgs` is too good.
- `RECORD=yes COMMIT=c2301133` writes the numbers of a commit to `scaling.csv`. `scaling.sh commits` lists the commits, and
  `scaling.sh compare OLD NEW` shows two side by side. Look at the rows of iets first: they show how equal the conditions were.
- `!` means less than two undisturbed runs. Do not use such a row; `RECORD=yes` leaves it out. `RAW=FILE ADD=yes` adds more
  runs to those of an earlier call.
- `MORE='before=BIN2' ONLY='nixeval;before'` compares two builds in one alternation. That is better than the history for a small
  difference, because other programs disturb both in the same way.

## The library in Nix

`host/run.sh LIBRARY` tests `eval_core.h`. `host/host.cc` is a small `nix-instantiate --eval` with the libraries of Nix 2.36.0 and the
bridge `host/bridge.hh`. The bridge of the product is in the tree of Nix; this one is only as fast and as complete as the tests
need. LIBRARY is `target/release/libnixcore.a` (`cargo build --release -p embed`).

- `language` and `workloads` are suites of `quick.sh`. They are good only if the log says that the evaluator did the work.
- `ONE_PROCESSOR=yes host/run.sh` gives each process one processor. Then the evaluator has one thread and checks each file first.
- The other parts are for what only a library has: a stop in each kind of loop, a copy of the process, many starts and ends in one
  process, a full heap, the price of a small question, and a processor that is too old (with `qemu-user`).
- `host/known` has the differences that only the library has.

## Suites of `quick.sh`

| Script | What it compares |
|---|---|
| `semantics/run.sh check BIN [NAME..]` | small programs: all output with `--show-trace` |
| `lang.sh BIN nix` | the language tests of Nix 2.36.0 |
| `lang.sh BIN iets` | the language tests of iets. Nix runs once, and its results stay in `$REFS` |
| `cli/run.sh check BIN [REGEX]` | command lines, settings, printer, JSON, XML, exit status, and the form `eval` with a flake |
| `builtins.sh BIN` | the cases about builtins in `../crates/eval/src/cases` |
| `review/run.sh check BIN [REGEX]` | the problems that a review found. `CASES=caches` is for what the caches keep, such as Git trees |
| `workloads.sh BIN [NAME..]` | hello, three NixOS systems and seven other programs, with their warnings |
| `nixpkgs.sh sample BIN` | `drvPath` of 725 names of nixpkgs |
| `ways/run.sh check BIN [NAME..]` | programs for threads, copies and a collector, in each way of `ways/ways` |
| `garbage/run.sh check BIN [NAME..]` | programs that make much garbage: the output, and a limit for the memory of each one |
| `ahead/table.py check BIN [CASE..]` | work ahead: constructs that give cells to helpers, each with values that never end, fail or need much. See below |
| `edits/run.sh BIN [REGEX]` | programs before and after a change of a file, a link, a variable, a repository or the cache |

## Slow tests

| Script | What it compares |
|---|---|
| `nixpkgs.sh all BIN` | all of nixpkgs in one process: the JSON byte by byte, and all warnings |
| `nixpkgs.sh BIN [SET]` | each name of nixpkgs, or of a set such as `python3Packages` |
| `hosts.sh BIN` | the systems of private flakes. Its report has only numbers |
| `random/programs.py SEED COUNT BIN..` | programs about scopes and frames |
| `random/growth.py SEED COUNT BIN` | programs that make texts and lists longer and shorter, from new and from older values |
| `random/items.py SEED COUNT BIN` | programs with many items that share values, in each way: random borders of a collector, too |
| `random/heap.py SEED COUNT BIN` | programs with all kinds of objects, in the ways of `random/heap.ways`: collections in many places. Also for a debug build, with `LIMIT=120` |
| `random/threads.py SEED COUNT BIN` | short programs with many errors, with one thread and with 8, without Nix. `FUZZ=PROGRAM` takes those of `fuzz` |
| `random/tables.py SEED COUNT BIN` | TOML documents: the order of the names. `BIG=1` makes large tables |
| `random/packages.py SEED COUNT BIN` | errors and texts in packages of nixpkgs, in each way |
| `random/edits.py SEED COUNT BIN` | random projects with random edits, one after the other with one cache |
| `random/edits.py nixos SEED COUNT BIN` | random edits of a NixOS configuration, against an empty cache and against Nix |
| `random/files.py SEED COUNT BIN` | damaged JSON, TOML, source and lock files: the program always says something, and the same as Nix |
| `random/faults.py SEED COUNT` | nothing: it puts faults into the source, and the suites have to find them |
| `faults/run.py [NAME..]` | the same for chosen faults: `faults/faults_list.py` says which test finds each one |
| `access/run.sh PACKAGE` | what an expression, a repository or a flake can read and start, against a Nix with this evaluator |
| `fuzz/run.sh hunt SEED COUNT` | random programs in one process. See `fuzz/README.md` |
| `sanitize.sh thread` | `quick.sh` with ThreadSanitizer and 8 threads: the races by place, in 5 minutes |
| `sanitize.sh miri` | the unit tests in the file `miri` under Miri. `sanitize.sh miri-all` tries all of them |

`random/items.py reduce SEED WAY BIN` makes the program of a difference small. AddressSanitizer uses the address of the heap for
itself, so it needs a copy with another `BASE` in `word.rs`, and with a full address for each `pc` and `sp` of 32 bits.

## With several threads

The program uses 8 threads where it can. So nearly all of these scripts test threads. These
settings change that for each program that a script starts:

- `NIXEVAL_WORKERS=8`: the number of threads. The option `--workers` of `eval` is stronger.
- `NIXEVAL_START=0 NIXEVAL_BATCH=1`: the helpers start at the first cell and not after 100 of them, and each cell with work goes to
  a helper, not a group of 4. A small program tests nothing of the threads without this.

Before a change of `par*`, `team`, `offer`, `heap` or a shared table is ready, `gate.sh` has to be good. Its last part is `races`: only
ThreadSanitizer finds a wrong order of memory, because the processors of the tests do not show it.

After a change of `collect*`, or a new field that keeps a word, also write a program for `ways` that fails without the new code. Give it the
line "# often", if a collection has to come between two calls: then it also runs with one at each safe point.
The random programs find less than half of the faults that somebody puts into the threads. So read each such change for races, too.

## Work ahead

Helpers evaluate values that Nix perhaps never needs. Nobody may see this: `../crates/eval/src/ahead.rs` has the rule. `ahead/table.py`
makes a program for each construct (`==`, lists after an error, `toJSON`, options of a module) and each poison (an endless loop, a huge text,
a slow regular expression, a pipe, a secret file). In the cases `never`, Nix does not need the poison. In `needed`, it does.

- `check BIN [CASE..]` compares all output with Nix. The limits are the time of Nix and 0.5 s, and the memory of Nix and 300 MB.
  `WAYS="1 2 8 small pauses"` are the numbers of threads, small tasks, and many collections. `SOME=yes` takes the short form.
  `STORE=yes` gives each program a new store, for the small host.
- `calls BIN [BUILTIN..]` gives large values to each builtin and operator. A helper has to ask often if it must end.
- `pace BIN [CASE..]` shows the longest time between two questions, for each poison.
- `ahead/cells.py BIN` asks in 2016 programs if a value is equal to itself. Only the order of Nix tells which names have one cell.
  `SOME=yes` takes 224 of them.
- `show CASE` prints a program, and `record NIX [CASE..]` writes the results of Nix.

A new builtin needs an entry in `../crates/eval/src/builtins/limits.rs`. A new way to give work to helpers needs a construct in the table.

## States of a case

| State | Meaning |
|---|---|
| `ok` | all output and the exit status are those of Nix |
| `crash` | a signal, or no end in the limit of time |
| `exit`, `value`, `message` | another exit status, another value, another last error |
| `stderr` | the right value with other warnings or traces |
| `order` | the right value, and the same warnings in another order |
| `place` | the right error with another position or trace |
| `again` | all is right, but the evaluation started again |
| `memory`, `idle`, `unused` | all is right, but it needs too much memory, used no helper, or a setting had no effect |
| `unknown` | Nix has no result in the limit of time, so nothing is compared |
| `test` | the case is wrong: it does not prove what it says |

## What the evaluator has to count

`NIXEVAL_COUNTS=FILE` makes the evaluator add lines to a file at its end, also after an error. The suites need these:

| Line | Meaning |
|---|---|
| `threads N` | the number of threads |
| `tasks N` | tasks that helper threads did |
| `again REASON` | the evaluation started again with one thread. REASON is `order`, `error` (in a file) or `code` |
| `copies N` | copies of the process that made a part of the output |
| `collections N` | runs of the collector |
| `returns N` | how often the evaluator went back to an older heap between two results |
| `kept N` | results that came from an earlier run |
| `lost N` | how often a helper with no more room kept its cells |
| `longest-work N` | only with `NIXEVAL_PACE=1`: the longest processor time of a helper between two questions, without the system, in µs |
| `unasked N` | the same: how often an operation took more memory than it may without a question |

A line that starts with `#` is for people. Without these counts, a setting that has no effect any more looks good. So a line of
`ways/ways` can need `tasks>1000`, and `NEED='kept>20'` is for `edits/run.sh` and `random/edits.py`.

## Settings

- `STATES=FILE` gives one line for each case: the state, the suite and the name. `quick.sh` makes these files.
- `SHOW=1` prints the differences in `lang.sh` and `cli/run.sh`. The others print them always.
- `WAS=FOLDER quick.sh` names the cases that were good in an earlier run. `PARTS="cli edits" quick.sh BIN` runs only these.
- `OPTIONS="--check all" quick.sh BIN` puts options in front of the arguments of each evaluation.
- `NIXEVAL_COLLECT_STRESS=N` frees all that is possible at each `N`-th safe point, and fills it with a pattern. They come more rarely
  for a large heap. If nothing is new at such a place, the next one with something new gets a collection, too. After 200,000 safe
  points, 10,000 collections or 4 GiB of collected parts, only the size of the heap counts. Cases with an error have the state `again` then.
- `NIXEVAL_WORKERS=8 quick.sh BIN` and other settings of the evaluator go to each evaluation.
- `SLOWER=30` makes each limit of time longer, for a build with a sanitizer.
- `SLOW=1 ways/run.sh` adds the programs that need much time. `WAYS=FILE` is another file of ways.
- `FIRST` and `NEXT` are options for the first run of a case with edits and for the others; `@` is the folder of the cache.
- `REFS=FOLDER` keeps the results of Nix that take long. `LOOSE=1` ignores the hash of a store path in `nixpkgs.sh`.

## A new case

Record it from Nix, never from this program: `cli/run.sh record NIX`, `semantics/run.sh record NIX NAME`,
`ways/run.sh record NIX NAME`, `garbage/run.sh record NIX NAME`, `review/run.sh record NIX`, `workloads.sh record NIX NAME`. A
case in `edits/cases` needs no record, because Nix runs beside BIN. Look at the result: a case that ends in an error by mistake
proves nothing. A new line in `known` needs a reason in `STATUS.md`, and one in `starts` needs a reason, too: a real program can
lose half of its time there. `garbage/run.sh compare BIN` shows time and memory of Nix and of BIN.
