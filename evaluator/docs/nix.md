# The evaluator inside of Nix

Nix 2.36.0 with this library stays an ordinary Nix. The library computes, and Nix does all the rest: it reads files, downloads, builds,
writes, prints and has the settings.

    commands, libcmd, libflake     no change
    EvalState, printers            some hooks
      |  ExprParseFile::eval       each file goes through here
    bridge  src/libexpr/eval-core/ values, errors, positions, the writer thread
      |  eval_core.h               C, two tables of functions
    desk                           the same thread, on a stack of 1 GiB
    evaluator                      no effects of its own

`crates/embed/eval_core.h` has the exact rules of the border. Nix has the same file, so a change needs both sides and a new `EC_VERSION`. Both
sides compare the version and the sizes. `native::host::desk` moves the work between the stacks, `host.rs` answers questions, and `host/*`
translates values, calls and errors.

Version 13 has more than both sides use. These functions are NULL on both sides:

| Function | What happens without it |
|---|---|
| `shown` | the evaluator shows a path as it knows it |
| `text`, `walk` | Nix evaluates a text itself, and asks for one level of a value after the other |
| `reads` | nobody knows what the evaluator read below a folder of `locate` |

And these numbers have no effect:

- `EC_LATER`: **rule 6 is not true yet.** `references` and `read` of Nix can wait for the writer or ask a daemon, and `add` writes a source at once if
  the program cannot begin again. The evaluator cannot bring a question to the asking thread, so this answer ends the session (`native::host::now`).
- `EC_THUNK_POS` counts as no place, and `EC_TELL_PATHS` gives no message.

## The border

- **The seam is the file.** The evaluator gets each file that Nix evaluates. Texts of the command line and of the repl stay in Nix.
- **Values cross one level at a time.** A value of the evaluator is an ordinary thunk in Nix, and a function an ordinary `ExprLambda`. One
  value has one number, because Nix compares functions and sets by address.
- **A symbol of Nix has the place of its name in the log of names** (`symbol`, `Vm::number_for_host`). Nix visits a set in the order of its symbols:
  `checkMeta`, `forceValueDeep`, `==`, a missing argument, `fetchTree`, `nix flake check`, `nix eval --write-to`. But it gets only the names of the
  values that cross, in the order in which they cross. So `SymbolTable::create` asks for the number of each new symbol. A file has room for more
  numbers than it can have names, so nobody has to read the file for the numbers of the names after it. The holes cost address space, and nearly no
  memory: 7,000 names of a quarter of Nixpkgs are in 160 pages.
- **A number is good until `release`.** Nix looks for its dead numbers with its own garbage collector: only an `Env` has the number of a value. This
  has a price, so it does so when it has many numbers, when its heap is large, or when the evaluator wishes it (`Vm::note_left`). The evaluator gives
  numbers and errors of Nix back after each collection (`Vm::release_lost`).
- After a `release`, a collection comes at once. If it freed nearly nothing, the one after the next `release` waits until the heap has grown.
- A `release` with nothing in it says that the other side needs memory: a small value here can keep a large one there.
- **Positions are part of the result**: a NixOS system uses `unsafeGetAttrPos`, and without positions its `.drv` has another path.
- **`EC_TRY` is only for code that ignores each `AssertionError` and `ThrownError`, and all of their text.** Then a failure costs no second pass. If
  somebody evaluates the value again, the error comes with all of its text.
- **A set can come without its attributes** (`EC_LATE_SETS`): a derivation with more than 8 of them, and each set with more than 2000. `hello` has
  52, and `nix-instantiate -A hello.drvPath` reads 2. In Nix it is an ordinary `Bindings` over a last layer, `LateLayer`, that asks for one attribute, or for all if somebody goes through
  the set. So `Bindings::get` and its iterator can throw, and no other code of Nix has to know this.
- **A JSON text** comes from `json` in one piece, if Nix has not used a part of the value yet. The asking thread makes a small text of known values
  itself (`host/json.rs`). The answer is `EC_NOT_MINE` if only Nix knows the text, as for a value of a plugin.
  An outermost question frees memory between the results of its outermost set or list, as `--json` of `nixeval` does. So the memory for one more
  system in `nix eval --json` stays small. Below another question it cannot: the native code there has words.
  Nix makes the error for a text that is not UTF-8, but it does not ask for the parts of the value again: each `__toString` runs one time.
