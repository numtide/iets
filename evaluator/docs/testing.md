# Tests against Nix 2.36.0

Each expected result comes from Nix 2.36.0, or from its test suite. All scripts are in `tests`. The random tools need Python.

`NIXEVAL_DATA` is a folder with what is not in the repository: `base/nixpkgs-path` and `base/perf-path` (each has one path), a program of iets
for comparisons, `refs/` for results of Nix that take long, and `targets/` for private systems. `lib.sh` has a variable for each of them. There is no
default: a test without its data says `not run`.

    quick.sh [BIN]          all quick suites, in about one minute. Without BIN, it builds the program and runs the unit tests, too
    gate.sh [PART..]        all that has to be right before a merge, one line for each part
    bench.sh BIN            time, instructions and memory of BIN and of iets, with one worker and with the default, cold and warm
    scaling.sh BIN          the same against the number of threads, 1 to 32. QUICK=yes needs about one minute
    limits.sh BIN           full areas of memory, a small address space, no threads
    code.sh OLD.a NEW.a     whether two builds of the library have the same machine code
    count/count.py run ..   the exact number of instructions of each function, with qemu-user. Its text has all forms

`gate.sh instructions` compares with the numbers in `instructions.txt`, so a new rustc that makes the evaluator slower shows, too.

`gate.sh` and `quick.sh` are good if each case is `ok` or `order`, or has the state that the file `known` has for it. The file `starts` has the
cases that may have the state `again`, and `random/TOOL/WAY` for the random tools. A part that could not run is `not run`,
which is not good.

`fuzz/run.sh`, `limits.sh` and `package/memory.py` start each program in a systemd scope with a limit for the memory. `ROOM=3G` is another limit, and
`SLICE=NAME` puts the scopes into a slice.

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
  process, a full heap, full tables, one builtin that needs all memory (`full-native`), much garbage with little memory (`small`), memory that other processes have (`short-memory`), errors that Nix ignores (`ignored`), the price of a small question, helpers that need an answer of the host (`stored`) or that
  work after an error (`after-error`), one session with more errors than the helpers live for (`many-errors`), helpers that wait in the host for ever (`away`), a large second pass (`missing-argument`), random programs in one process with the errors of some
  between them (`session`), an abort inside of a function of the host (`abort`), and a processor that is too old (with `qemu-user`).
- `_NIX_EVAL_CORE_STRESS=N`: a collection at each `N`th place where one is possible, and helpers from the first cell on. For each part of
  `run.sh`, and for a Nix with this library. Nix looks for dead numbers at each of the first 1,000 questions, and then at each 1,000th. A side
  that uses a number that it gave back ends the process with a message.
- `host/known` has the differences that only the library has.

## Suites of `quick.sh`

| Script | What it compares |
|---|---|
| `semantics/run.sh check BIN [NAME..]` | small programs: all output with `--show-trace` |
| `lang.sh BIN nix` | the language tests of Nix 2.36.0 |
| `lang.sh BIN iets` | the language tests of iets. Nix runs once, and its results stay in `$REFS` |
| `cli/run.sh check BIN [REGEX]` | command lines, settings, printer, JSON, XML, exit status, and the form `eval` with a flake |
| `builtins.sh BIN` | the cases about builtins in `crates/eval/src/cases` |
| `review/run.sh check BIN [REGEX]` | the problems that a review found. `CASES=caches` is for what the caches keep, such as Git trees |
| `workloads.sh BIN [NAME..]` | hello, three NixOS systems and seven other programs, with their warnings |
| `nixpkgs.sh sample BIN` | `drvPath` of 725 names of nixpkgs |
| `ways/run.sh check BIN [NAME..]` | programs for threads and a collector, in each way of `ways/ways` |
| `garbage/run.sh check BIN [NAME..]` | programs that make much garbage: the output, and a limit for the memory of each one |
| `names.sh BIN` | the names in the order in which Nix meets them (`NIXEVAL_NAMES=FILE`), with several threads against one thread |
| `ahead/table.py check BIN [CASE..]` | work ahead: constructs that give cells to helpers, each with values that never end, fail or need much. See below |
| `edits/run.sh BIN [REGEX]` | programs before and after a change of a file, a link, a variable, a repository or the cache |

## Slow tests

