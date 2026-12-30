# Several threads

By default 8 threads evaluate, but no more than this process has processors. `par.rs` has the memory model, `par/schedule.rs` says who
runs, `team.rs` has claims and passes, `offer.rs` gives cells to the helpers, `ahead.rs` has the rule for their work, and `early.rs` has the
effects of their work.

## Why the result is that of one thread

1. The main thread does what a sequential evaluation does, in the same order. The helpers force cells that it needs later.
2. Only the main thread writes to stderr, makes errors that stay, and ends the program.
3. **An error needs a second pass.** The first pass ends with an error, but not surely with that of Nix. `Vm::go_alone` stops the helpers and
   gives the thunks that failed their recipes back. Then one thread evaluates the same cells again. All other values stay.
   The form of `run` for one thread does not look at the end of a part of the heap, so the parts are joined before it starts.
   An evaluation with one thread needs no second pass, and has given the messages of the text of the error already. So the first helper does not
   start for such a text (`Vm::stay_alone`).
   A host can catch the error and go on. Then `Vm::go_together` starts a new team, but only 32 times: each team takes new room in the heap
   and in the tables of the code. After that, the form of `run` for one thread has values of helpers that nobody has used yet, so it looks at `EARLY`, too. For an error that the host ignores (`EC_TRY`), there is no second pass: only the class counts.
4. **An effect of a helper comes when the main thread uses the value.** Nix writes an object, says a message, reads a file and gives a number to a
   new name when it evaluates an expression. A helper only notes this in its log. See "Effects" below.
5. **Very few results need the order of one thread.** Such code calls `vm.need_order(why)?`, and the program starts again with one thread and a
   new heap. It costs the time of the whole evaluation, so it is only for what a user can see: a value, or which error comes and its text.

**A message never causes a new start.** Exact are the values, the paths of the derivations, which messages appear, how often each one appears, and
the error that the user sees. With several threads the order of messages may be another one; with one thread it is that of Nix. Point 4 gives the order of
Nix with several threads, too, but the messages of code that Nix runs only for the text of an error come in the second pass, so after others.

The log of Nix (`_NIX_EVAL_CORE_LOG`) has the line of the evaluator that asked for the new start, its reason, and the last error at that time, which something has perhaps caught.
`NIXEVAL_COUNTS=FILE` shows each new start, and the suites fail if a case has one and is not in `tests/starts`.

## Effects

- The part of the log that belongs to one thunk is a span. The state of the thunk has the number of its span in place of the height. `Vm::use_early`
  is the first use by the main thread: it gives the height, and `Vm::need_span` does the effects, each one time. If a helper uses such a value, its
  own log gets the number.
- The main thread uses each value where Nix evaluates it first. So its log of names (`rank.rs`) is that of Nix, and it always knows the order of the
  names of a set: `vm.knows_order()`.
- A helper does not know this order. It goes through a set with `vm.walk_ahead(names, step)`, which notes the effects of each name. The main thread
  puts the names in order, and does the effects up to the last step of Nix. If two steps end in different ways, the helper gives up.
- A helper forgets the effects of a guess that does not count (`forget_effects`).
- A thunk that fails in a helper runs again if somebody needs it, but Nix keeps its error and gives its messages one time. So a helper gives up if
  `tryEval` catches an error, and a thunk that failed had a message: its own, or one of a value that it used. A span has a bit for this.
- A name or a file that the main thread has in its log already is not noted (`Known` in `rank.rs`). That keeps the logs small.
- `effects.rs` has the logs. All threads read them without a lock: a helper writes the state of the thunk after its effects. An effect needs 4 bytes
  and a span 8. They stay until the end of the evaluation: about 270 MB for one system of nixpkgs. A full table is no error: the helper gives its thunk
  back.
- A literal that a helper read is `DONE` and not `EARLY`, because Nix has no thunk there.
- **`EARLY` does not say that Nix has a thunk.** Perhaps the main thread used another value for which the helper made this one. Only a printer can see
  the difference, so it asks `vm.known_value(cell)`, and this is a reason for `need_order`.

What still needs a new start, and why:

| Place | What the user would see |
|---|---|
| `Vm::known_value` | whether a printed value has «thunk» at this place |
| `Vm::use_early` and `Vm::note_deep_error` | whether there are too many calls, and where |
| `slow.rs`, a value that failed in a `tryEval` and fails again | the trace of this error |
| `report.rs`, a function that has a value now | the place of an error |
| `team.rs`, a call of a function with a value and an error | which of them comes |
| `added.rs`, the first question to the store that failed; a file that nobody can read, before the next question to a filter | which error comes |
| `gen.rs`, no room for the functions of several threads | an error in place of a value |
| `check.rs`, a syntax error in a file, without a host | an error in place of a value |

