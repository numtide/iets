# Tests against Nix 2.36.0

Each expected result comes from Nix 2.36.0, or from its test suite. The scripts need the paths in `lib.sh`; `RATTLE_HOME`
(default `~/tmp/rattle`) has the baseline binary, the path of nixpkgs and the path of `perf`.

    quick.sh                    builds the program, then runs all of this in about half a minute
    quick.sh BIN                the same for a program that exists, without the unit tests
    status.sh FILE.states..     the cases that fail, by team and state

| Script | What it compares |
|---|---|
| `semantics/run.sh check BIN [NAME..]` | 246 small programs: values, traces, the last error |
| `lang.sh BIN nix` | the language tests of Nix 2.36.0, with positions and traces |
| `lang.sh BIN iets` | the language tests of iets; Nix runs beside BIN |
| `fuzz/run.sh hunt SEED COUNT` | random programs; Nix runs beside our evaluator. See `fuzz/README.md` |
| `cli/run.sh check BIN [REGEX]` | command lines, settings, printer, JSON, XML, exit status |
| `workloads.sh BIN [NAME..]` | hello, three NixOS systems and seven other programs against recorded results |
| `review/run.sh check BIN [REGEX]` | the problems that a review found: 75 shell commands with their complete output. `CASES=caches` is for what the caches keep, such as Git trees |
| `nixpkgs.sh sample BIN` | `drvPath` of 725 names of nixpkgs |
| `nixpkgs.sh BIN [SET]` | `drvPath` of all names of nixpkgs (20 s), or of a set such as `python3Packages` |
| `random-programs.py SEED COUNT BIN..` | random programs about scopes and frames; Nix runs beside each BIN |
| `random-tables.py SEED COUNT BIN` | random TOML documents: the order of the names. `BIG=1` makes large tables |
| `bench.sh BIN [WORKLOAD..]` | instructions, cycles, time and memory on one core against the baseline |
| `wall.py ROUNDS WORKLOADS BIN..` | time and memory with all cores: iets with 1 and 4 workers, and each BIN |

The states of a case: `ok`; `place` (the right message, but other positions or traces); `stderr` (the right value, but other
warnings); `message` (another message); `value`; `exit` (fails and must not, or the reverse); `crash`.

- `STATES=FILE` gives one line for each case: the state, the suite and the name. `quick.sh` makes these files.
- `SHOW=1` prints the differences in `lang.sh` and `cli/run.sh`. The others print them always.
- `WAS=FOLDER quick.sh` names the cases that were good in an earlier run.
- `LOOSE=1` ignores the hash of a store path in `nixpkgs.sh`.

`random-programs.py` needs Python: `nix shell nixpkgs#python3 -c tests/random-programs.py 1 5000 BIN:all`. With `:all`, only
`place` is a normal difference. Without it, a program with two errors can show another one of them (DESIGN.md, section 12).

`sanitize.sh` looks for memory errors: `sanitize.sh thread` builds a program with ThreadSanitizer for `quick.sh`, and
`sanitize.sh miri [TEST..]` runs unit tests under Miri. AddressSanitizer uses the address of the heap for itself, so it needs a
copy with another `BASE` in `word.rs`, and with a full address for each `pc` and `sp` of 32 bits.

- `NIXEVAL_HEAP_STEP=0 quick.sh BIN` tests `--json` with a copy of the process for each attribute and item.

`bench.sh` measures without a cache, or with a warm one: `CHECK=cached FILES=yes bench.sh BIN`. `wall.py` measures both, and an
empty cache, too. Always report iets with one worker and with its default of four.

To add a case, record it from Nix: `cli/run.sh record NIX`, `semantics/run.sh record NIX NAME`, `workloads.sh record NIX NAME`,
`review/run.sh record NIX`.
Never record from this program. `owners` says which team repairs a case.
