# Architecture

## The way of a file

1. **Text.** `files.rs` finds the file and reads it. Files up to 128 KiB are read, the whole pages of larger ones are mapped. A text has 64
   zeros after its end (`padded.rs`). So a scan reads whole lanes, and it stops at the end of the text without a question for it. The end
   of a mapped file is a copy: a map shows what somebody adds to the file, and without the zeros a scan has no end.
2. **Parser.** `lex` and `parse` make a tree in memory that is used again for the next file. A value that is longer than 48 bytes is only
   skipped (`skip.rs`): it becomes a *late body*, and its text is read when the evaluation needs it. A server needs about a third of them.
3. **Check.** Nix finds a syntax error or an unknown variable at the import, also in code that nobody uses. `quick.rs` says if a
   whole text is good. If it is not, `exact.rs`, a copy of the parser of Nix, finds the message.
4. **Code.** `gen.rs` makes 32-bit code (`code.rs`). A unit is a file or a late body. Code has no positions: for an error, the unit is
   compiled again (`source.rs`). So the generator may depend only on the text and the scope.
5. **Evaluation.** One loop runs the code (`run.rs`), with a control stack of its own. A call in Nix never makes a native call. Values are
   32-bit words (`docs/heap.md`). A set is a shape, which is a sorted list of names, and slots; the code has a cache for each selection.
6. **Result.** `print`, `json/write`, `print_xml` for the program. For a host, `host/values.rs` gives the values that it asks for.

An error is the word `ERR` or `Failed`, and `vm.error` has its steps. There is no unwinding. `report.rs` makes the text of Nix from
the steps, after a second evaluation of what failed (`details.rs`).

## When a file is checked

| `CheckMode` | Who | When |
|---|---|---|
| `Import` | the library | at the import, with `quick.rs` first |
| `Cached` | the program, by default | on helper threads. A store file that passed in an earlier run is not checked again (`passed.rs`) |
| `Helpers`, `All`, `Off` | tests | on helpers without the cache; at the import with the exact parser; never |

- With `Cached` and `Helpers`, the text can have an error that the evaluator does not know yet. **Call `vm.finish_checks()?` before
  you write to a store or start a program.**
- The cache `$XDG_CACHE_HOME/nixeval/check-v*` has hashes of texts, and the version has a hash of the sources of the check. Only
  `Checked::good` leads to it. The library never uses it.
- A warning, a file outside of the store, and `scopedImport` always need a check.

## Modules

| Files in `crates/eval/src` | Subject |
|---|---|
| `word` `sys` `lanes*` `maps` `heap` `heap/*` `sym` `shape` `set` `table` | words, memory, names, sets |
| `padded` `lex` `strings` `scan` `lanes_scan` `skip` `parse` `exact` `grammar` `quick` `check` `words` `tree_text` | the front end. `../grammar` has the grammar of Nix |
| `code` `room` `gen` `source` `verify` `disasm` `origin` `pos` | code and positions |
| `image` `image/*` | code from another process |
| `run` `slow` `ops` `equal` `error` `assert` `details` `report` `rank` `alias` `depth` `dynamic_function` | evaluation and errors |
| `builtins/*` `regex` `escape` `json` `toml` `version` | builtins |
| `ctx` `hash` `spath` `nar` `pipe` `drv` `files` `internal` `added` `settings` | derivations and files |
| `print` `print_xml` `colors` | values as text |
| `collect` `collect/*` `by_word` | the collector |
| `par` `par/*` `team` `offer` `height` `early` `effects` `ahead` | several threads |
| `host` `host/*` `builtins/host` | a host such as Nix |
| `store` `daemon` `sqlite` `git` `flake` `flake/*` `passed` `show` `cli` `cli/*` `main` | **only the test program** |

With a host, Nix does the work of the last row: `OF_NIX` in `builtins/host.rs` names the builtins that fetch. So a fault there is no fault of
the product. The library runs only small parts: the types `Trouble` and `Reference` of `store.rs`, `hashed` of `passed.rs`, and `member` and
`entries` of `flake/lock.rs`. `disasm` is for debug builds and tests.

`crates/embed` is the static library. `crates/native` has areas of memory, faults, a second program in the same process, SHA-256
and files; its `examples/speed/` measures them.

