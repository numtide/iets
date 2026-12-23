# Tests against Nix 2.36.0

Each expected result comes from Nix 2.36.0, or from its test suite. The scripts need the paths in `lib.sh`; `RATTLE_HOME`
(default `~/tmp/rattle`) has the baseline binary, the path of nixpkgs and the path of `perf`. The random tools need Python:
`nix shell nixpkgs#python3`.

    quick.sh [BIN]          all quick suites, in about 15 seconds. Without BIN, it builds the program and runs the unit tests, too
    gate.sh [PART..]        all that has to be right before a merge, one line for each part
    bench.sh BIN            time, instructions and memory of BIN and of iets, with one worker and with the default, cold and warm
    status.sh FILE.states.. the cases that fail, by team and state

`gate.sh` and `quick.sh` are good if each case is `ok` or has the state that the file `known` has for it. The file `starts` has the
cases that may have the state `again`. A part that could not run is `not run`, which is not good.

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
| `edits/run.sh BIN [REGEX]` | programs before and after a change of a file, a link, a variable, a repository or the cache |

## Slow tests

| Script | What it compares |
|---|---|
| `nixpkgs.sh all BIN` | all of nixpkgs in one process: the JSON byte by byte, and all warnings |
| `nixpkgs.sh BIN [SET]` | each name of nixpkgs, or of a set such as `python3Packages` |
| `hosts.sh BIN` | the systems of private flakes. Its report has only numbers |
| `random/programs.py SEED COUNT BIN..` | programs about scopes and frames |
| `random/items.py SEED COUNT BIN` | programs with many items that share values, in each way: random borders of a collector, too |
| `random/threads.py SEED COUNT BIN` | short programs with many errors, with one thread and with 8, without Nix. `FUZZ=PROGRAM` takes those of `fuzz` |
| `random/tables.py SEED COUNT BIN` | TOML documents: the order of the names. `BIG=1` makes large tables |
| `random/packages.py SEED COUNT BIN` | errors and texts in packages of nixpkgs, in each way |
| `random/edits.py SEED COUNT BIN` | random projects with random edits, one after the other with one cache |
| `random/edits.py nixos SEED COUNT BIN` | random edits of a NixOS configuration, against an empty cache and against Nix |
| `random/faults.py SEED COUNT` | nothing: it puts faults into the source, and the suites have to find them |
| `fuzz/run.sh hunt SEED COUNT` | random programs in one process. See `fuzz/README.md` |
| `sanitize.sh thread` | `quick.sh` with ThreadSanitizer and 8 threads: the races by place, in 5 minutes |
| `sanitize.sh miri [TEST..]` | unit tests under Miri |

`random/items.py reduce SEED WAY BIN` makes the program of a difference small. AddressSanitizer uses the address of the heap for
itself, so it needs a copy with another `BASE` in `word.rs`, and with a full address for each `pc` and `sp` of 32 bits.

## With several threads

The program uses 4 threads where it can, and 8 for a set of many results. So nearly all of these scripts test threads. These
settings change that for each program that a script starts:

- `NIXEVAL_WORKERS=8`: the number of threads. The option `--workers` of `eval` is stronger.
- `NIXEVAL_START=0 NIXEVAL_BATCH=1`: the helpers start at the first cell and not after 100 of them, and each cell with work goes to
  a helper, not a group of 4. A small program tests nothing of the threads without this.

Before a change of `par*`, `team`, `offer`, `heap` or a shared table is ready, `gate.sh` has to be good, and also `gate.sh races`.
The random programs find less than half of the faults that somebody puts into the threads. So read each such change for races, too.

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
| `kept N` | results that came from an earlier run |

A line that starts with `#` is for people. Without these counts, a setting that has no effect any more looks good. So a line of
`ways/ways` can need `tasks>1000`, and `NEED='kept>20'` is for `edits/run.sh` and `random/edits.py`.

## Settings

- `STATES=FILE` gives one line for each case: the state, the suite and the name. `quick.sh` makes these files.
- `SHOW=1` prints the differences in `lang.sh` and `cli/run.sh`. The others print them always.
- `WAS=FOLDER quick.sh` names the cases that were good in an earlier run. `PARTS="cli edits" quick.sh BIN` runs only these.
- `OPTIONS="--check all" quick.sh BIN` puts options in front of the arguments of each evaluation.
- `NIXEVAL_WORKERS=8 quick.sh BIN` and other settings of the evaluator go to each evaluation.
- `SLOWER=30` makes each limit of time longer, for a build with a sanitizer.
- `SLOW=1 ways/run.sh` adds the programs that need much time. `WAYS=FILE` is another file of ways.
- `FIRST` and `NEXT` are options for the first run of a case with edits and for the others; `@` is the folder of the cache.
- `REFS=FOLDER` keeps the results of Nix that take long. `LOOSE=1` ignores the hash of a store path in `nixpkgs.sh`.

## A new case

Record it from Nix, never from this program: `cli/run.sh record NIX`, `semantics/run.sh record NIX NAME`,
`ways/run.sh record NIX NAME`, `review/run.sh record NIX`, `workloads.sh record NIX NAME`. A case in `edits/cases` needs no
record, because Nix runs beside BIN. Look at the result: a case that ends in an error by mistake proves nothing. A new line in
`known` needs a reason in `STATUS.md`, and one in `starts` needs a reason, too: a real program can lose half of its time there.
