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
   and in the tables of the code. After that, the third form of `run` (`AFTER`) has one thread and values of helpers that nobody has used yet, so it
   looks at `EARLY`, too. For an error that the host ignores (`EC_TRY`), there is no second pass: only the class counts.
   Nix evaluates a thunk that failed only one time, so it must not run again for a later question of the host. An error from before the first helper
   is that of Nix and stays (`Vm::keep_failures`). A caught error after that is not complete. It stays too (`Vm::fail_caught_again`), and
   to show it takes a new start.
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
  Only steps with something new need the order, and most walks have none: the search for it can read all files.
- A helper forgets the effects of a guess that does not count (`forget_effects`).
- A thunk that fails in a helper runs again if somebody needs it, but Nix keeps its error and gives its messages one time. So a helper gives up if
  `tryEval` catches an error, and a thunk that failed had a message: its own, or one of a value that it used. A span has a bit for this.
- So code that a helper runs may not ask for a value again after it failed: with two questions in each level of a chain, 50 levels never end.
- A name or a file that the main thread has in its log already is not noted (`Known` in `rank.rs`). That keeps the logs small.
- `effects.rs` has the logs. All threads read them without a lock: a helper writes the state of the thunk after its effects. An effect needs 4 bytes
  and a span 8. What the main thread has used goes away in the next pause (`Table::shorten`), and 2 bytes for the height of each span stay.
- The rest goes away in a *sweep* (`effects::Needed`). Then the collector notes the number of the span in the state of each live thunk, and follows
  the spans inside of them. All other entries and messages are freed, and the numbers of whole chunks come again. If the main thread has used the span of a
  live thunk, the state gets the height. Two words of the old part that only look like a thunk can keep a span, and nobody writes to them.
  So no thread may keep the number of a span over a pause (`Early::forget_before_sweep`).
- A sweep comes with a collection if there are 4 million new spans, or 64 MB of messages that nobody has used. A table can have 67 million spans. At three
  quarters of it, the next collection is one of the whole heap. A full table is no error: the helpers give their thunks back and stop until the
  next sweep. 50 NixOS systems in one evaluation take 19 million numbers.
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

**Order of memory accesses**

A processor of the type x86-64 shows the writes of a thread to all others in their order. An ARM processor does not. So each word that
another thread can write needs a pair: the writer publishes it, and the reader reads it with an acquire. Two `Relaxed` accesses to
different words have no order at all, also if an `if` lies between them.