| Script | What it compares |
|---|---|
| `nixpkgs.sh all BIN` | all of nixpkgs in one process: the JSON byte by byte, and all warnings |
| `nixpkgs.sh BIN [SET]` | each name of nixpkgs, or of a set such as `python3Packages` |
| `hosts.sh BIN` | the systems of private flakes. Its report has only numbers |
| `random/programs.py SEED COUNT BIN..` | programs about scopes and frames |
| `random/regexes.py SEED COUNT BIN` | regular expressions with many loops, alternatives and groups, with `match` and `split` |
| `random/growth.py SEED COUNT BIN` | programs that make texts and lists longer and shorter, from new and from older values |
| `random/items.py SEED COUNT BIN` | programs with many items that share values, in each way: random borders of a collector, too |
| `random/messages.py SEED COUNT BIN` | warnings, traces, errors and printed values inside of builtins that go through many values, in the ways of `random/messages.ways`. All ways must also have the same order of new names |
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
| `package/values.py json\|sets COUNT SEED PACKAGE` | commands about random values, with a Nix with this evaluator: JSON texts, and sets without their attributes. It counts the calls |
| `package/texts.py PACKAGE` | JSON texts of such a Nix: closed pipes, Ctrl-C, bytes that are not UTF-8, copies to the store, literals in a printed value, and all places of errors |
| `package/together.py PACKAGE` | values of such a Nix and of the evaluator in each other, and sessions of `nix repl` with `:r`: with collections, 1 and 8 threads, and an empty and a full cache of code, all at the same time |
| `package/orders.py PACKAGE [answers\|printed\|numbers\|repeated\|results\|reload\|stack\|stop\|busy\|limits]` | what depends on the order of the evaluation, with 1, 2 and 8 threads: answers of Nix in a second pass, which parts of a printed value have a value, sets that Nix visits in the order of its symbols, empty sets that are the same one, a file with an error until `:r`, a full stack at each place between the two evaluators, Ctrl-C between two questions, more output after a new start, many questions while other programs use the processors, and work that must not grow with the square of the number of values |
| `package/soon.py PACKAGE [derivations\|values\|flakes]` | commands with many results, with errors, messages and other kinds of values between them: the helpers begin with all of them, and nobody can see it |
| `package/images.py PACKAGE [private\|wrong\|names\|again]` | the cache of compiled code: no text of a private file, changed images with right hashes, the order of names, and no write that changes nothing |
| `package/settings.py SEED COUNT PACKAGE` | one cache for commands with many different settings |
| `package/expected.py SEED COUNT PACKAGE` | commands that ask for many packages one after the other (`nix-env -qa`, `nix search`, `nix flake show` and `check`), where many of them fail: with 1 and 8 threads, and with a collection at many places |
| `package/asked.py PACKAGE [kinds\|orders\|once\|again\|files\|threads]` | each kind of error in each place that such a command looks at, values of Nix that fail inside of the evaluator, a value that failed before and comes again after another error, files of the store in read-only mode, and a system that gives few threads |
| `package/outside.py PACKAGE` | no system call for a path that Nix does not allow, in restricted and in pure mode (with `strace`, so only on Linux) |
| `package/links.py PACKAGE [once\|turns]` | links to forbidden files that come into an allowed store path during a restricted evaluation: one time, and all the time |
| `package/names.py PACKAGE` | names of files that a file system can change or find in another form, folders that can be read and not searched, and a source whose hash Nix has in its cache |
| `package/starts.py PACKAGE` | a new start of the program with strange arguments, names and files, and an output that has no room |
| `package/memory.py PACKAGE [programs\|again\|jobs\|names\|full\|shared]` | a control group whose memory is full at the start, by another process or by pages of a file: no new start of such a Nix, and all jobs of `nix-eval-jobs`. `again`: programs that need more memory than there is begin again before the system ends them. `names`: a job with very many names in the memory that Nix needs. `full`: a heap that is really full, so `nix-eval-jobs` fails. `shared`: two jobs with one failed value. `NIX_EVAL_JOBS` names one with the libraries of PACKAGE |
| `package/mixed.py SEED COUNT PACKAGE` | random programs with one half in Nix and one half in the evaluator, with a collection at each safe point |
| `front/front.sh PROGRAM check SEED` | the parser and the checks against `nix-instantiate --parse`, and the parts of the front end with each other. `ends` is for the searches at the end of a text |
| `fuzz/run.sh hunt SEED COUNT` | random programs in one process. See `fuzz/README.md` |
| `images FOLDER SEED COUNT FILE..`, a program of `fuzz` | changed images of compiled code with a right hash: no access to a wrong address |
| `sanitize.sh thread` | `quick.sh` with ThreadSanitizer and 8 threads: the races by place, in 5 minutes |
| `sanitize.sh miri` | the unit tests in the file `miri` under Miri. `sanitize.sh miri-all` tries all of them |
| `sanitize.sh order` | small tests of the protocols between threads under Miri, with 16 different orders of the memory accesses. Each needs 6 GB and about 35 s. Miri also sees a missing order as a data race, so this finds the faults `order-..` of `faults/faults_list.py` on each kind of computer |
| `litmus/run.sh` | the hardest protocols as ARM instructions in `herd7`: all orders that the memory model of ARM allows, in some seconds. `litmus/run.sh real` runs them on an ARM processor |
| `platform.sh` | all that a new kind of computer needs, without a path of another one. See its first lines |

