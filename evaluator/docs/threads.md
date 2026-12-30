# Several threads

By default 8 threads evaluate, but no more than this process has processors. `par.rs` has the memory model, `par/schedule.rs` says who
runs, `team.rs` has claims and passes, `offer.rs` gives cells to the helpers, and `ahead.rs` has the rule for their work.

## Why the result is that of one thread

1. The main thread does what a sequential evaluation does, in the same order. The helpers force cells that it needs later.
2. Only the main thread writes to stderr, makes errors that stay, and ends the program.
3. **An error needs a second pass.** The first pass ends with an error, but not surely with that of Nix. `Vm::go_alone` stops the helpers and
   gives the thunks that failed their recipes back. Then one thread evaluates the same cells again. All other values stay.
   The form of `run` for one thread does not look at the end of a part of the heap, so the parts are joined before it starts.
   A host can catch the error and go on. Then `Vm::go_together` starts a new team, but only 32 times: each team takes new room in the heap
   and in the tables of the code. For an error that the host ignores (`EC_TRY`), there is no second pass: only the class counts.
4. **Some results need the order of one thread**: which names a set got first, or a text that a helper would print. Such code calls
   `vm.need_order()?`, and the program starts again with one thread and a new heap. It costs the time of the whole evaluation.

The log of Nix (`_NIX_EVAL_CORE_LOG`) has the line of the evaluator that asked for the new start. `NIXEVAL_COUNTS=FILE` shows each new
start, and the suites fail if a case has one and is not in `tests/starts`.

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

- `vm.may_print()` is the only door for a text to stderr. `vm.warn` and `vm.tell` ask it.
- `vm.need_main()?` comes before a read of the network, of a flake or of Git.
- `vm.see_in_order(set, |vm, name, cell| ..)` goes through a set in the order of Nix. With several threads the order is not known, so an
  error or a text in it needs a new start. `vm.unordered(count, |vm| ..)` is the part that does this; `count` is the number of ways to end.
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
- The main thread forces nothing out of the order of Nix, also not to know the result of `==` sooner. `vm.settle(&cells)` lets the helpers
  evaluate the cells, and the main thread only reads what is there. If this gives no answer, it needs the order. A helper may not ask the
  host. So the main thread asks for the references that helpers needed, and they try again.
- `settle` waits without an end only if each cell that is left has a helper that works, and Nix surely needs the cell. A helper that rests, that
  waits for a turn, or whose cell waits for a guess or for an open cell of the main thread does not count.
- The cells of `settle` come first. A helper with such a cell, or that one of them waits for, needs no share of the memory and has room beyond the
  goal of the collector (`let_helpers_use_for_asked`). If all other helpers rest at their limit, some put their tasks back (`end_rests_for_asked`).
  Without this, a large evaluation has no answer near the goal, and starts again with one thread.
- A host that asks for many small values, one after the other, says before which ones, and which attributes it reads (`soon` with
  `EC_NEED_SMALL`). The helpers do this before all that waits already. Before each question, the main thread looks if they still work on it.
- A guess is something that a helper evaluates and Nix perhaps not, inside of a value that Nix needs: `vm.guess(|vm| ..)`. The main thread does
  not wait for it, and makes no guess.
- The main thread needs the cells that it gave away last first, because they belong to what it evaluates now. So the queue has the order of the
  main thread (`Task::order`), and a task that a cell gives away has the order of this cell, its *root*. The helpers end one test of NixOS before
  they start the next one: many halves need much memory, and a collection stops them all. As long as a root made
  little (`ahead::order_for_tasks`), its tasks come after the whole cells of its list: for many small packages, each question for a part of a cell
  costs more than the part.
- All helpers together may be 64 MB and twice the memory of the main thread ahead of it, for this root and those before it. All work ahead
  together, with large results, may need 1 GB. At these limits, they rest.
- `ahead.rs` counts the pieces of the heap that a helper filled for a cell. When the main thread has used the cell, they are no work ahead any
  more. After a collection, only what is live in them counts.
- A helper that has to stop in the middle of a cell loses what it did. If a collection finds that most of the new heap is such a loss, and that the
  main thread used little of the rest, the helpers rest until there are 128 MB more, and each time for twice as long (`Goal::rest_helpers`).

## Many results

The results of the outermost set or list can be whole systems, and each one makes about 300 MB of garbage. `par/results.rs` has the rule for them.
`Vm::offer_results` starts it, and the main thread says with `Vm::pass_result` which one it comes to.

- A helper takes a result only if there is no other task. If the last ones were small, it takes many at once, as of an ordinary list. If not, it
  takes one, and at most four run at the same time: with more, they end no sooner, and a collection stops them in the middle.
- One starts only if the heap has room for all of it before the next collection. A collection waits for the end of a result, but not if the
  heap gets larger than `ROOM_TO_END`. So many systems need less than 1 GiB, more or less, and one more adds nothing.
- What a helper makes for a later result has its own count (`Task::is_far`). Only the limit for all work ahead together counts it.
- A helper that needs an answer of the host gives the result back. Then no helper tries one for some time, or until the main thread comes to the
  next one.
  With 2 or 3 threads, the helpers stop this after two such results if they have ended none. The usual reason is a store that does not
  have the source of the systems: the answer for each file is "not there", and nobody may keep it.
- With a host, `soon` starts it, but not with `EC_NEED_SMALL`. See `docs/nix.md`.

## Depth

Nix gives an error if too many calls are active where a thunk is needed first. So a helper writes the height of each evaluation to its thunk, and
the main thread looks at it at the first use (`height.rs`). A helper has the same limits as the main thread. After eight tasks that were too
deep, no helper takes a task until the end of the evaluation: in a chain that is nearly too deep, each of them loses its work.

## Interfaces that stay

| Name | Use |
|---|---|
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