## Rules for each line of code

- **Read a word that another thread can write one time**, with `par::read` or `par::read_both`, into a local. Such words are the state of a
  thunk and its second word, a slot of a mapped set, the second and third word of an overlay, a cache in the code, and the address of late code.
- Write such a word with `par::publish`, after all that a reader finds through it. Two threads can compute the same slot. So use `par::fill`
  or `par::replace`, and go on with the word that these return.
- Read a thunk with `heap.settled(cell)` if the evaluation uses the value. It gives nothing for a value that a helper made and that the main
  thread has not used yet: `vm.force` checks its height first (`height.rs`). `heap.done(cell)` is for all others, such as a printer.
- Do not write a value back into a list or a slot if `par::is_on()`.
- After a call that can evaluate, `Err(Failed)` or `ERR` can also mean "this thread gives up". So return it at once. Only `tryEval` catches
  an error, and it asks `vm.may_catch()`.

**Locks**

- Change a shared table only with its lock. A debug build tests this at each write.
- A read of an entry needs no lock: an entry does not change after its number is known. A search, `len()` and `all()` need
  `let _lock = table.lock();`, and an insertion looks again after the lock.
- **Do not evaluate, wait, parse or read files while you have a lock.** The order of locks: files, derivations, blocks of code, contexts or
  origins, shapes, symbols. The connection to the daemon has a lock of its own.
- New code needs no lock: each thread fills blocks of its own (`room.rs`). It runs in `vm.in_block(|vm| ..)` or `vm.add_body(|code| ..)`, and it
  can run a second time. The numbers of two units need not follow each other: use `code.unit_of(pc)` and `code.bodies_of(unit)`.
- A new table for all threads is a `par::Shared`. A cache that is only for speed is a field of each `Vm`; a large one goes to
  `team::Caches`, and a thread that waits has none.

**Order and texts**

- `vm.say(message)` is the only door for a text to stderr. The code asks `vm.may_print()` before it makes the text. A helper may print, too: `say` keeps
  the message for the main thread.
- `vm.need_main()?` comes before a read of the network, of a flake or of Git, and before a text that shows a value.
- `vm.see_in_order(set, |vm, name, cell| ..)` goes through a set in the order of Nix, for the main thread. Code that a helper runs, too, uses
  `vm.walk_ahead` there.
- Code that makes a name of a set out of a text calls `vm.note_name(name)`, and code that reads a file `vm.note_file(file)`.
- A new reason for `vm.need_order` needs a line in the table above. A warning, a trace, or an error that `tryEval` catches is no reason.
- A builtin that is about to force many cells calls `vm.offer_items(list, How::Value)` or `vm.offer_slots(set, how)` first. One that calls a
  function for each item uses `vm.calls(f, list)` and `vm.do_call(&calls, i)`. Offer only what Nix surely forces if nothing fails, and in the
  order in which the main thread needs it.
- A helper that goes into a value asks `is_new_walk` first: a value can contain itself.
- A print without `--strict` shows which cells Nix has evaluated. So the caller asks `vm.prepare_to_show()` first.
- Code that Nix runs only for a trace can print. It runs in `vm.with_new_texts`.

## Work ahead

What a helper evaluates is perhaps never needed. Nobody may see this: no failure, no hang, no memory. `ahead.rs` has the rule, `tests/ahead`
checks it, and `builtins/limits.rs` says for each builtin what limits it.

- A loop in native code has a `Pace` and calls `vm.go_at(&mut pace, cost, bytes)?`, or `vm.go_on_ahead()?` if a step is not small.
- The front end has no `Vm`. A loop of the parser calls `lexer.go_on()`, `exact.rs` has a `Pace`, and `quick.rs` looks at `runs.is_over`. What
  other threads need too, such as late code, runs in `for_others`: this work cannot stop.
- Before a large text, list or buffer: `vm.ask_room(bytes)?`. Before a set of any size: `vm.ask_names(count)?`. Before the read of a file:
  `vm.ask_to_read(path, most)?`. For the main thread, each of these costs one comparison.
- The main thread forces nothing out of the order of Nix, also not to know the result of `==` or `deepSeq` sooner. It goes through the values one after
  the other, and waits for a helper only at a value that it needs now.