`random/items.py reduce SEED WAY BIN` makes the program of a difference small. AddressSanitizer uses the address of the heap for
itself, so it needs a copy with another `BASE` in `word.rs`, and with a full address for each `pc` and `sp` of 32 bits.

## Another kind of computer

`platform.sh` asks the Nix of that computer for all recorded results again. `platform/SYSTEM` has the names of those that may differ from
x86-64 Linux. On Linux for ARM, there are four reasons:

- the name of the system;
- a NaN from `inf - inf`: x86-64 gives it a sign, so Nix prints `-nan` there and `nan` on ARM;
- a range of characters in a regular expression: a `char` of C++ has no sign there, so `[a-é]` is good, and an error on x86-64;
- a full stack: Nix finds it only on x86-64. On ARM, a signal ends it. The evaluator alone always gives the error of x86-64. In the package, a
  full stack of Nix ends the program as Nix does.

Some parts still say BAD there, and no value is wrong:

- two cases of `cli` with `path:./flake#set."a.b"`: the flake has this attribute only for x86-64. Nix then adds "Did you mean text?" to the
  error, and `nixeval eval` does not. The package has the text of Nix;
- on macOS, `ways/copies` and the way `copies` of `random/items.py` are "unused", because the evaluator makes no copies of the process there;
- `errors-of-a-loop` of `garbage` needs more memory than its limit, and on macOS also `set-equal`, `set-names` and `text-trim`, and with 8 threads sometimes `loop-try` (75 to 80 MB, the limit is 76);
- `ways/copies/equal-with-large-results` says "crash" in the part `collections`: a collection and a copy at each place need more than 8 minutes, and the
  limit is 4. It is the same on x86-64;
- also in the part `collections` (x86-64), `ways/copies/many-useless-comparisons` needs 230 s, and the limit is 240 s. With 8 threads,
  `eval-fail-derivation-structuredAttrs-stack-overflow` needs 18 s alone, and the limit is 40 s. On a busy computer, both say "crash";
- `host/run.sh small` with 8 threads sometimes says "evaluator memory is full": 6 of 60 times on x86-64, and 28 of 120 times on the Neoverse N1. A
  package then starts again with one thread. With one thread it was good in 60 of 60 runs;
- `edits/time` says "value" or "test" if its first runs need more than 3 seconds, as on a busy computer;
- on macOS, `garbage` and `ways/cycle-of-items` need a Nix that may use more than 3 GB, and `package/texts.py` needs more than 3 GB itself;
- a computer where the user root has channels gives them in `builtins.nixPath`. `semantics/misc-names` and `nix/eval-okay-search-path` do
  not expect them. Nix has the same result there.

An emulator shows nothing about the order of memory accesses. Its programs need a stack of 64 MB (`ulimit -s 65532`) and `SLOWER=20`.

What ran on real processors, 2026-12-30. All results are those of Nix, except the known differences above:

