# macOS

The system `aarch64-darwin`. `native/src/macos.rs` has what the system does in another way, and `native/src/macos/` the C++ library.
All numbers are from an Apple M4 with 4 fast and 6 slow processors and 32 GB.

## Memory

- The first 4 GiB of the addresses are closed, so `BASE` is `1 << 44`. Its low 32 bits are 0. A `pc` or an `sp` of 32 bits in a control
  record is the low half of an address, and `whole_address` in `word.rs` puts the high half back. An address needs two instructions,
  `mov` and `orr`.
- `mmap` gets each place only as a hint. `vm::reserve` compares the result, so no area of another part of the program is replaced. In
  2,000 starts, also with all processors busy, no start failed.
- A page has 16 KiB. There are no huge pages. New pages in the place of the old ones are the only way to give memory back and to have zeros.
- `mremap` does not exist: a large area of `malloc` grows by a copy.
- An access to a guard gives SIGBUS, one to a place without memory SIGSEGV. The handler has to return, so it changes the registers.
- A signal does not say whether another process has sent it. `macos::is_sent` compares the address of the last exception with the instruction, and
  asks the system if the thread can use it. If both do not fit, the signal is from outside, and Nix gets it.

## Threads

- The default is one thread for each fast processor, at most 8. All threads wait for the slowest one at a collection. 16 systems need
  1.8 s with 4 threads and 2.2 s with 8.
- There is no way to keep threads on near processors.
- `copy.rs` makes no copies of the process. `fork` is only safe there for a process that runs few functions of the system after it. A long
  JSON text comes from one thread.

## Results that differ from those of Linux

Nix has these differences, too. `tests/platform/aarch64-darwin` has the names of 71 results of the tests that differ.

- Nix uses the C++ library of LLVM there, and its `std::regex` has other rules: an empty alternative is an error, `(a)|b` in a repetition
  forgets old groups, and there is a limit of steps in place of a limit of memory. Nobody has written these rules down, so the evaluator
  calls the same library (`cxx.cc`). It has to be compiled with the headers that Nix has: those of Apple are of another version.
  This needs about 6 % of the time of a NixOS system. A run cannot stop, so a helper leaves long texts to the main thread.
- The order of the names in the result of `fromTOML` is that of `std::unordered_map`. A number that is too small is an error.
- `nan` has no sign.
- A name in a folder can have a suffix because of upper and lower case (`~nix~case~hack~1`). An archive has the name without it. A filter gets
  the kind of the file that has the name without the suffix, as in Nix: that can be another file, or none.
- The file system finds a file also by another form of its name: `A` for `a`, or `é` as one or as two characters. So a source and its copy in
  the store do not have the same names. The evaluator reads the copy there, as Nix, and not the source as on Linux. A helper that needs a copy
  which the store does not have yet leaves this work to the main thread. `tests/package/names.py` tests it.
- In a folder that is closed, the error names the folder.

## Limits

- Nobody ends the process if it has too much memory: the system writes pages to the disk, and that is slow. `ulimit -v` and `ulimit -d` have no
  effect there. So a small program that makes a large list can take more than 10 GB, as it can with Nix alone. The areas for objects and thunks
  have 16 GiB and 8 GiB of addresses. The evaluator looks at the free memory, as on Linux: see "Memory" in `docs/nix.md`.
- The system counts the free pages again only 9 times in a second, and gives the old number between (`host_statistics64`). So the evaluator can see
  0.1 s late that another program needs memory.
- If a disk has no room for a text, the system writes nothing of it. So the output of Nix goes there in parts of 4,096 bytes.
- The number of processors counts all processes. There are no groups with a smaller part.