- A host that asks for many small values, one after the other, says before which ones, and which attributes it reads (`soon` with
  `EC_NEED_SMALL`). The helpers do this before all that waits already. Before each question, the main thread looks if they still work on it.
- A guess is something that a helper evaluates and Nix perhaps not, inside of a value that Nix needs: `vm.guess(|vm| ..)`. The main thread does
  not wait for it, and makes no guess.
- All helpers together may be 64 MB and twice the memory of the main thread ahead of it, but at most 1 GB. At this limit, they rest.

## Many results

The results of the outermost set or list can be whole systems, and each one makes about 300 MB of garbage. `par/results.rs` has the rule for them.
`Vm::offer_results` starts it, and the main thread says with `Vm::pass_result` which one it comes to.

- A helper takes a result only if there is no other task. If the last ones were small, it takes many at once, as of an ordinary list. If not, it
  takes one, and at most four run at the same time: with more, they end no sooner, and a collection stops them in the middle.
- One starts only if the heap has room for all of it before the next collection. A collection waits for the end of a result, but not if the
  heap gets larger than `ROOM_TO_END`. So many systems need less than 1 GiB, more or less, and one more adds nothing.
- What a helper makes for a later result has its own count (`Task::is_far`). The limit for work ahead does not count it.
- A helper that needs an answer of the host gives the result back. Then no helper tries one for some time, or until the main thread comes to the
  next one.
  With 2 or 3 threads, the helpers stop this after two such results if they have ended none. The usual reason is a store that does not
  have the source of the systems: the answer for each file is "not there", and nobody may keep it.
- With a host, `soon` starts it, but not with `EC_NEED_SMALL`. See `docs/nix.md`.

## Depth

Nix gives an error if too many calls are active where a thunk is needed first. So a helper writes the height of each evaluation to its thunk, and
the main thread looks at it at the first use (`height.rs`). A helper has the same limits as the main thread. After eight tasks that were too
deep, no helper takes a task until the end of the evaluation: in a chain that is nearly too deep, each of them loses its work.

## Words that several threads use without a lock

| Word | Who writes | Order |
|---|---|---|
| entry of a log (`effects.rs`) | its helper, one time; later only the main thread, or a helper in its own log | `Relaxed`. The state of the thunk is written after it with `Release`, and read before it with `Acquire` |
| place of a chunk (`effects.rs`) | the thread that makes the chunk, one time | `Release`, and `Acquire` |
| a span (`effects.rs`) | its helper, before anybody has the number | as an entry |
| `Table::span_chunks`, `Log::size` | all, and the helper at its end | `Relaxed`: they are only numbers |
| `Known::names`, `Known::files` (`rank.rs`) | the main thread | `Relaxed`. A bit that a helper sees too late costs one more entry. If it sees the bit, the main thread noted the name before it can use a value of this helper |

A rare effect (a message, a walk, a folder) and a large span are in a table with a lock.

## Interfaces that stay

| Name | Use |
|---|---|
| `vm.knows_order()`, `vm.is_sequential()` | this is the main thread; no helper has started until now |
| `par::is_on()`, `par::has_helpers()` | more than one thread may run; a helper has started. Before the first one, the order is that of Nix |
| `par::wait_idle(vm)` | the only way to stop threads, for the main thread when it runs no thunk. After it, all sleep and nobody has a lock |
| `Vm::keep_room::<HELPER>()` | the only place between two steps that looks at the limits of the heap. False: the helper gives up |
| `Vm::border(done, all)` | between two items of the outermost set or list of `--json`. No thunk runs |
| record `NATIVE` | bits 8 to 14 of the kind are the `Next`, bit 15 is `HAS_LOOK` (`Vm::fence`), and the bits from 16 on are the native depth |
| state of a thunk | bits 0 and 1: the kind. `BUSY`: bits 24 to 29 are the thread, bit 30 is `WAITED`. `DONE`: bit 3 is `EARLY`, the bits after it a height |
| `sys::Part::step()` | what a thread takes of the heap at once: 16 MiB for objects and 8 MiB for thunks, and less near the goal of the collector |

## Prove a change

Before a change of `par*`, `team`, `offer`, `heap` or a shared table is ready, `tests/gate.sh` has to be good. Only its part `races` finds a wrong
order of memory. The random programs find less than half of the faults that somebody puts into the threads on purpose, so a second reader looks
for races, too. A setting that has no effect makes a test good for nothing: the suites count the tasks of the helpers.