`vm.rs` has the struct `Vm`. Each module has a struct of its own there (`SetState`, `Drvs`, `Files`, ..): add a field to that struct, and
not to `Vm`. An option goes to `Options`.

`unsafe` is only in these files of the crate, and `docs/heap.md` has its rules. No builtin has it, and no reader of the grammar.

- The loop: `run` `slow` `depth` `code` `verify`. The heap: `heap` `heap/views` `set` `shape` `table` `sym` `ctx` `sys` `padded` `lanes*` `collect` `collect/*`.
- Threads, images and the host: `par` `par/*` `team` `offer` `height` `effects` `rank` `ahead` `image` `image/load` `host` `host/*`. The start: `main`.

## What is fixed

- The words of `word.rs`, and the layouts in `heap.rs` and `set.rs`.
- The operations in the table of `code.rs`, with their operands and what they do to the operand stack.
- Set an error with `fail`, `failed`, `fail_type` or `unsupported`. `Class` decides if `tryEval` catches it.
- Make a descriptor only with `desc::{local, thunk, constant, function, wide_local}`, and read it with `desc::read`.
- Each table of the code is a `FixedTable` at a fixed address. A full one ends the program with a text.
- A large set literal has the operation `LSET`, a small one `SET`. A place that looks for one of them needs both.
- A large union of contexts waits until somebody reads it (`ctx.rs`). So take the elements with a function of `Ctxs`.
- A list that can get large is a `Table`, and a hash table is a `Numbers` or a `NumberMap`. They take memory in large steps and give
  it back.

## The order of names

Nix numbers its symbols in the order in which it meets them, and keeps a set in this order. It forces and compares the values of a set in
it. The symbols here have another order. If the order has an influence on a result, go through the set with
`vm.see_in_order(set, |vm, name, cell| ..)`, or through some of its slots with `vm.slots_in_order(shape, slots)` and `vm.walk_slots(set, &slots, ..)`.
Only the main thread knows the order (`vm.knows_order()`). For a helper, these functions use `vm.walk_ahead(names, step)`: it notes the effects of
each name, and the main thread puts them in order later. Code that needs `vm.slot_order(shape)`, `vm.first_made(names)` or `vm.next_made(order)` for
something else must do so itself: see `ops.rs` for `==`, and "Effects" in `docs/threads.md`.

If Nix makes a symbol from a text while it evaluates, take it with `vm.name_of(text)` or `vm.need_name(cell)`, and not with `syms.intern`. See `rank.rs`.

Two orders are others: `toml/cxx_map.rs` copies the hash table that gives Nix the names of `fromTOML`, and `TREE_NAMES` in
`flake/trees.rs` is the order of the names of a source tree.

`let a = b; b = ..; in` can have one cell or two in Nix. If the identity of a cell has an influence, compare `vm.shared_cell(cell)`.
See `alias.rs`.

## Positions

Each of these functions compiles the unit again if it needs to. So call them only for an error or for a printer.

- `code_pos(pc)`: the operation that has the word at `pc`. A control record has the address after its operation: see `Step::Before`.
- `code_traces(pc, known)`: the lines that Nix adds for the expressions around the operation, from the inside out. `known` has the values of
  dynamic names that a second evaluation found.
- `used_pos(pc)`: the expression that the operation uses, such as `x` in `a.${x}`. `function_pos(b)`, `argument_pos(b, i)`: the function that runs.
- `attr_pos(origin, name)`: for `unsafeGetAttrPos`, only in files. `attr_place(origin, name)`: for messages, also in `-E`.
- `known_value(cell)`: the value that a printer shows. A long string can be late code here, and Nix has its value from the start.

## Errors and traces

- A native function that forces a cell on behalf of an attribute says so with `place_call_at`. Without it, a line such as "from call
  site" has no position.
- `need_*` and `coerce_for` take the reason of Nix. Nix adds the reason of a string to each failure, but the reason of a list, a set
  or a coercion only to a wrong type.
- `nested` counts a native level as a call. Use it exactly where Nix has `addCallDepth`, but not for the call of a builtin, which is
  counted already. A native function that calls itself and has no `addCallDepth` in Nix uses `recursive`.

## The store

