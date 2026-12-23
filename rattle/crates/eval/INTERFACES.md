# Interfaces of the evaluator

The design is in `~/tmp/rattle/design`. `DECISIONS.md` comes first, then `DESIGN.md`. If Nix 2.36.0 and the design
disagree, Nix is right.

## Who owns which file

| Team | Files in `src/` |
|---|---|
| A | `word` `sys` `lanes*` `heap` `sym` `shape` `set` `table` `testing` |
| B | `lex` `strings` `scan` `lanes_scan` `skip` `parse` `exact` `grammar` `quick` `show` `check` `passed` `fronttest`, and `../grammar` `../front.sh` |
| C | `code` `gen` `source` `verify` `disasm` `origin` `pos` |
| D | `run` `slow` `ops` `error` `assert` `details` `report` `rank` `alias` `depth` `dynamic_function` |
| E | `builtins/*` without `paths` and `stores`, `regex` `escape` `json` `toml` `version`, and `cases/*` |
| F | `ctx` `hash` `spath` `nar` `drv` `files` `internal` `added` `store` `daemon` `sqlite` `git` `flake` `settings` `builtins/paths` `builtins/stores` `nix/*` |
| G | `print` `print_xml` `cli` `main`, and `../../tests` |

`vm.rs` and `lib.rs` have no owner. Do not add a field to `Vm`: each module has its own struct there (`SetState`, `Drvs`,
`Files` and so on), and its owner adds fields to that struct. An option goes to `Options`, one line.

In the file of another team, do only this: add a line to a table (a symbol, an operation, a builtin), or repair a bug with
a test. Say both in your report.

`unsafe` is allowed in `heap` `shape` `set` `run` `slow` `code` `lanes*` `sys`, and in no other file.

## What is fixed

- The words of `word.rs`, and the layouts of the objects and thunks in `heap.rs` and `set.rs`.
- The operations in the table of `code.rs`, with their operands and what they do to the operand stack.
- A failure is `ERR` or `Failed`, and `vm.error` has the error. Set it with `fail`, `failed`, `fail_type` or `unsupported`.
  `Class` decides whether `tryEval` catches it. There is no unwinding.
- Each `pub` function that DESIGN.md section 20 names. New functions are free. To change a fixed one, report it.
- A Rust reference into the heap ends at the next call that can evaluate or allocate. Copy the word or the text first.
- A word that native code keeps over a call needs no root: nothing moves, and nothing is freed.
- A string that you make can be an older object with the same bytes and context. So never change a string.
- Make a descriptor only with `desc::{local, thunk, constant, function, wide_local}`, and read it with `desc::read`.
- The tables of the code that the run loop reads are a `FixedTable`, each at a fixed address (`sys.rs`). A full one ends the
  program with a text.
- A large set literal has the operation `LSET`, a small one `SET`. A place that looks for one of them needs both.
- A large union of contexts waits until somebody reads it (`ctx.rs`). So take the elements with a function of `Ctxs`.
- A list that can get large is a `Table`, and a hash table is a `Numbers` or a `NumberMap`. They take memory in large steps,
  and give it back. `--stats` has a line for the memory of each group of tables.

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
    ../../tools/build.sh test nixeval                         the same tests with rattle
    nix develop ../../.. -c cargo build --release
    ../../tools/build.sh o3 nixeval_cli                       the program: $OUT/nixeval_cli.o3
    ./workloads.sh BIN                                        the four workloads and their instructions
    ~/tmp/rattle/design/semantics/run.sh check BIN            246 cases from Nix

The instructions of a workload may not grow without a reason in the commit message. The rattle build has:
hello 292 M, minimal 2953 M, server 3828 M, plasma 6400 M (`workloads.sh` counts with `--check off`). About 900 M of plasma are
searches for the order of names (`rank.rs`): `==` of gem sets needs it, and hackage-packages.nix is 16.7 MB long.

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
only if it has the time 1, as a link in the store can lead to a file that changes. Instructions without and with a warm
cache: hello 332 M and 295 M, minimal 3529 M and 2977 M, server 4422 M and 3853 M, plasma 7035 M and 6431 M.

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

## What is not done

These give the error "not supported yet", with exit status 1:

- downloads, also of flakes and of `fetchTarball` without a known hash; `fetchMercurial`, `fetchClosure`, `outputOf`
- submodules, LFS and signatures of Git repositories; Git URLs of the form `host:path`
- `restrict-eval`, and `nix-instantiate` without `--eval`, `--parse` or `--find-file`
