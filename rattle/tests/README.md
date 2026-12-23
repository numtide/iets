# Tests against Nix 2.36.0

Each expected result comes from Nix 2.36.0, or from its test suite. The scripts need the paths in `lib.sh`; `RATTLE_HOME`
(default `~/tmp/rattle`) has the baseline binary, the path of nixpkgs and the path of `perf`.

    quick.sh                    builds the program, then runs all of this in about half a minute
    quick.sh BIN                the same for a program that exists, without the unit tests
    status.sh FILE.states..     the cases that fail, by team and state

| Script | What it compares |
|---|---|
| `semantics/run.sh check BIN [NAME..]` | 261 small programs: values, traces, the last error |
| `recorded.sh BIN` | 1,415 expressions about the builtins: values, texts, traces |
| `lang.sh BIN nix` | the language tests of Nix 2.36.0, with positions and traces |
| `lang.sh BIN iets` | the language tests of iets; Nix runs beside BIN |
| `fuzz/run.sh hunt SEED COUNT` | random programs; Nix runs beside our evaluator. See `fuzz/README.md` |
| `cli/run.sh check BIN [REGEX]` | command lines, settings, printer, JSON, XML, exit status |
| `workloads.sh BIN [NAME..]` | hello, three NixOS systems and seven other programs against recorded results |
| `review/run.sh check BIN [REGEX]` | the problems that a review found: 78 shell commands with their complete output. `CASES=caches` is for what the caches keep, such as Git trees |
| `nixpkgs.sh sample BIN` | `drvPath` of 725 names of nixpkgs |
| `nixpkgs.sh BIN [SET]` | `drvPath` of all names of nixpkgs (20 s), or of a set such as `python3Packages` |
| `random-programs.py SEED COUNT BIN..` | random programs about scopes and frames; Nix runs beside each BIN |
| `random-tables.py SEED COUNT BIN` | random TOML documents: the order of the names. `BIG=1` makes large tables |
| `bench.sh BIN [WORKLOAD..]` | instructions, cycles, time and memory on one core against the baseline |
| `wall.py ROUNDS WORKLOADS BIN..` | time and memory with all cores: iets and each BIN, with 1 and with 4 threads |

The states of a case: `ok`; `place` (the right message, but other positions or traces); `stderr` (the right value, but other
warnings); `message` (another message); `value`; `exit` (fails and must not, or the reverse); `crash`.

- `STATES=FILE` gives one line for each case: the state, the suite and the name. `quick.sh` makes these files.
- `SHOW=1` prints the differences in `lang.sh` and `cli/run.sh`. The others print them always.
- `WAS=FOLDER quick.sh` names the cases that were good in an earlier run.
- `LOOSE=1` ignores the hash of a store path in `nixpkgs.sh`.

## With several threads

The program uses 4 threads where it can, so all of these scripts test threads. `workloads.sh` counts instructions with one thread,
and `bench.sh` has one core, so also one thread. These variables change the threads of each program that a script starts:

- `NIXEVAL_WORKERS=8`: the number of threads. The option `--workers` of `eval` is stronger.
- `NIXEVAL_START=0 NIXEVAL_BATCH=1`: the helpers start at the first cell and not after 100 of them, and each cell with work goes to
  a helper, not a group of 4. A small program tests nothing of the threads without this.
- `NIXEVAL_STARTS=FILE`: a line for each second pass and each new start, with its reason.

Before a change of `par*`, `team`, `offer`, `heap` or a shared table is ready, `quick.sh BIN` must be good with 1, 4, 8 and 16
threads, several times, `sanitize.sh thread` may show no race, and `fuzz/threads.py 1 100000 BIN` no difference. `quick.sh`
writes `NAME.starts`, and it fails if a workload or a name of nixpkgs needs a new start: that is a loss of all the time
before it.

`random-programs.py` needs Python: `nix shell nixpkgs#python3 -c tests/random-programs.py 1 5000 BIN:all`. With `:all`, only
`place` is a normal difference. Without it, a program with two errors can show another one of them (DESIGN.md, section 12).

`sanitize.sh` looks for memory errors: `sanitize.sh thread` builds the program with ThreadSanitizer, runs `quick.sh` with 8 threads,
and counts the races by place (5 minutes). `sanitize.sh miri [TEST..]` runs unit tests under Miri. AddressSanitizer uses the address of the heap for itself, so it needs a
copy with another `BASE` in `word.rs`, and with a full address for each `pc` and `sp` of 32 bits.

- `NIXEVAL_HEAP_STEP=0 quick.sh BIN` tests `--json` with a copy of the process for each attribute and item.

`bench.sh` measures without a cache, or with a warm one: `CHECK=cached FILES=yes bench.sh BIN`. `wall.py` measures both, and an
empty cache, too. Compare one thread with one worker of iets, and four with four.

To add a case, record it from Nix: `cli/run.sh record NIX`, `semantics/run.sh record NIX NAME`, `workloads.sh record NIX NAME`,
`review/run.sh record NIX`.
Never record from this program. `owners` says which team repairs a case.
