# Explain an evaluation error

You get an error and want to know where it is, what led to it and which
file to open. iets shows the source line with the node marked, the frames
that led there with the ones in your project first, the closest names to a
missing one, the values a failed `assert` or operator was about, the
frames of an infinite recursion's cycle, and which tree each file came
from. A run that fails nothing pays nothing for any of it. This page
explains where that work goes, what an error can't know, and how a change
to the error text is checked.
`docs/reference/errors.md` has the text and the record themselves.

## Where the work goes

Every piece of diagnostic information goes in the latest of four classes in
which it is still available. Work never moves to an earlier class to make
the code simpler.

| Class | When it runs | Budget | Allowed |
|---|---|---|---|
| C0, success | every evaluation | no instructions, no bytes | nothing: no field in a value, a thunk, an attribute or an environment, and no error handler on a call that ends in a tail call |
| C1, raise and unwind | every error, shown or not | a constant per frame, no formatting, no allocation beyond a vector push | facts as words: positions, symbols, pointers into the session heap |
| C2, report | an error that reaches you: once per run, once per failing job | bounded | reading and parsing files, edit distances, reading forced values; never evaluating |
| C3, opt-in | only under a flag | unbounded | whole-run instrumentation; no diagnostic needs it |

Errors are raised far more often than they are shown. `builtins.tryEval`
catches `throw` and `assert`, and nixpkgs' package walks call it once per
attribute. A parallel helper that fails throws its error away, and the
thread that needs the value evaluates it again. So C1 is hot in exactly the
workloads iets is measured on.

That is why a frame is a set of facts, not a line of text: the position of
a call and of its lambda, the symbol of an attribute, the name of a
builtin. Nothing in a session is freed until the session ends, so an error
may keep pointers into the heap and format them later. An error that a
`tryEval` it is inside will catch keeps no frames at all, since nobody sees
them.

## From a raise to the text

An error collects frames on its way out, and the report turns them into
text only when the error reaches the command.

```mermaid
flowchart TD
  raise[raise: message, position, the facts at hand] --> unwind
  unwind[each frame it leaves adds its facts] --> caught{caught by tryEval?}
  caught -- yes --> drop[dropped, with no frames]
  caught -- no --> report[the command reports it]
  report --> collapse[a repeating block of frames shown once]
  collapse --> balance[a long trace keeps its ends, the contexts and the project's frames, and counts each run it leaves out in place]
  balance --> source[source lines read again, nodes found by parsing again]
  source --> trees[each file named as you edit it, and the tree it came from]
  trees --> out[text on stderr, record under internal-json]
```

The report never evaluates. It reads only values that are already forced,
so it has no side effects and can neither fail nor recurse. It reads each
file it shows once, and shows no lines for a file whose line table no
longer matches the one the evaluation counted. The evaluator keeps only
where a node starts, so the report parses a file again to find the node an
error is about: the whole selection of a missing attribute, the condition of
an `assert`.

## Add a diagnostic

Each new diagnostic follows the same steps:

1. Write the case first: a `.nix` file in `tests/errors/` and the stderr you
   want. A case about a file in the store goes in `tests/errors/store/`,
   where `<storelib>` names a tree in a store of the test's own. The
   expected file is the specification, and the diff a reviewer reads.
2. Say which facts the message needs and where each is last available. A
   fact at hand where the error is raised is kept as a pointer at C1, and
   shown at C2.
3. Take a fact that needs a second look at the source, such as a span, an
   operand's text or a binder, from the syntax tree parsed again at C2.
   Never put it in the IR.
4. Print a hint only when the fix is certain. A guess goes in a `did you
   mean` line and the record's `suggestions`.
5. Run the checks in "Check a change".

## Check a change

Each change to the error path passes five checks, against a build of the
commit before it:

- **Size.** The IR node stays 32 bytes and a frame at most 32; both are
  asserts the compiler checks.
- **Instructions.** `nix run .#bench-callgrind` with a baseline saved from
  the commit before: no workload rises by more than 0.5 %. The `errors`
  workload raises 5,000 errors 50 calls deep under `tryEval` and stays below
  its count before frames were facts. The `reported` workload has
  `eval-jobs` report 1,000 such errors no `tryEval` catches, so it counts
  their frames and the report made of them.
- **Wall time.** `nix run .#bench-ab -- BEFORE AFTER`: no scenario's interval
  starts above +2 %, and peak memory rises by at most 1 %.
- **Output.** `bench-ab` also compares outputs. A change to the error text
  may change stderr and the `error` field of `eval-jobs` lines, and nothing
  else.