| | x86-64 Linux, AMD Zen 4 | ARM Linux, Neoverse N1 | macOS, Apple M4 |
|---|---|---|---|
| size of a page | 4 KiB | 4 KiB | 16 KiB |
| the tests of Nix, in the build of the package | 227 good, 7 skipped | 227 good, 7 skipped | 202 good, 32 skipped |
| unit tests | 344 | 344 | 340 |
| `quick.sh` with 1 thread, with 8, and with small tasks | 4,702 cases each | 4,702 cases each | 4,702 cases each |
| nixpkgs | all names, 1 to 16 threads | 1 name of 20, `platform.sh system` | 1 name of 20, `platform.sh system` |
| random programs: heap, threads | 3,000 and 20,000 | 3,000 and 20,000 | 3,000 and 20,000 |
| all scripts in `package/` | yes | yes | yes, without `outside.py` and the part `threads` of `asked.py`, which need Linux |
| order of memory accesses | ThreadSanitizer, but only 21 of the 86 programs of `garbage`, and `sanitize.sh order` | ThreadSanitizer without `ways` and `garbage`, which need hours there, `litmus/run.sh real`, `cargo test real::` | `cargo test real::` |
| `host/run.sh` | yes, also with one processor | yes, without `processors` and `ahead` | the same, without two loops of `stop` that need more than 6 GB there |
| `gate.sh`: `old-processor` and `instructions` | yes | no | no |
| `nix-env -qaP -A haskellPackages --drv-path`, 20 times with 3, 4 and 8 threads | yes | yes | yes |

These ran before the work for large evaluations came in, and not again after it: the other programs of `garbage` with ThreadSanitizer, and
Linux with pages of 16 KiB.

These ran before the repairs for little memory, and not again after them: `ways` and `garbage` with ThreadSanitizer, ThreadSanitizer on ARM,
and `litmus/run.sh real`.

The Neoverse N1 also ran a Linux with pages of 16 KiB: the unit tests, all scripts in `package/`, and `platform.sh eight system random`. The
results are the same. Six cases of `garbage` need more memory than their limit, which is for pages of 4 KiB. Nix needs more there, too.
Linux with pages of 64 KiB never ran.

## With several threads

The program uses 8 threads where it can. So nearly all of these scripts test threads. These
settings change that for each program that a script starts:

- `NIXEVAL_WORKERS=8`: the number of threads. The option `--workers` of `eval` is stronger.
- `NIXEVAL_START=0 NIXEVAL_BATCH=1`: the helpers start at the first cell and not after 100 of them, and each cell with work goes to
  a helper, not a group of 4. A small program tests nothing of the threads without this.

`NIXEVAL_CODE=FOLDER` keeps the compiled code there for the next run. The suites have the same results without a folder, with an empty one and with
a full one. A debug build compiles each unit of an image again, and compares. But `garbage` measures the memory of the first run too, and
there the program itself writes the image. With Nix, a copy of the process does that.

Before a change of `par*`, `team`, `offer`, `heap` or a shared table is ready, `gate.sh` has to be good. Its part `races` uses
ThreadSanitizer, because an x86-64 processor does not show most wrong orders of memory. `sanitize.sh order` finds them with Miri, and
`cargo test real::` finds most of them on an ARM processor.

After a change of `collect*`, or a new field that keeps a word, also write a program for `ways` that fails without the new code. Give it the
line "# often", if a collection has to come between two calls: then it also runs with one at each safe point.
The random programs find less than half of the faults that somebody puts into the threads. So read each such change for races, too.

## Work ahead

Helpers evaluate values that Nix perhaps never needs. Nobody may see this: `crates/eval/src/ahead.rs` has the rule. `ahead/table.py`
makes a program for each construct (`==`, lists after an error, `toJSON`, options of a module) and each poison (an endless loop, a huge text,
a slow regular expression, a pipe, a secret file). In the cases `never`, Nix does not need the poison. In `needed`, it does.

- `check BIN [CASE..]` compares all output with Nix. The limits are the time of Nix and 0.5 s, and the memory of Nix and 300 MB.
  `WAYS="1 2 8 small pauses"` are the numbers of threads, small tasks, and many collections. `SOME=yes` takes the short form.
  `STORE=yes` gives each program a new store, for the small host.
- `calls BIN [BUILTIN..]` gives large values to each builtin and operator, and large files to `import`. A helper has to ask often if it must end.
- `pace BIN [CASE..]` shows the longest time between two questions, for each poison.
- `ahead/cells.py BIN` asks in 2016 programs if a value is equal to itself. The names of a value decide which of its cells are one cell.
  `SOME=yes` takes 224 of them.
- `show CASE` prints a program, and `record NIX [CASE..]` writes the results of Nix.

