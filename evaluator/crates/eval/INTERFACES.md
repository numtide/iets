# Interfaces of the evaluator

The design is in `~/tmp/rattle/design`. `DECISIONS.md` comes first, then `DESIGN.md`. If Nix 2.36.0 and the design
disagree, Nix is right.

## Who owns which file

| Team | Files in `src/` |
|---|---|
| A | `word` `sys` `lanes*` `maps` `heap` `heap/*` `sym` `shape` `set` `table` `testing` |
| B | `lex` `strings` `scan` `lanes_scan` `skip` `parse` `exact` `grammar` `quick` `show` `check` `passed` `fronttest` `words` `tree_text`, and `../grammar` `../front.sh` |
| C | `code` `room` `gen` `source` `verify` `disasm` `origin` `pos` |
| D | `run` `slow` `ops` `equal` `error` `assert` `details` `report` `rank` `alias` `depth` `dynamic_function` |
| E | `builtins/*` without `paths` and `stores`, `regex` `escape` `json` `toml` `version`, and `cases/*` |
| F | `ctx` `hash` `spath` `nar` `pipe` `drv` `drv/*` `files` `internal` `added` `store` `daemon` `sqlite` `git` `flake` `settings` `builtins/paths` `builtins/stores` `nix/*` |
| G | `print` `print_xml` `cli` `main`, and `../../tests` |
| Library | `host` `host/*` `builtins/host`, and `../embed` `../native/src/host*` `../../tests/host` |
| Collector | `collect` `collect/*` `by_word` |
| Threads | `par` `par/schedule` `team` `offer` `height` `cli/threads`, and `../native/src/{park,near}.rs` |

`vm.rs` and `lib.rs` have no owner. Do not add a field to `Vm`: each module has its own struct there (`SetState`, `Drvs`,
`Files` and so on), and its owner adds fields to that struct. An option goes to `Options`, one line.

In the file of another team, do only this: add a line to a table (a symbol, an operation, a builtin), or repair a bug with
a test. Say both in your report.

`unsafe` is allowed in `heap` `heap/views` `shape` `set` `sym` `ctx` `table` `run` `slow` `code` `depth` `lanes*` `sys` `par`
`par/schedule` `team` `offer` `height` `collect` `collect/*` `host`, and in no other file of this crate. The library has it in
`../embed/src/memory.rs`, too.

## What is fixed

- The words of `word.rs`, and the layouts of the objects and thunks in `heap.rs` and `set.rs`.
- The operations in the table of `code.rs`, with their operands and what they do to the operand stack.
- A failure is `ERR` or `Failed`, and `vm.error` has the error. Set it with `fail`, `failed`, `fail_type` or `unsupported`.
  `Class` decides whether `tryEval` catches it. There is no unwinding.
- Each `pub` function that DESIGN.md section 20 names. New functions are free. To change a fixed one, report it.
- A Rust reference into the heap ends at the next call that can evaluate or allocate. Copy the word or the text first.
- A word that native code keeps over a call needs no root: a collection inside of the call does not touch what existed before it.
  Only after a `safe_point!` of its own are the old words wrong. See "Memory that nobody needs".
- A string that you make can be an older object with the same bytes and context. So never change a string.
- The content of a string or a list can lie in another object (`heap/views.rs`): a long result of `+` and `++`, a long part of a
  string, and the result of `tail`. So read them only with `text_of`, `str`, `items` and `item`. A view costs 24 bytes for a
  string and 16 for a list. A part with less than half of the text is a copy, because a view keeps the whole text. A view keeps
  its owner: a collector that moves objects changes the word of the owner in the view and keeps the offset. It keeps a buffer
  (`Kind::Buffer`) as a whole, or the part that views show, and the items of a buffer with the mark 1 are cells. The room outside
  of the part in use has no meaning.
