# The heap

`word.rs` has the table of words, and `heap.rs` the layouts of objects and thunks. This text says why they are so, and what each user of
the heap must keep.

## Words and cells

A value is a word of 32 bits: an address in the heap in units of 8 bytes, or a small value itself. A *cell word* is the identity of a value
cell of Nix. It can be a thunk, also one that is done. A *value word* is never a thunk. `vm.force(cell)` gives a value.

- Half the size of a pointer is half the memory: a server needs 261 MB, and 704 MB in Nix.
- A thunk that is done keeps its cell in a slot if the identity of the value can be seen: a set, a list, a function, a float. For other
  values, a reader writes the value back into the slot. It does not do this if `par::is_on()`, because another thread reads the slot.

## Addresses

One area is reserved from `BASE = 0x5C00_0000` on, and everything has a constant place in it (`sys.rs`). So an access is one instruction with
a constant. From low to high:

| Place | Content |
|---|---|
| `0x0040_0000` | a program that is not position-independent |
| `0x1800_0000` to `0x5800_0000` | five tables that the loop reads, each at 256 MiB from the one before |
| `BASE` | the operand stack of the main thread, 64 MiB, then 8 MiB for each helper |
| then | the code and the constant objects, 1 GiB. All addresses up to here have 32 bits, and the code starts below 2 GiB |
| then | the objects, up to 16 GiB after `BASE` |
| `BASE` + 16 GiB | the thunks, 8 GiB |
| then | the other tables of the code |

- `BASE` was `0x4000_0000` at first. Then 92 of 1,000 starts failed, because the system puts the `brk` heap of a fixed program at a random place
  in the first 1 GiB after it. `BASE` and all tables are above the program and below 2 GiB, or far above.
- After each stack there are 2 MiB without access, and after the objects and the thunks 64 MiB. An access there ends the program with a
  text (`native/src/fault.rs`), so the hot paths need no check. A result that is larger than this guard asks first.
- With a host, no page is huge. A program for users must not depend on free areas of 2 MiB: without them, each huge page costs a
  long search. With them, huge pages save about 5 %.
- Alone, the areas ask for huge pages from 4 MiB to 2 GiB. At each look at the heap (`collect/goal.rs`, at most 32 MiB of new objects),
  `Region::look_at_huge_pages` compares the time that the system needed with the new bytes. If the sum is 200 ms above 1.5 ms for each
  MiB, the rest of the evaluation has small pages. Without free areas, all of Nixpkgs needed 9 to 17 s of system time, and now 2.3 s, as
  with small pages. 16 systems needed up to 5.3 s, and now need at most 0.7 s. With free areas, they need 0.14 s, and small pages 0.4 s.
  The gain is only the time for huge pages that fail. A host and a computer with enough free areas get nothing from this rule, and
  small pages from the start can still be faster: all of Nixpkgs with 8 threads needs 4 to 6 s of system time then, and up to 10 s with
  the rule.
- One evaluator for each process: the addresses exist once.
- On macOS, `BASE` is `1 << 44`: see `macos.md`.

## Sets

A set is `Set` (a shape and its slots), `Mapped` (`mapAttrs`, or a large literal: a slot is a `HOLE` until somebody reads it) or
`Overlay` (`a // b` of large sets: the layers). Read a set only with the functions of `set.rs`.

- **The same shape number means the same names**, and the other way round.
- A name array starts at a multiple of 32 bytes and is filled with `NONE` up to a multiple of 8, for the lanes.
- An origin is a number of 24 bits for the places where the names of a set were written (`origin.rs`). 0 means: no place.

## Texts and lists that grow

The content of a string or a list can lie in another object (`heap/views.rs`): a long result of `+` and `++`, a long part of a string, the
result of `tail`. So a loop that makes a text longer needs little memory. Read them only with `text_of`, `str`, `items` and `item`.

A view costs 24 bytes for a string and 16 for a list, and it keeps its owner. A part with less than half of the text is a copy. A buffer
is an object that is no value: the room outside of the part in use has no meaning.

