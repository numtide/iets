# Build with rattle and with rustc

One source tree, two compilers. A `.rs` file must compile with both.

    tools/build.sh check CRATE               type check a crate and all below it
    tools/build.sh dev PROGRAM               quick build:                       .build/PROGRAM.dev
    tools/build.sh o3 PROGRAM [-- OPTION..]  all crates as one, at O3:          .build/PROGRAM.o3
    tools/build.sh test CRATE [-- PART..]    run the #[test] functions; PART filters by name
    tools/build.sh std                       compile the standard library; the other modes do it if they must
    nix develop .. -c cargo build            the same sources with rustc; `cargo test` works too

    tools/profile.sh FILE                    a profile of nixeval_cli; see below
    tools/count/count.py                     how often each instruction runs, exactly, on x86-64 and on ARM

A step runs again only if the compiler, its options or its inputs changed. An unverified program is a normal result:
all links are `--unproved`.

## Add a crate

1. Add a line to `crates.list`, after its dependencies: `NAME ROOT [DEPENDENCY].. [+OPTION]..`. Paths start at `rattle/`.
   - `+c=FILE`: C code that the crate calls. `+foreign`: the crate calls only libc.
   - `+feature=X`: `cfg(feature = "X")` holds. `+env=X=VALUE`: the value of `env!("X")`, without spaces.
2. Add its `Cargo.toml` with `rattle = []` in `[features]`. For C code, copy `crates/probe/build.rs`.

Each crate gets `core` and `std`, and the feature `rattle`. Use `cfg(feature = "rattle")` to tell the compilers apart.

## A build with a profile

    tools/profile.sh .build/nixeval.profile
    tools/build.sh o3 nixeval_cli -- --profile $PWD/.build/nixeval.profile

`rattle object --profile` puts hot calls into their callers and keeps hot values in registers. On nixos-server and
nixos-plasma, the program then needs 5.5 % fewer cycles, 2 % fewer instructions and 5 % less time (MEASURED; the cycles of
nixos-server with 5 placements of the code). The step takes 10 s. The programs in `training/` are not those that `tests/bench.sh` measures.

It needs a second compiler, which puts a counter in front of each block: Rattle with `counting.patch` of
[rusty-rattle](https://github.com/pingdotgg/ts-rattle), whose `tools/profile/README.md` explains the method. `COUNTING` is its path, and
`COUNTS` the folder with `counts.py` and `counters.c`. A profile is only a hint: an old one costs speed, never a result. So make
one for a release, and compare two builds only if both have a new profile or none.

## Variables

| Name | Meaning | Default |
|---|---|---|
| `RATTLE` | the compiler | `$RATTLE_HOME/bin/rattle`, else `rattle-stage2` there |
| `RATTLE_SRC` | the source of its library | `$RATTLE_HOME/src/rattle` |
| `RATTLE_HOME` | has `lib/HASH`, the compiled library of each compiler | `~/tmp/rattle` |
| `OUT` | the output. Two builds in one `OUT` wait for each other, so give each agent its own | `rattle/.build` |
| `LIST`, `THREADS`, `CC` | the crate list, compiler threads, C compiler | `crates.list`, 8, musl gcc from nixpkgs |

`$OUT/times.tsv` has a line for each step: mode, step, crate, seconds, user and system CPU seconds, peak KiB.

A program with C code takes more steps: `rattle imports` writes the C names, the C compiler links them and the C files
into `PROGRAM.image`, and `rattle link` adds the Rattle code. Do not `strip` the program: that breaks it.

Exit status 132 is a panic, 133 is a full stack. Tests run one process each; `SECONDS_EACH` is their time limit (60).