- **The `meta` of a package is one question, too** (`EC_JSON_META`, `host/meta.rs`): `PackageInfo::queryMetaJSON` gives nix-eval-jobs all attributes
  that Nix allows there. Without it, each list and each set in `meta` is a question, and then each text is another one. After an error, or if a value
  has a `__toString`, Nix asks for one attribute after the other as before, and the values that are ready stay so.
- **Nix says what it needs next** (`soon`). It asks for one value after the other, so the helpers would only see one system at a time. Before it goes
  through many results, it gives their numbers, what it needs of each one, and the attributes that lead there: for `nixosConfigurations`, that is
  `config.system.build.toplevel.type`. The helpers begin with them as with the results of `--json` (`docs/threads.md`). Nothing else changes: an error, a
  message or a new object is there only after the question for its value. `EvalCore::soon`, `partsSoon` and `attrsSoon` are the functions for the code
  of Nix, and each command with many results calls one of them. The evaluator cannot see systems in a text that Nix evaluates itself.
- **`EC_NEED_SMALL` is for many small values**, such as all packages: `nix-env -q`, `nix search`, `nix flake show`. Such a command ignores
  many failures, goes into some of the values, and asks for several attributes of each one. So a failure or a later `soon` does not end this work.
  All other needs are for results that can be whole systems. Name only what the command surely asks if nothing fails: the work is for nothing else.
- **A literal is no thunk for a printer.** The evaluator reads a long value at its first use, and `b = a` waits for `a`. `look` says `EC_LATE` for
  both, and `EC_PEEK` gives the value if Nix has one there. It says so for a value that only a helper has used, too: the answer to `EC_PEEK` is then a
  new start in order, because nobody knows whether Nix has the value (`docs/threads.md`, "Effects").
- **An empty set** says with `attrs` NULL that it is the one constant of the language. A printer shows only this one as `«repeated»`.
- **The place of a question for JSON** is that of `printValueAsJSON`, and 0 is no place. For all other questions, 0 means that only Nix knows the place.
- An error is data: class, text, position, traces. Nix throws its own exception of the same class. An error of Nix comes back by its number.
- **A copy of an exception starts with what the first one has** (`copy_of`). If a value fails a second time, Nix throws a copy of the first exception.
  This copy has the traces that Nix itself has added to the first one. And somebody has perhaps asked the first one for its text (`what()`, `msg()`), which
  stores the whole text: then the copy says the same. The evaluator knows neither. So it says of which error the new one is a copy, and the bridge looks.
  An exception that goes through the evaluator and comes back is the same object, because Nix perhaps keeps it with a value.
- The evaluator never prints. `message` gets each text on the asking thread, each one as often as in Nix. The text of a helper waits until the asking
  thread uses its value. A message is never a reason for a new start (`docs/threads.md`).
- `add` gets each object for the store one time, references first. The writer thread of the bridge writes them, and Nix waits for it after
  each question. If the store cannot take an object, the evaluation that made it fails. A later one fails only if it needs this object.
- Nix checks the output paths of each new derivation. For that it needs the hash that stands for each input. `add` gives this hash of each derivation
  (`masked`), so a local store does not read and parse the inputs again. A daemon does not get these hashes: it trusts only what it reads.
  `host/bridge.hh` compares each hash with that of Nix.
- `read` gives a file in parts, so `hashFile` and a copy of a source need no memory for the whole file.
- `known` gives the hash of a source if the cache of Nix has it. The evaluator then does not read the source, as Nix. A hash there that is wrong gives
  the wrong path of Nix.
- On macOS, the evaluator reads the copy of a source and not the source (`added.rs`, `READS_COPIES`): see `docs/macos.md`. The function of the
  host waits until the store has the copy (`Bridge::waitForObject`).
- Builtins with effects (`fetch*`, `getFlake`, plugins) go to Nix by name (`ec_host.builtin`), builds to `ec_host.realise`. They must not run
  two times: the evaluator keeps their answers and their failures.
- The options have the list of builtins of this Nix. A builtin that is not in the list does not exist, also for `builtins ? x`.

| Thread | May do |
|---|---|
| asking thread, of Nix | everything. It has two stacks: that of Nix, and a large one for the evaluator |
| helpers | evaluate ahead; call the functions of the host that are marked "any thread" |
| writer, of the bridge | writes objects to the store |
| one after `end` | gives the memory back, on the stack of the evaluator |

A helper never touches a `Value`, a `Symbol` or the collector of Nix. No panic, exception or `longjmp` crosses the border: a panic ends the
session (`EC_DEAD`).