## The rules for `unsafe`

| No. | Rule | Who keeps it |
|---|---|---|
| U1 | A word of an object in a slot is a complete object. Fill all fields before the next allocation or force | `heap.rs`, `set.rs` |
| U2 | A word of a thunk points to a thunk with a valid state | `heap.rs` |
| U3 | A set has as many slots as its shape has names. A mapped set has two words more. Read the kind before the size | `set.rs` |
| U4 | A `HOLE` is only in a slot of a mapped set, and no function gives it to others | `set.rs` |
| U5 | No object and no thunk points to a frame on the operand stack. Such a frame moves to the heap first | `run.rs` |
| U6 | A frame can have two copies for a short time. A slot is filled once, and slot numbers are never used again in a body | `gen.rs`, the verifier |
| U7 | The code reads only slots that are filled | `gen.rs`, the verifier |
| U8 | `pc` stays in one body, and jumps go forward | `gen.rs`, the verifier |
| U9 | A table never moves. An entry does not change, but for caches and the address of late code | `code.rs` |
| U10 | Each name array has 32 readable bytes after its end. They can have any value. Each source text has 64 zeros | `shape.rs`, `padded.rs` |
| U11 | A slice of the heap ends at the next call that can evaluate or allocate. Copy the word or the text first | the signatures |
| U12 | A thunk that is done or failed does not change again. A busy one has one control record | `run.rs`, `team.rs` |
| U13 | A builtin gets its arguments as an index into the operand stack, and `sp` is above them | `run.rs` |
| U14 | `cs` and `sp` never pass their limits: each push and each new frame looks | `run.rs`, `depth.rs` |

A debug build checks each word that these functions get, and verifies each new body. The same checks in a release cost 10 to 21 %. The
maintainer wants speed: a check comes into the release only for a fault that a program can reach, with a measured price.

## The collector

The header of `collect.rs` has the design and the rule for all code. In short: only a *safe point* frees or moves something. Native code can
keep words over a call, because a safe point in the call frees only what was made later. So a new builtin needs nothing.

If a builtin runs a loop that calls a function or forces cells, add a `safe_point!`, or only what each single call makes can be freed. If it
forces something that can be large, use `vm.ready(caller, cell, held)`, and `vm.opened(args, held, f)` for a call: without them, all garbage that
is older than the call stays until its end, with all that it reaches later. This is worst for the outermost calls, which start in a small heap.
If a later change gives such code one more word, also inside of a struct, name it there.

| Name | Use |
|---|---|
| `safe_point!(vm, caller, [WORD..], [HELD..])` | between two steps of a long loop. The words that it names get their new values. All others are wrong after it |
| `Vm::ready`, `Vm::ready_value` | forces a cell and returns it, or its value. The words in `held` get their new values, and all others are wrong after it |
| `Vm::opened`, `Vm::opened_by` | the same for a call |
| `Vm::{keep, kept, keep_other, forget}` | a stack of words for native code that calls something with its own `Caller`, such as the writer of JSON |
| `Caller::{Builtin, Operation, Program, Any}` | who called a function with a safe point. A function that has other words gives `Any` to what it calls |
| `Vm::{hold, held, drop_handle}` | the words of the program, or of a host, which has nothing on the stacks |
| `Vm::between_results`, `Vm::end_results` | for a loop that turns one value after the other into text. The heap can go back to an older state there |
| `Vm::keep_all()` | everything stays for ever, because code has a word of it. A helper cannot do this: it stops |
| `Vm::keeping(origin, f)` | keeps the list of an origin that the code reads after `f` |
| `Errors::{set_aside, resume, drop_waiting}` | an error waits while something else runs |
| `Vm::look_soon()` | native code that makes much without a call: the next safe point looks at the heap |

**Where words are.** `collect/tables.rs` has the list of all that keeps words, and `Vm::move_tables` gives them their new ones. It names each
field of `Vm`, so a new field does not compile without an answer. A new cache with words is a field of `ByWord`.