A new builtin needs an entry in `crates/eval/src/builtins/limits.rs`. A new way to give work to helpers needs a construct in the table.

## States of a case

| State | Meaning |
|---|---|
| `ok` | all output and the exit status are those of Nix |
| `crash` | a signal, or no end in the limit of time |
| `exit`, `value`, `message` | another exit status, another value, another last error |
| `stderr` | the right value with other warnings or traces |
| `order` | all is right, and the lines on stderr are those of Nix, each one as often, in another order. Only with several threads: with one it is `stderr` or `place` |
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
| `spans N`, `effects N` | what the helpers noted for the main thread, and for how many thunks. See `docs/threads.md` |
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
- `SLOWER=30` makes each limit of time longer, for a build with a sanitizer. `LARGER=8` does the same for the limits of memory in `ways`.
- `SLOW=1 ways/run.sh` adds the programs that need much time. `WAYS=FILE` is another file of ways.
- `FIRST` and `NEXT` are options for the first run of a case with edits and for the others; `@` is the folder of the cache.
- `REFS=FOLDER` keeps the results of Nix that take long. `LOOSE=1` ignores the hash of a store path in `nixpkgs.sh`.

## A new case

Record it from Nix, never from this program: `cli/run.sh record NIX`, `semantics/run.sh record NIX NAME`,
`ways/run.sh record NIX NAME`, `garbage/run.sh record NIX NAME`, `review/run.sh record NIX`, `workloads.sh record NIX NAME`. A
case in `edits/cases` needs no record, because Nix runs beside BIN. Look at the result: a case that ends in an error by mistake
proves nothing. A new line in `known` needs a reason below, and one in `starts` needs a reason, too: a real program can
lose half of its time there. `garbage/run.sh compare BIN` shows time and memory of Nix and of BIN.

A unit test takes `testing::eval("1 + 1")`, which gives what `nix-instantiate --eval --strict` prints, or `error: ..`. For more, use
`let (_lock, mut vm) = vm();`. The heap has a fixed address, so the lock must live longer than the evaluator.

## Cases that fail

The file `known` has them. Each other difference makes `quick.sh` and `gate.sh` bad.

| Case | State | Cause |
|---|---|---|
| edits `links-of-a-chain` | exit | A file behind more than 40 links. Nix follows 1,024, but the system follows 40 when the program opens the file |
| semantics `trace-caught-then-thrown`, ways `error-of-caught-value`, `random/items`, `random/packages` | place | An error that `tryEval` caught, and that is thrown again, has the traces of its first evaluation in Nix. Here it has only a part |
| semantics `rec-eq-deep-over` | place | `==` of lists that are nested 10,100 deep: there is no position |
| ways `depth-of-a-chain` | place | The position of "max-call-depth exceeded" |
| iets `eval-fail-regex-backtracking` | unknown | Nix does not end in 20 s, so there is nothing to compare. We give a value |

## Known differences

The random programs and the review found wrong values that no test had noticed. So do not read this list as complete.

- **Call depth.** At exactly the limit, a value or another error can come where Nix has the overflow: 60 of 20,000 random
  programs with `max-call-depth = 7`, and none of 20,000 with 30. The last call of a builtin that calls nothing is not counted.
  With several threads, this can also occur just below the limit.
- **«repeated».** A list or set that contains itself can be shown one level deeper or less deep, in a trace, an error or a
  deep force. 5 of 200,000 programs. One such case is a list that the argument of a builtin makes:
  `builtins.throw (let v = [ v 1 ]; in v)` says `[ [ «repeated» 1 ] 1 ]` in Nix, where the argument is a copy of `v`, and
  `[ «repeated» 1 ]` here. An operator, a function and `builtins.throw v` give the same text as Nix.
- **Late check.** Without `--check all`, a `trace` can print a line before the syntax error of an imported file
  (`docs/decisions.md`, 1). A program that never ends does not report such an error.
- With several threads, a command can write its traces and warnings in another order than Nix (`docs/threads.md`). Which ones, and how often, is exact.
- **An error a second time.** If a value fails in `tryEval` and then again, the second trace has no lines "while calling the
  'X' builtin" from the first time. The same is true for a second import of a file with an error. If Nix itself evaluates this `tryEval`, the
  second trace also has no lines of the way from the value to it.