**The two stacks.** A question goes from the stack of Nix to that of the evaluator, and a function of Nix goes back for its answer
(`host/context.rs`). One thread does both, because two threads need several microseconds for each change, and far more if other programs want the
processors: `nix-env -qaA python3Packages` then needed 2.4 times the time of Nix, and now 0.8 times (`package/orders.py busy`).

- While the evaluator works, a collection of Nix can come from another thread. So Nix calls the evaluator inside of `GC_do_blocking` (`ec_host.aside`):
  its collector then looks at the stack of Nix, as it was at the question. The stack of the evaluator never has a value of Nix.
- If the evaluator ends in the middle, the asking thread goes to its last way out on the stack of Nix (`way_out`). A helper that ends the
  evaluator cannot do that. The asking thread looks for this at its limit of calls, each 50 ms while it waits for a helper, and in each loop that waits for a
  value of a helper. If it does nothing for
  200 ms, for example at a lock of the helper that ended, the helper sends it a signal (`desk::wake_asker`).
- The end waits for a function of Nix that a helper is in. Nobody can stop such a function in the middle.
- If the stack of Nix is full, the error is that of Nix, also in the middle of the change to the other stack. A thread counts as one of the evaluator
  (`fault::set_own`) only while it has a way out (`package/orders.py stack`).
- Both evaluators count their calls. The evaluator here counts one more for each nested question, so it reaches `max-call-depth` before Nix. At this error in a
  nested question, Nix starts again without it. `nix repl` cannot do so: there, 4,900 nested calls through both give an error.

## What stays in Nix

Nix evaluates without this library for: `--debugger`, `-vv`, profilers, `NIX_SHOW_STATS`, the settings for lints, a second `EvalState` in the
same process, `allow-unsafe-native-code-during-evaluation` (after a new start, `exec` would run its program again), an experimental feature that
the library does not know, an x86-64 processor without AVX2, a small address space (`ulimit -v`, only on Linux), another `use-case-hack` than the default of the
system (the library reads sources itself, and this setting changes their names), and `NIX_EVAL_CORE=off`. A derivation that uses content
addresses, or a feature like that, is made by Nix. A library has no new start, so there Nix also evaluates alone with a limit for addresses.

`_NIX_EVAL_CORE_LOG=FILE` says if the library did the work: `on`, `off: REASON`, or `again without the core: REASON`. **A comparison proves
nothing without this log.** `nix-instantiate --eval FILE` evaluates FILE with Nix itself: use `-E 'import FILE'`.

## Only with a host

- **Checks.** `CheckMode::Import`: each file is checked at its import, before a value of it is out. There is no cache of checks.
- **One thread** if the process has one processor, if the address space has a limit, or if the options have `EC_IN_ORDER` (the repl, input from a
  pipe). With this flag, a session never ends with `EC_CAREFUL`. The order of names is exact with one thread: `rank.rs` has the log.
- **Numbers of values.** `host/numbers.rs` is the only place where a number of the host becomes a word. See the part about a host in `docs/heap.md`.
- **Errors.** A caught error needs 2.6 KB on both sides, so errors count much for a collection (`HostState::bytes`). If more than 8 MiB of answers wait for the
  second pass, the older half of those from functions of Nix goes (`calls::Log`). If the second pass then calls such a function again,
  a `trace` in it prints two times. It also calls a function again if the argument of the first pass has no value, or another one: an answer can
  contain its argument (`Vm::known_answer`).
- **No huge pages**, and memory from the system in small pieces (`embed/src/memory.rs`).
- **A stop.** Nix looks for Ctrl-C before each question, because a stop counts only for the questions that are open. At Ctrl-C, the desk makes the limit of the control stack low (`Machine::limit`, an atomic), so the next call notices it. A
  long native loop asks `native::host::was_stopped()`, through `Pace`.

## Rules for code that asks the host

`native::host::is_there()` tells whether there is a host. With one, files, the store, warnings, builds and downloads go only through `native::host`.

- **`native::host::direct` is the only way around the host.** The evaluator reads a store path itself after a yes of `locate`. In restricted mode, Nix
  says yes if the allow list has this path or a folder above it, because nothing leaves that list. Pure mode always gets a no. The walk goes through each link
  itself (`Vm::resolved`) and asks again for the place where it leads, and a path with `..` goes to the host.
