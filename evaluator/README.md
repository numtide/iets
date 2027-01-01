# An evaluator for the Nix language

It gives the values, the errors and the `.drv` paths of Nix 2.36.0, in less time and with less memory. If this program and Nix
disagree, Nix is right.

It is a library with a C interface, `crates/embed/eval_core.h`. A Nix 2.36.0 with this library inside stays an ordinary Nix: see
`docs/nix.md`. `nix build ..#nix` builds it from the Nix of Nixpkgs and our changes in `nix/`: see `docs/package.md`. The program `nixeval` is for
the tests.

## Build

It works on `x86_64-linux`, `aarch64-linux` and `aarch64-darwin`. `docs/testing.md` says which tests ran on which computer. On other systems, a
Nix with this library uses its own evaluator.

Only rustc and the crate `libc`. An x86-64 processor needs AVX2, BMI2 and FMA (x86-64-v3); `.cargo/config.toml` sets this. An ARM
processor needs nothing beyond ARMv8.0. On macOS, the build needs a C++ compiler with the library of Nix: see `docs/macos.md`.

    nix develop .. -c cargo build --release        target/release/{nixeval,libnixcore.a}
    target/release/nixeval --eval --strict -E '1 + 1'
    target/release/nixeval eval path:FLAKE#NAME

`nix develop` has the rustc of the product. Another one gives other numbers in `tests/gate.sh instructions`.

A release has overflow checks, because a wrong number must not become a wrong address. The profile `quick` needs 10 s of processor time
after a change, and its program needs about 23 % more instructions.

## Test

    export NIXEVAL_DATA=FOLDER    nixpkgs, `perf`, results of Nix: see tests/lib.sh
    cargo test                    unit tests, with the verifier of the code
    tests/quick.sh                all quick suites against Nix, about one minute
    tests/gate.sh                 all that has to be right before a merge

## Documents

| File | Content |
|---|---|
| `ARCHITECTURE.md` | the way of a file from its text to its value, the modules, how to add something |
| `docs/heap.md` | words, objects, sets, addresses, the collector, the rules for `unsafe` |
| `docs/threads.md` | why several threads give the result of one, and the rules for each line of code |
| `docs/package.md` | the packages `nix`, `nix-eval-jobs` and `libiets`: how to try, use and change them |
| `docs/nix.md` | the evaluator inside of Nix |
| `docs/macos.md` | what is different on macOS |
| `docs/testing.md` | the suites, the known differences, the open points |
| `docs/decisions.md` | what was decided and why, what was tried without a gain, numbers of the past |

The header of a module is the truth for this module. These documents only have what goes over more than one module.

The license is LGPL-2.1-or-later, as that of Nix. So it is the license of our changes to Nix in `nix/`, too. Two files have parts under the MIT
license: see `LICENSE.MIT`. Our changes to nix-eval-jobs in `nix-eval-jobs/` are under GPL-3.0, as that program: see
`nix-eval-jobs/LICENSE.GPL`.