- Make a descriptor only with `desc::{local, thunk, constant, function, wide_local}`, and read it with `desc::read`.
- Each table of the code is a `FixedTable` at a fixed address (`sys.rs`). A full one ends the program with a text.
- A large set literal has the operation `LSET`, a small one `SET`. A place that looks for one of them needs both.
- A large union of contexts waits until somebody reads it (`ctx.rs`). So take the elements with a function of `Ctxs`.
- A list that can get large is a `Table`, and a hash table is a `Numbers` or a `NumberMap`. They take memory in large steps,
  and give it back. `--stats` has a line for the memory of each group of tables.

## Several threads

By default, 8 threads evaluate, but no more than this process has processors.
`--workers N` sets the number. Commands that need the order of Nix all the time have one thread: see `cli/threads.rs`.
`par::is_on()` tells whether there is more than one.

The main thread does what a sequential evaluation does, in the same order. The helpers force cells that it needs later. Only
the main thread writes texts to stderr, makes errors that stay, and ends the program. `par.rs` has the memory model,
`par/schedule.rs` decides who runs, `team.rs` has claims and passes, and `offer.rs` gives cells to the helpers. A `Work` is a task
without a cell: helpers read and hash the files of a large tree (`pipe.rs`) while the thread that needs the tree calls its filter.

### Rules for each line of code

- **Read a word that another thread can write one time**, with `par::read` or `par::read_both`, into a local. Such words are
  the state of a thunk and its second word, a slot of a mapped set, the second and third word of an overlay, a cache in the
  code, and the address of late code. The compiler may repeat a plain load, and the second value can be another one.
- Change a shared table only with its lock. A debug build tests this at each write (`DerefMut` of `par::Shared`).
- **New code needs no lock.** Each thread fills blocks of its own in the tables of the code (`room.rs`). So code that adds to
  them runs in `vm.in_block(|vm| ..)`, or in `vm.add_body(|code| ..)` for one body without a text. It can run a second time, so
  it changes nothing else. The numbers of a unit follow each other, but those of two units need not. Do not count from 0 to
  `len()`: use `code.unit_of(pc)`, `code.unit_of_body(b)` and `code.bodies_of(unit)`.
- Write such a word with `par::publish`, after all that a reader finds through it. Two threads can compute the same slot, so
  use `par::fill` or `par::replace`, and go on with the word that these return.
- Read a thunk with `heap.settled(cell)` if the evaluation uses the value. It gives nothing for a value that a helper made and
  that the main thread has not used yet: `vm.force` checks its height first (`height.rs`). `heap.done(cell)` is for all others,
  such as an offer or a printer. Do not ask for the state of a thunk and then for its value.
- An entry of a shared table does not change after its number is known, except where its module says so. A read needs no lock.
  A search, `len()` and `all()` need `let _lock = table.lock();`, and an insertion looks again after the lock
  (`par::look_again`).
- Do not parse, read files or wait for another program while you have a lock. The connection to the Nix daemon has a lock of
  its own, because an answer can take 20 ms.
- **Do not evaluate and do not wait while you have a lock.** The order of locks: files, derivations, blocks of
  code, contexts or origins, shapes, symbols. A thread can take a lock two times.
- A new table for all threads is a `par::Shared`, with `again(helper)` in `Vm::for_helper`. A cache that is only for speed is
  a field of each `Vm`. If it is large, put it into `team::Caches`: it goes to the next thread with the turn, because there can
  be 28 threads, and only 4 of them run. A thread that waits has none, so keep no index into such a cache over a force. A cache
  with words in it, or with keys that come from words, is a field of `ByWord` (`by_word.rs`): see "Memory that nobody needs".
- Do not write a value back into a list or a slot if `par::is_on()`: another thread reads it.
- After a call that can evaluate, `Err(Failed)` or `ERR` can also mean "this thread gives up". So return it at once. Only
  `tryEval` catches an error, and it asks `vm.may_catch()`.

### What needs care

- **`vm.may_print()`** is the only door for a text to stderr. It is false for a helper, in the second pass, and in a walk whose
  order is not known. `vm.warn` and `vm.tell` ask it.
- `vm.need_main()?` comes before a read of the network, of a flake or of Git, and before code that warns without a `Vm`.
- `vm.see_in_order(set, |vm, name, cell| ..)` goes through a set in the order of Nix. With several threads the order is not
  known, so an error or a text in it needs a new start. `vm.unordered(count, |vm| ..)` is the part that does this. `count` is
  the number of ways to end: a name that only one of two sets has is one, too.