`Files::added` has the objects of this evaluation, and `store.rs` asks the store that the settings name: a daemon, a database
(`sqlite.rs` only reads it) or none. An object is valid if the store says so: a file at its path is no proof.

- `is_valid(path)` where Nix calls `isValidPath`, and `is_stored(path)` for objects that are older than this evaluation.
- `references_for_reading(path)` for a text that `readFile` or `path` takes from the store. An error of the store gives no references.
- A trouble that Nix does not have, such as a store of another kind, is `Trouble::Own`. It is an error at each question.

With a host, all of this is the work of the host.

## Add a builtin

1. Write `fn name(vm: &mut Vm, a: Args) -> Answer` in the file of its subject. Read the arguments in the order of the Nix function, each one with
   the reason of Nix: `vm.function_arg(a, 0, held, why)`, `vm.list_arg(a, 1, held, why)`, `vm.set_from_arg(a, 0, held, why)`, and
   `vm.need_arg(a, 0, held, Vm::need_string, why)` for all else. They force it, and a collection can come during this. So `held` names each word that
   you have already: `&mut [&mut list]`. All other words are wrong after it. For all names of a set, take `vm.whole_set_from_arg(a, 0, why)`.
   For a cell that is no argument, there are `vm.need(Vm::need_bool, cell, why)`, `vm.set_for(cell, why)` and `vm.list_for(cell, why)`. They have
   no safe point.
2. Add a line to `builtins!` there: `"__name" 2 Cell name;`. With `__`, only the global name has them.
3. Use `Value` only if Nix forces the last argument first. Then the loop forces it before your function runs. So an error inside of it does not
   get your reason. If the reason is one of `need`, add it to `ARGUMENT_TEXTS` in `error.rs`, too, or this line of the trace is missing. A set, a list
   and a coercion need no row. If Nix has one more level of calls there, add the name to `NESTING` in `depth.rs`.
4. A loop that calls a function or forces cells needs a `safe_point!`, and each long call in it `vm.opened(a, held, |vm| ..)`: then a collection can
   free what the call no longer needs. Read "The collector" in `docs/heap.md` first. `filter` in `builtins/lists.rs` is a model. For a set, use
   `vm.see_in_order(set, |vm, name, cell| ..)`. It has the order of Nix, and it keeps the set, so no safe point may be inside.
5. Say in `builtins/limits.rs` what limits its cost. See "Work ahead" in `docs/threads.md`.
6. Add the name to the test `has_the_names_of_nix` in `builtins/mod.rs`, and to `cases/first_names.txt` where Nix makes it: no test tells that it is
   missing there. A builtin with an experimental feature also goes to `EXPERIMENTAL`. With a host, a builtin exists only if Nix has it, too.
7. Record cases with real Nix: `cases/run.sh` for values and messages, `tests/traces.sh` for `cases/traces.txt`.

Call a function with `vm.called(f, &[x])`, and only then give its result to `need`: Nix has no reason for an error inside of the call. The line "while
calling the 'name' builtin" comes by itself. Return a cell without a force if the result is an argument. Make a set with `vm.set_of(&mut pairs, origin)`:
the origin, such as `vm.origin_of(set)`, has the positions of the names. If no name stays, take `vm.new_empty_set()`. A string that you make can be an older
object with the same bytes and context, so never change one.

## Add an operation

1. Add it to `operations!` in `code.rs`, with its operands and its use of the operand stack. The disassembler and the images read this table. A new kind
   of `Arg` or `Operand` also goes to `collect/uses.rs`, or the collector frees what the operation needs.
2. Emit it in `gen.rs`.
3. Add an arm to `Verifier::words` in `verify.rs`: what it takes and what is in `acc` after it. Without an arm, each debug build stops.
4. Add an arm in `run.rs`. The last arm is `unreachable_unchecked`, so an operation without an arm is undefined behavior. Rare work goes to
   a function in `slow.rs` with `#[cold]` or `#[inline(never)]`.
   - `save!()` comes before each function that can evaluate, print or make a message. Without it, only `fail_set` and the like are right: they make
     no message yet. `pc` is still at the operation then, and for `Next::Fail`, too.
   - If the function has a safe point, the frame can move: `(*cs).fp = word_of(fp)` before the call and `fp = at((*cs).fp)` after it, as in `JEQ`.