| What a thread reads | Pair | Why this is enough |
|---|---|---|
| state and second word of a thunk | `swap_both`, `change_both` → `read_both`, one access of 64 bits | who sees the state sees the value, and all that it points to |
| the same state after the main thread takes `EARLY` and the height away (`use_early`), or puts `EARLY` in (`make_early`) | `publish` of 32 bits → `read_both` of 64 bits | the two words lie in one line of the processor. The manual of ARM does not promise it for two sizes, so `real::half_of_a_thunk_that_is_done` looks at it on each processor |
| the bit `WAITED` | CAS of the 32 bits of the state ↔ the swap of 64 bits at the end | both change the same word, so the owner sees the bit or the CAS fails. The thread sleeps only after that |
| slots of mapped sets, caches in the code, late code | `fill`, `replace`, `publish` → `read` | who sees the word sees the object or the code behind it |
| `NumberMap`, `Numbers`, their address | `publish` of the last word → `read` | who sees `high` or the number sees the rest of the entry |
| entries of tables (`Table`), such as shapes, symbols, contexts, bodies | plain | the number of an entry comes to a thread only through one of the pairs above. The start of a table never moves |
| the room that a growing text or list has left (`USED`) | `change_both` ↔ `change_both`, after `read_both` | both threads change the same two words, so only one gets the room. A view says itself how long it is, so nobody reads the bytes of the other one |
| shape and `BOUND` of an overlay | `publish` → `read`, one after the other | who sees the shape also finds its entry. `BOUND` is an upper limit, and an old one is only larger |
| an entry of a log, and a span (`effects.rs`) | `Relaxed`; the state of the thunk after it: `Release` → `Acquire` | a helper writes its own log, and the number of a span comes only with the state of its thunk. After that, only the main thread changes the entry. Rare effects and large spans are in a table with a lock |
| the place of a chunk (`effects.rs`) | `Release` → `Acquire` | the thread that makes the chunk writes it one time. In a pause, the main thread can put the short form of a used chunk there and free the long one: no helper evaluates anything then, and it wakes with the lock of the turns |
| `Table::span_chunks`, `taken`, `texts`, `Log::size` | `Relaxed` | they are only numbers. The list of free chunks has a `Mutex` |
| `Table::sweeps`, and the place of a chunk that a sweep has freed | `Relaxed` | only the main thread writes it in a pause, and a helper reads it after it woke with the lock of the turns |
| `Known::names`, `Known::files` (`rank.rs`) | `Relaxed`, only the main thread writes | a bit that a helper sees too late costs one more entry. If it sees the bit, the main thread noted the name before it can use a value of this helper |
| what a `Lock` protects, also each part of a `Parts` | CAS `SeqCst` ↔ store `Release` | the next owner sees all that the last one wrote |
| `units_end` | `Release` → `Acquire` | who reads it (`all_units`) has ended all helpers before |
| `Signs::queued` ↔ `Signs::room` | all `SeqCst` | each side writes its own word and then reads that of the other one. An acquire and a release are not enough: both can see the old value, and nobody wakes the helper. `push` of a helper reads `queued` with `Relaxed` for its limit of tasks (`MOST_TASKS`): some more or some less change nothing |
| `Turns`, tasks and results, with the list of `soon` | the lock of the turns or of the queue | outside of it, `ready`, `open`, `stops`, `is_over`, `heap` and `lost` are hints. The thread looks again with the lock, or asks again in the next step |
| `guesses` | `SeqCst`, without a lock | the main thread looks again after each 5 ms of its sleep (`sleep_as_main`), so it only sees a guess one step later |
| `Signs::useless` | `Relaxed`, only the helper writes its own | the main thread adds the change since it began to wait. With an old number, it waits one step longer |
| `Signs::guess_counts` | `Relaxed` | it says only if this is another guess than 5 ms before. With an old number, the main thread waits one step longer or shorter |
| the goals for many results: `Limits` | all `Relaxed`, written with the lock of the queue | who starts or ends a result does it with the lock. All others only want to know if this is a good time for a collection. With an old or mixed answer it comes too soon or too late, and it stops all helpers first (`Vm::alone`) |
| `MADE`, `MADE_FAR`, `USED`, `FREED`, `LOST`, `HELPED` in `ahead.rs`, and `DUE` and `HEAP_TOUCHED` in `sys.rs` | `Relaxed` | numbers for the limits of memory. Nobody finds an object through them, and a pause sets them again while all others sleep |
| `ROOTS` in `ahead.rs`: `number`, `order`, `is_far`, `made` | all `Relaxed` | each helper writes its own root, and all add to `made`. They only decide which task comes first and who has to rest. A thread with an old number finds no root, or counts for the next one of this helper. The cells and pieces of roots that ended are in `TABLE`, with a `Mutex` |
| the last answer about the memory: `ALL_MEMORY`, `FREE_MEMORY`, `NEXT_QUESTION` in `sys.rs` | all `Relaxed`. The writer then sets `LAST_QUESTION` with its `Mutex` | an old or mixed answer only changes the time of the next question. Before a thread ends the evaluator, it asks the host itself, or takes the `Mutex`, sees a question of the last 5 ms, and then reads its answer |
| `CAN_END`, `MOST_MEMORY` | `Relaxed` | the host gives the same each time, or another limit that is as good. The first answer comes before the first helper starts |
| `IS_THERE` in `native/src/below.rs` | `Relaxed` | whether the kernel has `openat2`. With an old answer, the thread asks the kernel itself |
| `Turns::handed`, for a thread that wakes | the lock of the turns, then the `Mutex` of the `Parker` | who gives a turn writes it before the signal. After a sleep without a signal, the thread looks with the lock if it still waits |
| `ended_imports`, and `lost` for who waits for an import | `Relaxed` | the thread then takes the lock of the files and looks again |
| all of another thread in a pause of the collector | the lock of the turns, `Seat` | each helper writes that it rests, and only then the main thread reads |
| cells that the threads of the collector move | `publish` → `read`; `Done`, all `SeqCst` | mark bits are `Relaxed`: they say who does the work, and the end of the threads makes all visible |
| `INSIDE` and `IS_BROKEN` of `desk.rs` | all `SeqCst` | as `queued` and `room` |
| the limit of the depth, then `was_stopped` | `Relaxed`, then a fence | the hot path compares only the limit. The fence is on the path of the error |