- `vm.need_order()?` is for something that only a sequential evaluation does right: the program starts again with one thread.
  It costs the time of the whole evaluation, so use it only if the result can be wrong. `vm.knows_order()` tells whether it is
  needed. `NIXEVAL_COUNTS=FILE` shows each new start, and `quick.sh` fails if a case has one and is not in `tests/starts`.
- A builtin that is about to force many cells calls `vm.offer_items(list, How::Value)` or `vm.offer_slots(set, how)` first. One
  that calls a function for each item uses `vm.calls(f, list)` and `vm.do_call(&calls, i)`. Offer only what Nix surely forces
  if nothing fails.
- A helper that goes into a value asks `is_new_walk` first. A value can contain itself, as each derivation does. A look at a
  value without a force needs a limit, also through `outPath`.
- **A helper works ahead: perhaps nobody needs its values.** The top of `ahead.rs` has the rule, and `tests/ahead` checks it. In short:
  a loop in native code has a `Pace` and calls `vm.go_at(&mut pace, cost, bytes)?`, or `vm.go_on_ahead()?` if a step is not small. Before
  a large text, list or buffer it calls `vm.ask_room(bytes)?`, before a set of any size `vm.ask_names(count)?`, and before the read of a
  file `vm.ask_to_read(path, most)?`. For the main thread, all of these cost one comparison. A new builtin needs an entry in
  `builtins/limits.rs`.
- The main thread forces nothing out of the order of Nix, also not to know the result of `==` sooner. `vm.settle(&cells)` lets the
  helpers evaluate the cells, and the main thread only reads what is there. If this gives no answer, it needs the order.
- If a helper finds no room at all, it sleeps until the end, and the main thread takes the thunks that it needs. A thunk that a
  helper leaves gets its recipe back. The tasks that it gave away go, too (`Team::drop_tasks`).
- A helper has the same limits for the depth as the main thread. After eight tasks that were too deep, no helper takes a task
  until the end of this evaluation (`Team::note_too_deep`): in a chain that is nearly too deep, each of them loses all its work.
- A guess is something that a helper evaluates and Nix perhaps not, inside of a value that Nix needs: `vm.guess(|vm| ..)`. The main thread
  does not wait for it. The main thread itself makes no guess.
- A print without `--strict` shows which cells Nix has evaluated. So the caller asks `vm.prepare_to_show()` first. This starts
  again only if a helper took part and the main thread used something in another order than Nix.

### After an error

The first pass ends with an error, but not surely with the error of Nix, and without its traces. `Vm::go_alone` stops the
helpers, gives the thunks that failed their recipes back, and the caller evaluates the same cells again with one thread. All
other values stay. So a text about a cell without a value can be wrong in the second pass: `vm.is_early(cell)` finds that, and
`vm.note_order()` asks for a new start.

Only the second pass makes traces (`needs_details`). Two things need care there:

- Code that Nix runs only for a trace can print. It runs in `vm.with_new_texts`, and a text there needs a new start. The text
  of an `addErrorContext` is such code already in the first pass: this pass left out the names before it.
- A `tryEval` can have caught the error of the same thunk in the first pass, and Nix shows the traces of both times. So each
  thread calls `note_caught` for such a thunk.

### Interfaces that stay

