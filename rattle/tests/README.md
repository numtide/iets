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
| `cli/run.sh check BIN [REGEX]` | command lines, settings, printer, JSON, XML, exit status |
| `workloads.sh BIN [NAME..]` | hello, three NixOS systems and seven other programs against recorded results |
| `nixpkgs.sh sample BIN` | `drvPath` of 725 names of nixpkgs |
| `nixpkgs.sh BIN [SET]` | `drvPath` of all names of nixpkgs (20 s), or of a set such as `python3Packages` |
| `bench.sh BIN [WORKLOAD..]` | instructions, cycles, time and memory against the baseline |

The states of a case: `ok`; `place` (the right message, but other positions or traces); `stderr` (the right value, but other
warnings); `message` (another message); `value`; `exit` (fails and must not, or the reverse); `crash`.

- `STATES=FILE` gives one line for each case: the state, the suite and the name. `quick.sh` makes these files.
- `SHOW=1` prints the differences in `lang.sh` and `cli/run.sh`. The others print them always.
- `WAS=FOLDER quick.sh` names the cases that were good in an earlier run.
- `LOOSE=1` ignores the hash of a store path in `nixpkgs.sh`.

- `NIXEVAL_HEAP_STEP=0 quick.sh BIN` tests `--json` with a copy of the process for each attribute and item.

To add a case, record it from Nix: `cli/run.sh record NIX`, `semantics/run.sh record NIX NAME`, `workloads.sh record NIX NAME`.
Never record from this program. `owners` says which team repairs a case.