`tests/litmus` has the hard ones with their ARM instructions. `par/schedule/order.rs` has them for Miri, which finds a missing order on each
computer, and for the processor itself. On an ARM computer, `cargo test real::` shows most missing orders in some runs.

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
- `vm.see_in_order(set, |vm, name, cell| ..)` goes through a set in the order of Nix. In a helper, it uses `vm.walk_ahead`. Code with a walk of its
  own does the same: it asks `vm.knows_order()` first.
- Code that makes a name of a set out of a text calls `vm.note_name(name)`, and code that reads a file `vm.note_file(file)`.
- A new reason for `vm.need_order` needs a line in the table above. A warning, a trace, or an error that `tryEval` catches is no reason.
- A builtin that is about to force many cells calls `vm.offer_items(list, How::Value)` or `vm.offer_slots(set, how)` first. One that calls a
  function for each item uses `vm.calls(args, f, list)` and `vm.do_call(calls, i)`. Offer only what Nix surely forces if nothing fails, and in the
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
  not wait for it, and makes no guess. If it needs something that its helper comes to only after a guess, it waits at most 100 ms for one guess. Many short guesses
  do not count together: the helper makes progress, and the main thread would do all of it again. But a helper notes the time of a comparison
  that Nix ends sooner (`Team::note_useless`), and this time counts together.
- The main thread needs the cells that it gave away last first, because they belong to what it evaluates now. So the queue has the order of the
  main thread (`Task::order`), and a task that a cell gives away has the order of this cell, its *root*. The helpers end one test of NixOS before
  they start the next one: many halves need much memory, and a collection stops them all. As long as a root made
  little (`ahead::order_for_tasks`), its tasks come after the whole cells of its list: for many small packages, each question for a part of a cell
  costs more than the part.
- All helpers together may be 64 MB and twice the memory of the main thread ahead of it, for this root and those before it. All work ahead
  together, with large results, may need 1 GB. At these limits, they rest.
- `ahead.rs` counts the pieces of the heap that a helper filled for a cell. When the main thread has used the cell, they are no work ahead any
  more. After a collection, only what is live in them counts, and after the next one, nothing: else the cells that the main thread never comes to
  would let all helpers rest until the end.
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
| `vm.knows_order()`, `vm.is_sequential()` | this is the main thread; no helper has started until now |
| `par::is_on()`, `par::has_helpers()` | more than one thread may run; a helper has started. Before the first one, the order is that of Nix |
| `par::wait_idle(vm)` | the only way to stop threads, for the main thread when it runs no thunk. After it, all sleep and nobody has a lock |
| `Vm::keep_room::<HELPER>()` | the only place between two steps that looks at the limits of the heap. False: the helper gives up |
| `Vm::border(done, all)` | between two items of the outermost set or list of `--json`. No thunk runs |
| record `NATIVE` | bits 8 to 14 of the kind are the `Next`, bit 15 is `HAS_LOOK` (`Vm::fence`), and the bits from 16 on are the native depth |
| state of a thunk | bits 0 and 1: the kind. `BUSY`: bits 24 to 29 are the thread, bit 30 is `WAITED`. `DONE`: bit 3 is `EARLY`, the bits after it a height |
| `sys::Part::step()` | what a thread takes of the heap at once: 16 MiB for objects and 8 MiB for thunks, and less near the goal of the collector |

## Prove a change

Before a change of `par*`, `team`, `offer`, `heap` or a shared table is ready, `tests/gate.sh` has to be good. Its part `races` finds an
access without a pair, but not a `Relaxed` one, and not an acquire that has to be `SeqCst`. `sanitize.sh order` finds these, if there is a
test of the protocol. The random programs find less than half of the faults that somebody puts into the threads on purpose, so a
second reader looks for races, too. A setting that has no effect makes a test good for nothing: the suites count the tasks of the helpers.