| Name | Use |
|---|---|
| `par::wait_idle(vm)` | All helpers sleep, no task waits, nobody has a lock, and no thunk belongs to a helper. The next task wakes them. The only way to stop threads, for the main thread when it runs no thunk. `vm.par.team.has_lost()`: a helper without room kept its thunks |
| `Vm::go_alone() -> bool` | The start of the second pass. False: start again |
| `Vm::keep_room::<HELPER>() -> bool` | The only place between two steps that looks at the limits of the heap. False: the helper gives up |
| `sys::Part::step()` | What a thread takes of the heap at once: 16 MiB for objects, 8 MiB for thunks. It is less for the first part of a helper and near the goal of the collector (`usual_step`), and at least 2 MiB. If the main thread gets the part that comes directly after its own, the two become one |
| `Vm::border(done, all)` | Between two items of the outermost set or list of `--json`. No thunk runs. Copies go here |
| `Vm::may_print() -> bool` | See above |
| `par::has_helpers()` | False until the main thread starts the first helper. Before that, the order is that of Nix, also with `par::is_on()` |
| record `TRY` in a helper | Its `fp` is no frame, but a number (`Team::given`) |
| record `NATIVE` | Bits 8 to 14 of the kind are the `Next`, bit 15 is `HAS_LOOK` (`Vm::fence`), and the bits from 16 on are the native depth (`depth.rs`) |
| operand stack of a helper | Three numbers lie at the start of each thunk that runs (`height.rs`). They are no cells |
| state word of a thunk | Bits 0 and 1: the kind. `BUSY`: bits 24 to 29 are the thread, bit 30 is `WAITED`. `DONE`: bit 3 is `EARLY`, and the bits after it are a height (`height.rs`). All are 0 after the first use by the main thread, and with one thread |

## Memory that nobody needs

`collect.rs` has the design and the rule for all code. It also frees shapes, origins and errors that nothing has. The parts that
others need:

| Name | Use |
|---|---|
| `safe_point!(vm, caller, [WORD..], [HELD..])` | Between two steps of a long loop in native code. The words that it names get their new values, and all other words, addresses and slices of this code are wrong after it |
| `Caller::Builtin(args)`, `Caller::Operation(args)`, `Caller::Program`, `Caller::Any` | Who called a function with a safe point. `Operation` is `==` or `<` of the code in `run`, see `equal.rs`. A function that has words which it does not name gives `Any` to what it calls, and then there is no safe point |
| `Vm::hold`, `Vm::held`, `Vm::drop_handle` | The words of the program, which has nothing on the stacks: the command line, or a host such as Nix |
| `Vm::between_results(caller, results, open)`, `Vm::end_results` | As `safe_point!`, for a loop that turns one value after the other into text and needs no value again. The evaluator can go back to an older heap there: `collect/results.rs` |
| `Vm::keep_all()` | Everything in the heap stays for ever, because code has a word of it. A helper cannot do this: it stops |
| `Vm::keeping(origin, f)` | Calls `f`, which has a safe point of its own if a `Caller` goes to it, and keeps the list of an origin that the code reads after it |
| `Errors::set_aside`, `resume`, `drop_waiting` | An error waits while something else runs. Each `set_aside` ends with one of the two others |
| `Vm::look_soon()` | In native code that makes much without a call, such as `//`: the next safe point looks at the heap |
| `Vm::has_forgotten()` | After an error, the traces can differ from those of Nix, and a cell can have no value where Nix has one. So evaluate again without `Options::heap_step` |

A new builtin needs nothing of this. If it runs a loop that calls a function or forces cells, and what it keeps can be named, add a
`safe_point!`: without it, only what each single call makes can be freed. If a later change gives such a loop one more word, also inside
of a struct, name it there.

With several threads, only the main thread frees memory (`collect/pause.rs`). It stops the helpers, and each one ends its task at
the next thunk and gives the rest back. So a helper keeps no word between two tasks. Then several threads mark and move together
(`collect/team.rs`). A helper loses what it did for the cell where it stops. If that is most of its work, the helpers rest for some
collections (`Goal::rest_helpers`).

Native code that waits for a call can have everything that existed when the call began: the fence. Each `run` of the main thread notes
it (`Machine::starts`).

`collect/tables.rs` has the list of all that keeps words, and `Vm::move_tables` there gives them their new ones. It names each field of
`Vm`, so a new field does not compile without an answer. A collection, the way back to an older heap and the check of a debug build
use this function. A new cache with words is a field of `ByWord`; a new table with words in `par::Team` belongs into
`Team::move_words`.

A collection comes when the heap has more than `Collector::goal` bytes, when the tables that it can free have become large, or when
one of the two areas has lost half of the room that it had after the last collection. The goal is what Nix would need for the live values, by their kinds and sizes: `collect/goal.rs`.
It does not grow with the number of threads. The parts that threads take get smaller near the goal (`Part::usual_step`). The objects
of constants are no part of the heap: `Code` has a table of its own for them (`table::OBJECTS`), and no collection looks at them.