- **In restricted mode, no system call goes through a link** (`below.rs`). The walk is not enough: another process can put a link into the store path after it, and
  the evaluator remembers folders. `O_NOFOLLOW` is not enough either, because it is only for the last part of a path. So each access starts at the open folder
  of the store, with `openat2` or part by part, and facts come from the file that is open. Any error but "no such file" and "no link" can come from a link, so
  then the evaluator asks the host. `package/links.py` tests this.
- A builtin that is not in `BUILTINS`, or is in `OF_NIX` in `builtins/host.rs`, runs in Nix. So does one whose work this evaluator cannot do for these
  arguments, before it has an effect: see `is_missing_object` and `is_nested`.
- The answers and failures of `builtin`, `call` and `realise`, and the failures of `read`, stay for the second pass, so nothing runs twice. Nix opens
  a pipe one time, and another open can wait for ever: `fail_text_by_host` takes the error of the first one.
- **An error text with the path of a file**: Nix shows a file of a tree by the place of the tree, which only the host knows. So
  `fail_read_by_host` runs the builtin that failed again in Nix, and takes that error.
- `need_order` is for what only one thread does right: Nix begins again with `EC_IN_ORDER`. With this flag it must never fail. `docs/threads.md` has the
  list of its reasons.
- `leave_to_host` is for what only Nix can do and no builtin can. `unsupported` does the same with a host. Use it only if there is no other way.

`settings.rs` has the experimental features that the evaluator knows:

| Feature | Effect |
|---|---|
| `pipe-operators` | the lexer knows `<\|` and `\|>` |
| `parse-toml-timestamps` | `fromTOML` gives a set for a time |
| `blake3-hashes` | `hashString`, `hashFile`, `convertHash` and SRI hashes take `blake3` |
| `fetch-tree` `flakes` `fetch-closure` `dynamic-derivations` | more builtins, all from Nix |
| `ca-derivations` `impure-derivations` `dynamic-derivations` `git-hashing` | Nix makes a derivation that uses one, or that depends on such a derivation: see `Vm::gives_features_to_host` |
| all others | nothing |

## Compiled code for the next process

`keep` gives Nix an image of the compiled code at the end of a session, and `recall` reads it in the next one. `image.rs` has the rules. Nix
chooses the folder (`eval-core` in its cache folder), and it cares for the owner, the modes, the size of the folder and a write that stops in the
middle. The evaluator checks what is in the file. Each failure means only that a file is compiled.

- An image has files by path and text: files of the store, and all others. The text is read first, after the rules for access.
- It also has the names of files, in the order in which Nix makes them (`image/names.rs`), by the text alone. Without them, each process reads the
  largest files of Nixpkgs again with the slow parser, `exact.rs`: 0.3 s for `hackage-packages.nix`. If an image is full, the next one has only the
  code of the last run, but the names stay.
- After a change of the source of the evaluator, of a setting or of the builtins, the image has another name.
- A file with a warning, a file that others cannot read, and code of `scopedImport` are never in an image.
- After 14 days, the next run writes an image with only the files that it used. So the text of a file that is gone does not stay for ever.
- If the evaluator ends with a fault (`EC_DEAD`), Nix deletes the image that it used. `load.rs` finds damage, but not each wrong image.
- An image with new code has to have 1 part in 64 of new code, or nobody writes it: a small change does not pay for the write. New names count as the
  code that needs the same time.
- `write` of `keep` can run in a copy of the process that has only one thread. So it takes no lock of another thread, and asks the host nothing.
- An image has no word of the heap. `load.rs` takes the present words of the globals. The texts of a file become constants of the code, as those of
  new code, and no collection moves them.
- `eval-cache = false` and `NIX_EVAL_CORE=off` switch it off.

## Memory

Nix has no limit for memory: the system decides. So free memory is a goal for the collector here, and no limit, and the evaluator itself gives no
error because of it. But the system ends a process that has too much. **So a program in which the evaluator needs more than Nix does can fail where
Nix is good.** A program of Nix begins again before that. A library cannot, and `nix-eval-jobs` then says that the job needs too much memory, with the
exit status 0. "Open" says what is known about such programs.

- **Free memory is no property of the start.** Another program can have it now and give it back soon. The evaluator asks the host again (`memory` of
  `ec_host`, `sys::ask_memory`): after each collection, after each 16th part of the free memory, and before it acts because of an old answer.
- Free is all that the system gives before it ends the process. For a control group, that includes the pages of files that no process has mapped: a
  build can fill a group with them.
