# Random programs

`run.sh hunt SEED COUNT` makes random Nix programs, runs them in Nix 2.36.0 and in our evaluator, and compares the results.

- `src/make.rs` makes a syntax tree with types. A small part of the choices is wrong on purpose. `src/types.rs` has the
  builtins, `src/data.rs` the texts and numbers, and `src/tree.rs` prints a tree with random spaces and comments.
- `oracle.cc` is linked with the libraries of Nix. It runs each group of programs in a child process, because a stack
  overflow or a loop must not stop the others. `batch/main.rs` is the same for our evaluator.
- Both have a store that is only read, no import from a derivation, and `max-call-depth = 1000`.
- `src/outcome.rs` compares the value, the class of an error, its message, and the lines of `trace` and warnings.
  `PLACES=1` compares the positions and traces of errors, too.
- `src/reduce.rs` makes the program of a difference small. The report has two programs for each kind of difference.

The report counts «repeated» apart. In `let l = [ l ]; in …`, the cell of `l` holds a copy of the list. So the text of the
list is `[ [ «repeated» ] ]` if Nix has the copy (`l + 1`), and `[ «repeated» ]` if it has the cell (`throw l`). Our
evaluator does not always know which one Nix has when a builtin made the cell. Only a trace or an error shows this.

It counts «late check» apart, too. By default, a helper thread looks for syntax errors and unknown names while the
evaluator runs (`docs/decisions.md`, 1). So a `trace` can print a line before the error comes. With `MODE=all`,
the check comes first, and there is no such difference.

`STATE=1` makes other programs: `let v0 = …; v1 = …; in builtins.seq (OPERATION) [ v0 v1 ]`, printed without `--strict`.
They show what an operation evaluated in its operands, and whether two results are one object. `src/state.rs` takes each
operator, builtin and form of the language equally often. The formats `n` and `y` are JSON and XML without `--strict`.

`GROUP=100` gives each process at most 100 programs. A new process starts at the same program in both evaluators: after a
syntax error or an unknown name, too. Our evaluator needs a new state after such a program, and the names that a process
knows already change the order in which it visits attributes.

`DEPTH=50` sets another `max-call-depth`. Then many programs reach the limit. At exactly the limit, a value can come here
where Nix has an error: we do not count the last call of a builtin that calls nothing. The smaller `DEPTH` is, the more
often this occurs: 2 of 20,000 programs with 30, and nearly each difference with 7.

`../random/threads.py SEED COUNT BIN` runs programs with one thread and with 8, without Nix. It compares the values and all of stderr.
The programs come from `../random/dense.py`: short ones, with many errors, texts, dynamic names and comparisons. `FUZZ=PROGRAM` takes
the longer ones of `fuzz`, with right types. `dense.py` found five defects in 100,000 programs that `fuzz` did not find in
280,000, so run both.

`images FOLDER SEED COUNT FILE..` is about compiled code from another process (`crates/eval/src/image.rs`), without Nix. It changes words of an
image, gives it right hashes, and evaluates the files with it. Another value is possible, and an access to a wrong address is not.
`files/image.nix` has each form of code. Run it as a debug build and as a release build, and after each new operation or table.

A repair needs a case in `../../crates/eval/src/cases/fuzz.txt`, or in `../semantics` if it needs a file. The expected result
comes from Nix.