A collection reads the old part of the heap from one object to the next, up to the place that `Heap::new_border` gave. So no object
and no thunk may start before this place and end after it. The words after the last object and the last thunk in the part of a
thread have to be 0 or `0xC0C0C0C0`: a frame can start with them. With several threads, the one that takes a part cleans it
(`Part::note_old`), so what lies after all parts can still have old words.

Prove a change with `tests/gate.sh collections`. There nearly each safe point frees all that it can
(`NIXEVAL_COLLECT_STRESS`), freed words are `0xC0C0C0C0`, and each result goes back to an older heap. A debug build checks each
word of the heap, too.

## Add a builtin

1. Write `fn name(vm: &mut Vm, a: Args) -> Answer` in the file of its subject. Read an argument with `vm.arg(a, 0)`, then
   `vm.need_string`, `vm.need_list` and the like. They force it, in the order of the Nix function.
2. Add a line to `builtins!` there: `"__name" 2 Cell name;`. Use `Value` only if Nix forces the last argument first.
3. A builtin with an experimental feature also goes to `EXPERIMENTAL` in `builtins/mod.rs`.

Call a function with `vm.called(f, &[x])`. Return a cell without a force if the result is an argument.

## Add an operation

1. Add it to `operations!` in `code.rs`, with its operands and its use of the operand stack. The verifier and the
   disassembler read this table.
2. Emit it in `gen.rs`.
3. Add an arm in `run.rs`. The last arm is `unreachable_unchecked`, so an operation without an arm is undefined behavior.
   Rare work goes to a function in `slow.rs` with `#[cold]` or `#[inline(never)]`.
4. Add an expression to `CASES` in `gen.rs`. A test there fails if an operation is never made.

A debug build verifies each new unit, and compiles it twice to compare the results. `vm.show_body(b)` is the disassembler.
The code that the generator makes must depend only on the text and the scope, or positions go wrong.

Do not pass a pointer to `pc`, `sp`, `cs` or `acc` to a function: they must stay in
registers. A copy of them through memory makes the processor wait at each call.

## The order of a set

Symbols here have not the order of Nix. If the order of the names has an influence on a result (an error, a trace, which
value is forced first), go through `vm.slot_order(shape)`. If Nix makes a symbol from a text while it evaluates, take it
with `vm.name_of(text)` or `vm.need_name(cell)`, not with `syms.intern`. See `rank.rs`.

Two orders are not those of the evaluation. `toml/cxx_map.rs` copies the hash table that gives Nix the names of `fromTOML`. And
`TREE_NAMES` in `flake/trees.rs` is the order in which Nix makes the names of a source tree: use `tree_set` for such a set.

`let a = b; b = …; in` can have one cell or two in Nix, and this order decides it. If the identity of a cell has an
influence on a result, compare `vm.shared_cell(cell)`. See `alias.rs`.

## Positions

Code has no positions. Each of these functions compiles the unit again if it needs to, so call them only for an error or
for a printer.

- `code_pos(pc)`: the operation that has the word at `pc`. `code_pos_before(pc)`: the operation that waits for a value.
- `code_traces(pc)`: the lines that Nix adds for the expressions around the operation, from the inside out. An arithmetic
  operation that adds "while calling the 'sub' builtin" itself has the same line here. Print it once.
- `dynamic_name_pos(pc)`: the expression of the name in a selection such as `a.${x}`. An error about the name is there.
- `function_pos(b)`: the function that runs. `argument_pos(b, i)`: a function that has `i` arguments already.
- `attr_pos(origin, name)`: for `unsafeGetAttrPos`, only in files. `attr_place(origin, name)`: for messages, also in `-E`.
- `known_value(cell)`: the value that a printer shows. It is more than `heap.done(cell)`: a long string can be late code
  here, and Nix has its value from the start.

## Add a test