- **The heap has a limit**: 16 GiB for objects and 8 GiB for thunks that are live, or that a collection cannot free. A text or list
  that a loop makes longer grows in place (`heap/views.rs`), so it needs little memory.
- **Positions.** The position of a set after `removeAttrs` or `intersectAttrs` that keep all names, and of some sets with
  computed names. In an earlier state, 21 of 5,878 errors of random programs had another position or trace.
- A trace inside a dynamic name is not always repeated as often as in Nix.
- The order of names in `fromTOML` is that of Nix with the C++ library of GCC on 64 bits. With another library, such as on
  macOS, Nix itself has another order.
- `nix flake check` goes through a set in the order in which its names came to Nix. In the package this can be another order than in Nix, if the
  evaluation makes the names. So the lines "checking derivation" and the warnings between them can come in another order.
- `-vv` has no lines "hashing" and "copying": in Nix they depend on a cache. `-vvv` writes no more than `-vv`.
- With `NIX_REMOTE=dummy://`, Nix says "is not valid" for a path that it would add. This program reads the file.
- Lines that `git` itself writes, and the warning "could not read HEAD ref" for a folder that is no repository.
- A flake whose lock file is not complete gives no warning "not writing modified lock file".
- A FIFO gives an error at once; Nix waits for a writer.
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


## Open points

- **Garbage from before the code that runs.** If the program itself starts the code for one element after the other, what an earlier element left
  stays until the present one ends. `garbage/elements-with-garbage` needs 812 MB, and Nix 467 MB. Its limit is 900 MB for this reason.
- **Not freed**: what one `derivationStrict` or the output of one XML makes, everything that is there at a `scopedImport`, symbols, contexts, derivations, code.
- **Tiny tasks** are 14 to 35 % slower with several threads than with one (`docs/decisions.md`).
- `random/packages.py` asks each way for more than 50 returns to an older heap, and its expressions give none. So `gate.sh packages` is `BAD` with the text
  "`unused back`", and all values are right.
- **A deep evaluation can start again without need**, if a helper made a chain of more than 1,000 thunks.
- `tests/faults`: the faults `handles-free` and `host-numbers-no-root` name a text that is not in the source any more.
- One TOML file of 84,000 damaged ones gives another message: Nix ends with a stack overflow, because toml11 has a recursion without an end.

## Do the tests find a fault?

`faults/run.py` puts each fault of `faults/faults_list.py` into a copy of the source and runs the test that has to find it. The list says why
some faults have no effect. `random/faults.py` changes any place: the first suites found 150 of 233 such changes, and the tests for the holes find
165. The other 68 are for a reader: speed, memory, counters, and the fast parser, whose doubts go to the exact one.

- A fault in a place that keeps words needs a program in `ways` whose garbage lies before a list or a set that lives. Without that, a
  collection does not move it.
- Some faults need another order of threads. Their tests run up to 12 times.
- A `publish` without `Release`: only `gate.sh races`, `sanitize.sh order` and, on an ARM processor, `cargo test real::` find it.
- Some faults in the collector are found only by the check of a debug build (`gate.sh checks`).

## Wide inputs

Compared one time, before the threads and the collector were there. Later, only the first row, 12 package sets with 85,912 names and 37 private systems
ran again. "Same error" is a name that fails in both programs with the same message.

| Input | Names | Same | Same error | Different |
|---|---|---|---|---|
| nixpkgs x86_64-linux: `drvPath`, `outPath`, `meta` | 28,967 | 28,962 | 5 | 0 |
| aarch64-linux, aarch64-darwin, x86_64-darwin | 85,213 | 84,937 | 274 | 2: the name of the program in the message |
| without aliases, and four other configurations | 112,868 | 112,868 | 0 | 0 |
| pkgsStatic, pkgsMusl, pkgsi686Linux, 86 systems of pkgsCross | 112,617 | 105,530 | 7,002 | 85: endless recursion, noticed at another call |
| 23 other nixpkgs trees | 656,937 | 656,828 | 109 | 0 |
| release jobs, NixOS tests, options, manuals, home-manager | 258,038 | 256,638 | 1,381 | 19: builds or downloads |
| each `.nix` file of nixpkgs alone, `--eval --xml` | 45,800 | 45,767 | 29 | 4 |
| the same, `--parse` | 45,800 | 45,800 | | 0 |