- **On macOS** nobody ends a process, but with too much memory all programs get slow. Free are the pages without use and those that nobody used for
  some time. The system keeps few of them, and compresses the pages of other programs. So each process can have a quarter of the memory in each
  case. All other rules are the same.
- With little memory, a collection comes earlier, and the helpers stop when two thirds are full (`sys::Full`). Work ahead is never the reason for a
  full memory: what is left is for the main thread, because its next good safe point can be far away.
- **A library**, as in `nix-eval-jobs`, goes on without free memory, as Nix does. The system then ends the worker, and `nix-eval-jobs` gives its job to a new one.
- **A program of Nix** can begin again. So the evaluator ends just before the system would end the process (`can_end`): with `EC_CAREFUL` if it has
  several threads, because one thread needs less, and with `EC_DEAD` if not. It asks before each large step, also if no collection is possible: a new
  part of the heap, a table that grows, and an area of 1 MiB or more from the allocator (`sys::need_memory`). A process with less than 256 MiB, or
  less than half of its limit, does not end: then other processes have the memory, and a new start would not help.
- **Very many names.** A set of names (a shape) stays until a collection, and Nix has no such thing. So the dynamic names of one literal make one
  shape (`code::Together`), and `//` keeps how it made a set only if the same two shapes come again, or if the heap is large (`Shapes::merge`).
- The areas for objects (14 GiB) and thunks (8 GiB) are addresses, so they have an end. `max_bytes` makes them smaller, for tests (`_NIX_EVAL_CORE_BYTES`).

## When it cannot go on

`EC_CAREFUL`: the evaluation needs the order of one thread, or the memory or an area of the heap is full and helpers have worked: one thread needs
less. `EC_DEAD`: an area is full with one thread, too, the memory is full with one thread in a program that can begin again, or a panic. Then all values of the evaluator are lost, also those that Nix has. What comes next depends on the program:

- **A program of Nix** starts itself again, with one thread or without the library. It hides the messages and the output that the user has seen, and
  ends with an error if the new output is not the same (`src/nix/eval-core-mode.cc`). A start under another name than those of the programs of Nix is
  one of `nix`, and it can begin again, too (`package/starts.py`).
- **In a repl**, with input from a pipe, or after a question to the user, there is no new start. Then Nix prints an error that names
  `NIX_EVAL_CORE=off`.
- **A library** ends the process: the text on stderr, and `abort`. An exception would look like an error of one job. But `nix-eval-jobs` keeps values
  of the evaluator for all later jobs, so each of them would fail, and the exit status would be 0. After `abort`, it says that a worker crashed, and
  its status is not 0. With SIGKILL it would start the job again, in the same way, and then say that the job needs too much memory.

## Open

- A cycle through both heaps stays until the end: a value of Nix that has one of the evaluator, which has the first one.
- A repl keeps the text and the code of each version of a file. A file with the same text after `:r` needs no more memory.
- If the evaluator gives the whole evaluation back to Nix, Nix opens a named pipe a second time. A new start also runs a builtin of a plugin again.
- A derivation gives the same warning two times, if one of its attributes prints a trace and one of its inputs uses an experimental feature.
- The printer of Nix shows a list again if it has a second name in the same `rec` set or `let`: `rec { a = [ 1 ]; b = a; }`. Nix shows `«repeated»` for `b`,
  because both names have one cell. The evaluator knows this (`Vm::shared_cell`), and its own printer for `nix-instantiate --eval --strict FILE` is right.
  But the printer of Nix gets two values, in `nix eval`, `nix repl` and with `-E 'import FILE'`.
- An error in a flake in a Git repository shows the store path of a file, and Nix shows its place in the repository (`tests/access/known`).
- After `fork`, the child cannot use a value that the parent imported.
- `stats.allocBytes` of `nix-eval-jobs` is nearly 0: it asks the collector of Nix, and nobody can add other memory to its number.
- A program of only sets with new names needs up to 1.3 times the memory of Nix if there is enough, and about as much as Nix if there is not. No
  program is known that needs more than Nix with little memory, but nobody has proved that there is none.
- The evaluator sees `MemAvailable` and the limits of control groups of version 2 that are in `/sys/fs/cgroup`. It does not see a limit of version 1,
  or one outside of the namespace. There, the system ends a program that begins again in other places. On macOS there are no such limits.

The package, its documents and the scripts that compare it with Nix are in `~/tmp/nix-fast-core` and `~/tmp/nix-evaluator-seam`. They are not in this
repository yet.