`testing::eval("1 + 1")` gives what `nix-instantiate --eval --strict` prints, or `error: …`. For more, use
`let (_lock, mut vm) = vm();`. The heap has a fixed address, so the lock must live longer than the evaluator.
Take each expected value from Nix 2.36.0, not from this program.

## Checks before a commit

Set `OUT` and `CARGO_TARGET_DIR` to folders of your own.

    nix develop ../../.. -c cargo test                        debug build, with the verifier
    nix develop ../../.. -c cargo build --release             the program: $CARGO_TARGET_DIR/release/nixeval
    ./workloads.sh BIN                                        the four workloads and their instructions
    ../../tests/sanitize.sh thread                            all quick tests with 8 threads and ThreadSanitizer, 5 minutes
    ../../tests/semantics/run.sh check BIN                    278 cases from Nix
    ../../tests/gate.sh                                       all that has to be right before a merge

The instructions of a workload may not grow without a reason in the commit message (`workloads.sh` counts with `--check off` and
one thread):

| Build | hello | minimal | server | plasma |
|---|---|---|---|---|
| 2026-12-25 | 305 M | 3129 M | 4066 M | 6235 M |

`../../tests/gate.sh instructions` counts in the default mode, against `../../tests/instructions.txt`. Large searches for the order of names (`rank.rs`) read a file with the exact
parser: one read of hackage-packages.nix, 16.8 MB, costs 1000 M. `==` of sets with many names can need it.

`../../tests/quick.sh` runs all other tests against Nix. `../../tests/STATUS.md` has the results.

## The store

`Files::added` has the objects of this evaluation, and `store.rs` asks the store that the settings name: a daemon, a database
(`sqlite.rs` only reads it) or none. It opens at the first question. An object is valid if the store says so: a file at its
path is no proof. Use these functions of `added.rs`:

- `is_valid(path)` where Nix calls `isValidPath`, and `is_stored(path)` for objects that are older than this evaluation. An
  error of the store is an error of the evaluation.
- `references_for_reading(path)` for a text that `readFile` or `path` takes from the store. An error of the store gives no
  references.

A trouble that Nix does not have, such as a store of another kind, is `Trouble::Own`. It is an error at each question.

## Checks of a file

`import` does not wait for the check of a file. So the text can have an error that the evaluator does not know yet.
`Vm::checked` waits after the evaluation. **Call `vm.finish_checks()?` before you write to a store or start a program.**
`--check all` checks at the import, and gives symbols their numbers in the order of Nix.

Only `Checked::good` in `check.rs` leads to the cache. `work` puts a file there after its whole check, if this found nothing. So
a finding that nobody reads cannot make a file good.

A store file that passed is not checked again (`passed.rs`): `$XDG_CACHE_HOME/nixeval/check-v*` has a hash of its text. A
path is not enough: another store, or a later build, can have another text there. The sources of the check are in the
version, so a change of them needs no other step. When it writes, the cache deletes its files that did not
change for two weeks. `--check helpers` does not use the cache.

Files with a warning, files outside the store and `scopedImport` are checked in each run. A file counts as a store file
only if it has the time 1, as a link in the store can lead to a file that changes. Instructions with an empty and a warm
cache, with one thread: hello 341 M and 301 M, minimal 3615 M and 3041 M, server 4524 M and 3933 M, plasma 7200 M and 6571 M.

The order of names does not depend on the checks: `rank.rs` finds it in each mode when an operation needs it. Only the
order of messages does: without `--check all`, a `trace` can print a line before the syntax error of an imported file.

`Vm::show_file` and `Vm::show_text` make the output of `nix-instantiate --parse`.

    ./front.sh $OUT/frontprobe.o3 suite                       55 parse tests from Nix; also: trees, agree, fuzz

## Errors and traces

`vm.error` keeps steps, not text: where the failure was, and what waited for it. `report.rs` makes the lines of Nix from
them. `details.rs` adds what only the frames know at that time: the attribute that a selection had, and the values of
dynamic names.

- A native function that forces a cell on behalf of an attribute says so with `place_call_at`. Without it, a line such as
  "from call site" has no position.