- **Corpus.** `cargo test --test errors` passes, and the diff of the expected
  files is exactly the change meant.

Save the baseline and measure the change in one sitting. The `render`
workloads read files in a sandbox, and their counts moved by 1.5 % between
two runs of the same binary a few hours apart.

## Measurements

Measured on 2026-12-16, with Callgrind instruction counts of the `errors`
workload:

| Step | Instructions | Against the start |
|---|---:|---:|
| Frames formatted while unwinding | 676,985,047 | |
| Frames as facts | 241,738,298 | −64 % |
| No frames under `tryEval` | 227,857,599 | −66 % |
| The full report: source lines, trees, suggestions | 228,576,358 | −66 % |
| Notes, cycles and lazy values in the full trace | 236,460,801 | −65 % |
| A position on every variable | 236,461,056 | −65 % |

At each step every other workload stayed within 0.5 % of the commit
before, and against the start most fell: `calls` by 1.3 %, `hello` by
0.3 %. Rendering the report costs nothing while evaluating, because it
runs only when an error reaches the command; the 0.3 % that step added to
the `errors` workload is the detail each error now carries when it is
raised. Notes, cycles and lazy values cost the `errors` workload 3.5 %:
each thunk an error leaves now checks whether the error will be caught
and whether it is the thunk a recursion found. Every error in that
workload is caught by `tryEval`, which keeps no frames, so it measures
raising and unwinding, not pushing frames: those are pushed only for an
error no `tryEval` catches, one that reaches you or one a parallel helper
throws away. In
`bench-ab`, run for frames as facts, the report and the notes, no
scenario's wall-time interval started above +2 %, and peak memory rose by
at most 0.9 %. Until the report changed the text, the outputs matched.
After, only the `error` field of failing `eval-jobs` lines differed.

A position on every variable makes the IR cache of nixos-server 7.5 %
larger, 24.4 MiB against 22.7 MiB (`bench/cache-growth.nu`), and costs the
`bench-ab` scenarios that load it 0.5 % more instructions. Their wall-time
intervals started below +2 %.

## What an error can't say

These are limits of the design. The first three are why the text stops
where it does.

- **A forced value has no origin.** A thunk knows its expression only until
  it is forced, strings are shared by content and small integers are
  immediates. iets can say where a value came from only when it is an
  attribute selection, whose attribute has a position, or a variable,
  whose binding has one.
- **The trace says who forced a value, not who built it.** Evaluation is
  lazy: the call that passed a wrong argument has usually returned before
  the argument is forced, and an environment doesn't record its call site.
  Nix has the same limit.
- **A module system error is a string.** For a NixOS option error the
  evaluator sees a `throw` with a message. The file that made the bad
  definition is known to nixpkgs' module code, not to iets. The trace keeps
  the contexts nixpkgs adds and drops the plumbing, but it can't add a
  location nixpkgs didn't put in the message.
- **Some sources have no file.** An input iets fetched itself lives packed
  in its input store, and its `/nix/store` path may not exist. iets prints
  its lines and says `held in the input store`, but there is no file for an
  editor.
- **Positions are starts, and nodes share them.** `a`, `a.b`, `a.b c` and
  `a.b c + d` start at one offset, so a mark covers a whole node only when
  the error says which kind of node it is about.
- **The source may have changed.** Text isn't kept, and with the IR cache a
  file is read but never parsed. Lines are read again when the error is
  reported, and left out unless the same file still holds the same bytes.
- **Tail calls limit context.** A frame for each `if` or operator would put
  an error handler on calls that end in a tail call, which costs stack and
  instructions on every run. Frames exist only where an error branch already
  did: calls, builtins, attribute and thunk forces.
- **Eager work is paid for every caught error.** A suggestion or a value
  rendered where the error is raised would run thousands of times in a
  nixpkgs walk. A type error still renders its value there, and isn't
  catchable.
- **The whole trace needs a second run.** Errors are never cached, so
  `--show-trace` evaluates again.
- **A helper's error isn't reported.** A parallel helper may fail in a thunk
  the sequential order never reaches. Reporting several independent errors
  from one run would need an order and a rule for effects.
- **A real stack overflow has no trace.** When the guard page is hit, the
  signal handler prints and exits. Only the `max-call-depth` error unwinds.
- **`eval-jobs` output changes with the text.** The `error` field of a
  failing job holds the text, and tools that read nix-eval-jobs output see
  the new layout.
- **An error is shown while its session lives.** Frames, and the values a
  note reads, point into the session heap, like any value the library
  returns, so a report is made before the session ends and owns its
  strings.