**When it comes.** `collect/goal.rs` has the rule: when the heap has more bytes than Nix would need for the live values, when the tables
that it can free have become large, or when an area is half full. Nothing is freed before 512 MiB, so an ordinary system has no collection.
After the first one, 256 MiB are enough: what leaves little also costs little. The goal does not grow with the number of threads.
With a host, all these numbers are smaller if there is little free memory (`sys::part_of_memory`).

- Nix needs three to five times the bytes of the same live values, so its memory alone is a bad goal. A heap of more than 1000 MiB is only good
  if at least half of it is live, or a third with one thread.
- If a collection of all of the heap leaves more than half of it, a quarter is enough: the program will keep what it makes next, too, and each
  collection reads much and frees little. All jobs of Nixpkgs need 5 collections then in place of 8, and a quarter of the time less.
- The heap may always become as large again as it was: the process has had this memory, and fewer collections need less time.
- It becomes larger only after a collection of all of it. A collection of the new part counts the old garbage as live, and the goal would be
  twice of that.
- In a smaller heap, the next collections look only at what came after the last one, as long as the old part is small enough to keep some garbage.
- What is live in the middle of a large result is garbage soon. So such a collection gives no larger goal than the limit for large results
  (`par::room_to_end`), and the next one after the result looks at all of it (`Goal::is_inside`).
- Free memory goes back to the system only if one of the two areas needs it from the other (`Heap::needed`). More than that costs much: the
  program gets the same memory again.
- Limits of the tests: 1.3 times the peak of Nix with one thread, and with several threads the larger one of 1 GiB and 1.5 times the peak of Nix.

**Several threads.** Only the main thread starts a collection (`collect/pause.rs`). Each helper ends its task at the next thunk and gives the
rest back, so it has no word between two tasks. Then all mark and move together. If a helper has a whole system, this loses much work. So the
collection waits for the end of it, up to a limit (`par/results.rs`).

**With a host**, all numbers that Nix has are roots (`host/numbers.rs`), and so is what Nix said (`HostState::words`). Between two outermost questions,
nothing else has words, so a collection comes there, too: it can free what the last question made. There is no way back to an older heap.

- A number has the count of the collections before it, so the word of a number that Nix gave back never looks like another value. Each question
  with such a number ends the evaluator (`EC_DEAD`).
- After Nix gave numbers back between two questions, the whole heap is collected at once if this can free much (`Vm::take_back`). Inside of a question, the next
  safe point does it.
- The cells for values of Nix (`HostState::cells`) are not roots. If one has its value, the value takes its place. If nothing has the cell, its number
  goes back to Nix. Only a function, a list or a set keeps the number for its value, because it can go to Nix again.
- With little memory, the goal is at most one half of what the heap can have, and the helpers stop when two thirds are full.
  What a collection left empty in the process is no used memory for them. After the first one finds no memory, none starts until the next collection. If only 1 part in 16 is
  free, the next safe point collects if an eighth of the heap is new after its fence (`Vm::is_memory_full`), what it freed goes back to the system,
  and the helpers rest for some collections. Without the rule for the new part, a program that needs nearly all memory would only collect.
  `docs/nix.md` says what a full memory means, and `sys::need_memory` is for each large step between two safe points.

A helper that is in a function of the host can stay there for ever: a pipe can have no writer. The main thread waits for it 20 ms, and
then takes its part of the heap and its thunks (`Team::take_from_those_away`). The thread sleeps when it comes back, and another one gets its
turn. So such a function gets no address of the heap from a helper (`desk::any_with`), and one that has a lock always comes back.

A collection reads the old part from one object to the next. So no object and no thunk may start before the place that `Heap::new_border` gave
and end after it, and the words after the last one in a part have to be 0 or the pattern of freed words.

Prove a change with `tests/gate.sh collections`. There, nearly each safe point frees all that it can (`NIXEVAL_COLLECT_STRESS`), freed words are
`0xC0C0C0C0`, and each result goes back to an older heap.