- `need_*` and `coerce_for` take the reason of Nix. Nix adds the reason of a string to each failure, but the reason of a
  list, a set or a coercion only to a wrong type.
- `nested` counts a native level as a call. Use it exactly where Nix has `addCallDepth`, but not for the call of a builtin,
  which is counted already. A native function that calls itself and has no `addCallDepth` in Nix uses `recursive`.

## The host

The library `../embed` is this evaluator in the process of Nix. `../embed/eval_core.h` is the interface: Nix has the same file, so a
change needs both sides and a new `EC_VERSION`. `native::host::desk` moves the work between the threads, `host.rs` answers questions,
and `host/*` translates values, calls and errors. `native::host::is_there()` tells whether there is a host.

- **With a host, the evaluator has no other contact with the outside**: files, the store, warnings, builds and downloads go
  through `native::host`. It does not write to stderr, and a panic is the end of the library, not of the process.
- `ec_options.builtins` says which builtins there are. A builtin that is not in `BUILTINS`, or is in `OF_NIX` in
  `builtins/host.rs`, runs in Nix with `host_builtin`. So does one whose work this evaluator cannot do for these arguments, before
  it has an effect: see `is_missing_object` and `is_nested`.
- The answers and failures of `builtin`, `call` and `realise`, and the failures of `read`, stay for the second pass, so nothing runs
  twice. Nix opens a pipe one time: another open can wait for ever, so `fail_text_by_host` takes the error of the first one.
- `leave_to_host` is for what only Nix can do and no builtin can: Nix begins again without this evaluator. `unsupported` does the
  same with a host. Use it only if there is no other way.
- `need_order` is for what only one thread does right: Nix begins again with `EC_IN_ORDER`. With this flag it must never fail.
- **An error text with the path of a file**: Nix shows a file of a tree by the place of the tree, which only the host knows. So
  `fail_read_by_host` runs the builtin that failed again in Nix, and takes that error.
- A question that waits must end soon after `stop`: a loop without calls asks `native::host::was_stopped()`.
- **With a host, there is no collection** (`Collector::is_off`), and `collect` stops the program if one comes. These places need it:
  `HostState`, `calls::Log` and `host::Known` have words that `move_tables` does not renew, and Nix has the words of cells as numbers.
  The state of a thunk can have the number of a span (`SPAN` in `height.rs`), which looks like the word of an object to `old.rs`.
  `attrs` of a derivation is `NONE` if it comes from the store, and also if a collection has freed the set. In both cases `is_plain`
  says no, and Nix makes all derivations that need it. `go_together` starts a second team, but `note_first_helper` says that one
  thread made all before it. `host.errors[].raised` are numbers of errors, and `Errors::free_unused` does not know them.

Before a helper has run (`par::had_helpers`), the first pass makes all texts itself, and has no second pass
(`Vm::has_second_pass`). Most errors and most small programs end there.

What an experimental feature changes in this evaluator. `settings.rs` has the list, and `eval_core_open` refuses a feature that is not
there:

| Feature | Effect |
|---|---|
| `pipe-operators` | the lexer knows `<\|` and `\|>` |
| `parse-toml-timestamps` | `fromTOML` gives a set for a time |
| `blake3-hashes` | `hashString`, `hashFile`, `convertHash` and SRI hashes take `blake3` |
| `fetch-tree` `flakes` `fetch-closure` `dynamic-derivations` | more builtins, all from Nix |
| `ca-derivations` `impure-derivations` `dynamic-derivations` `git-hashing` | a derivation that uses one, or that depends on such a derivation, is made by Nix, one by one: see `Vm::gives_features_to_host` |
| all others | nothing |

`../../tests/host/run.sh` tests the library in a small C++ program with the libraries of Nix.

## What is not done

The program `nixeval` has no host. There, these give the error "not supported yet", with exit status 1:

- downloads, also of flakes and of `fetchTarball` without a known hash; `fetchMercurial`, `fetchClosure`, `outputOf`
- submodules, LFS and signatures of Git repositories; Git URLs of the form `host:path`
- `restrict-eval`, and `nix-instantiate` without `--eval`, `--parse` or `--find-file`