5. Look at the lists that name operations. If a new one is missing there, no test may tell:
   - `details.rs`: `takes_name`, `finds_name`, `selection` and `is_quiet`, for an operation of a selection. Else a line of the trace is missing.
   - `depth.rs`: `operators_from`, for an operator that is a call in Nix. It needs an operand `Length`, and `check_operator!()` in its arm. Else "stack
     overflow" comes at another depth.
   - `collect/uses.rs`: `look` and `step`, if it opens or closes a frame or fills slots. `ends_run` in `code.rs`, if nothing follows it.
6. Add an expression to `CASES` in `gen.rs`. A test there fails if an operation is never made.

A debug build verifies each new unit, and compiles it twice to compare the results. `vm.show_body(b)` is the disassembler.

## Add an operator

Three readers know the grammar, and each has its own list of operators. `docs/decisions.md` says why. In this order:

| Place | What to add | If you forget it |
|---|---|---|
| `lex.rs` | a `Tok`, and its byte in `single`. Two bytes: a line in `mark`, and `class::SECOND` for the second one | `front.txt` |
| `../grammar/nix.y` | the token, its level and its rule, as Nix has them. `make.sh` there writes `grammar.rs` | `front.txt`, and `make.sh --compare PARSER_Y` with the file of Nix |
| `exact.rs` | a `Symbol` at the place that the token has in `nix.y`, and an arm in `symbol_of` | the compiler; `front.txt` for the place |
| `parse.rs` | a `NodeKind`, its answer in `is_call_in_nix`, and a row in `OPERATORS` | the compiler; `front.txt` for the row |
| `quick.rs` | the first byte in `STARTS`, and the operator in `operators_here`, or in `operand` if it stands before its value | `front.txt`, if a case has the operator in parentheses or in a binding. Else **no test**: each file with it then needs the exact reader, too |
| `gen.rs` | `code` and `jump`. An operator that is only a call uses `call_operator` | the compiler |
| `tree_text.rs` | `node`, and `open_call` if it is a call in Nix | the compiler; a panic in `open_call` |
| `sym.rs`, `cases/first_names.txt` | the name of its function, where Nix has it in its order | the compiler for `sym.rs`; **no test** for the place and the second file |
| `tests/fuzz/src`, `tests/front/src/fuzz.rs` | `any_operator` and the function of its type, such as `int`, in `make.rs`; `strength` in `tree.rs`; `OPERATORS` in `state.rs`; its function in `HIDDEN_FUNCTIONS` of `data.rs`; `BITS` in the second file | **no test.** No random program has it |

Then add the builtin, and the operation if it has its own. Record cases for `cases/front.txt` with `tests/front/front.sh BIN record`. If a case calls the
function by its name, `GLOBALS` in `fronttest.rs` needs this name. At the end, ask `frontprobe agree FILE` about a file with the operator: it names each
reader that is not right. For this, the file must have no global names, or `NIX_GLOBALS` must name a file with them. `front.sh` makes one,
`$OUT/front/globals`.

The gate finds a gap in `quick.rs` only with files of Nixpkgs, and it reads one of eight. If a file has the operator in parentheses or in a binding, the
gate says "skip.rs is wrong". Else it fails only if more than 1 % of the good files are too hard for `quick.rs`.

For a new kind of node that is no operator, look at `position_of` in `source.rs`, too. It gives the place of the node for each kind that it does not name.

## Rules for the loop

Each rule comes from a measurement of nixos-server.

- One loop, and one `match` with all operations and no default. `pc`, `sp`, `cs`, `fp` and `acc` are locals of `run`. Do not pass a
  pointer to them to a function: a copy through memory makes the processor wait at each call. Functions that take and return the state
  cost 15 to 24 % more instructions.
- Calculate with addresses as numbers, with `wrapping_*`, and make the pointer last. `offset_from` is a signed division.
- Control records and code references have 32-bit addresses, and not indexes (-94 M of 4,000 M instructions).
- Make texts of errors in cold functions that take numbers (-47 M).
- Keep checks of indexes. Without them, the program was not faster.
- `.cargo/config.toml` has two options for LLVM. They copy the dispatch to the end of each operation; without them, a server needs 2 % more.
- Measure instructions first. The place of the code alone changes the cycles of a build by 4 to 5 %.
