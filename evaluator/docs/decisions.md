# Decisions

What was decided, why, and what was tried without a gain. Numbers are from an AMD Ryzen 9 7950X3D. "M" means millions of instructions with one thread.

## Decisions that hold

1. **Checks run beside the evaluation in the program**, and at the import in the library. An error of a check wins over an error of the evaluation,
   because Nix would have stopped at the import. Without `--check all`, a `trace` can come before a syntax error.
2. **A cache may only say "good" for what was checked completely.** It has only the hash of a text, and a damaged cache changes no result.
3. **A wrong value is never an accepted difference** if a cheap repair exists.
4. **A comparison also compares how much was evaluated.** A shortcut must not change a thunk that Nix does not change. A print without
   `--strict` is the same with 1 and with 16 threads.
5. **Work ahead is invisible**: no failure, no hang, no memory of it (`ahead.rs`).
6. **The goal of the collector follows Nix**, and not the number of threads. The price for 16 systems is accepted: +12 % time with 4 threads, for 1 GB
   in place of 2.9 GB. The limits of the suite `garbage` are 1.3 times Nix with one thread and 1.5 times with several, but at least 1 GiB.
7. **The product is Nix itself**, with this evaluator inside. The library has no effects of its own.
8. **`unsafe` is fine for speed.** What counts: a hostile program or file cannot break the memory or the rules of access.
9. **One compiler, rustc.** An earlier build used a second compiler, "Rattle", with source in both languages. Its last commit is 798f5abf.
10. **ARM is on, for macOS and for Linux.** `platform.sh`, the tests of the package and those of Nix ran on an Apple M4 and on a Neoverse N1.
    An emulator shows nothing about the order of memory accesses. So a change of a protocol between threads needs a real ARM processor:
    `platform.sh` and `litmus/run.sh real`. Linux with pages of 16 KiB is good on the N1, and with 64 KiB it has not been tried.
11. **8 threads by default**, on one group of processors with a common L3 cache if there is one. 16 threads were not faster.
    On macOS: one for each fast processor, at most 8.
12. **Compare instructions first**, then memory. The place of the code changes the cycles of a build by 4 to 5 %, so a claim below that needs five places.
13. **The random tools find less than half of the faults** that somebody puts into the threads. So a clean run is no proof, and a second reader looks for races.
14. **Three readers of the grammar**, because each gives another answer. `parse.rs` makes the tree, and it leaves out long values. `quick.rs` reads the whole
    text, and says only "good" or "not sure". `exact.rs` has the tables of Nix. It gives the message of Nix and the order of its names, but it is slow. So the quick
    one is first, and a doubt goes to the exact one. A server needs 3,806 M without a check, 4,389 M with the quick one first (`--check import`), and 9,302 M
    with only the exact one (`--check all`). For hello: 290, 328 and 717 M. The library has the quick one first since 1d5d7493, also with one thread.
    The check of a server went from 1,058 to 606 M when the quick one lost its symbols (2808de09). The danger is a "good" for a wrong text:
    `front.sh agree` and `front.sh fuzz` compare the three.

## Do not try again in this form

| Idea | Result |
|---|---|
| Copies of the process to free memory, for package sets | 20.2 s, and 2.9 s with threads |
| Start each `derivationStrict` or each option early | slower |
| Texts that wait, joins step by step | at most 0.21 MB of 259 for a server |
| Join a chain of `//` into one step for hosts | at most 2.7 MB of 259 |
| Functions as cells without a thunk | -0.8 %, but 17 cases become wrong: Nix prints `<CODE>` |
| Slots that are not filled in small set literals | +2.8 % instructions, no memory |
| Merge the shapes of large `//` at once | an overlay is smaller, and it repairs the loop that grows |
| Flat closures | they prevent that code is made at its first use |
| Compile whole files at once | +1.22 G instructions for a server |
| Remove the checks of indexes | +25 M, the same cycles |
| Remove the tests of the stacks | -0.7 % instructions, at most -0.4 % cycles |
| Split the loop into functions with tail calls or a returned state | 15 to 24 % more instructions |
| Map small files | 7.4 against 3.8 µs for each file |
| Open files relative to a folder | 3.9 against 2.4 µs for each open |
| Free dead frames at once | -4 MB |
| A full collection of a young part | few values live at a border, so a whole one is cheap |
| A heap at `0x4000_0000` | 9 % of the starts fail |
| Give free memory back after each collection | the program gets it again: 16 systems with 4 threads need 3.8 s and not 2.8 s |
| A plan for each `//`, and a shape for each part of a literal with dynamic names | with names that are new in each round of a loop, they needed up to 3 times the memory of Nix |
| A limit for the heap from the memory that is free at the start | other programs had it only then: jobs of `nix-eval-jobs` without a result |
| A short function for tokens of one byte | -0.5 to +0.3 % instructions of the parser, and +27 % of the lexer alone |
| Read a source text without the check of the place | -3 to -6 % instructions of the front end, at most -0.7 % for one system without a cache |

## Slower with several threads, and why

- **Tiny tasks**: 14 to 35 % more time with 2 or more threads than with 1. The loop for several threads claims each thunk with an atomic change, also
  if no helper works. Open; `ways` and `garbage` have such programs (`list-equal`, `set-of-elements`).
- **Lists that grow by `concatMap`**, up to 60 % in the program: no fault of the threads. More areas ask for huge pages, and the system searched long for
  free areas of 2 MiB. Without huge pages, 1 and 8 threads need the same 0.46 s. With a host, the evaluator uses none.

## Numbers of the past

| Build | hello | server | plasma |
|---|---|---|---|
| Rattle, the last one (798f5abf) | 295.3 M | 3,859 M | 5,988 M |
| rustc, the same source | 307.8 M | 4,111 M | 6,290 M |
| rustc after the join of the C files and the speed work (d2b90b96) | 301.2 M | 3,870 M | 5,964 M |

`tests/instructions.txt` has the numbers that the gate uses, and `tests/scaling.csv` the times for each number of threads. The rows `rattle` there are of the
second compiler.

| Milliseconds with 1 / 4 / 8 threads, 31c8cd66 | server | plasma | 16 systems | all of nixpkgs |
|---|---|---|---|---|
| rustc | 486 / 272 / 216 | 747 / 363 / 295 | 4,181 / 2,399 / 2,085 | 14,299 / 5,008 / 3,376 |
| iets c3427aca | 785 / 323 / 292 | 1,147 / 419 / 339 | 9,008 / 2,928 / 1,922 | 23,808 / 9,466 / 7,149 |
| Nix, one thread | 2,020 | 3,060 | 20,110 | 60,230 |

A debug check in a release costs 9.7 % (hello), 20.7 % (server) and 19.0 % (plasma). A build for x86-64-v2 needs 5 to 8 % more instructions than one for v3.
