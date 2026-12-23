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

A repair needs a case in `../../crates/eval/src/cases/fuzz.txt`, or in `../semantics` if it needs a file. The expected result
comes from Nix.
