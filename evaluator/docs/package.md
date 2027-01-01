# Nix with this evaluator

The flake of this repository has two packages with this evaluator, for `x86_64-linux`, `aarch64-linux` and `aarch64-darwin`:

- `nix` is the complete Nix 2.36.0, as Nixpkgs builds it, with all outputs, libraries and tests. All commands and settings are those of Nix. It works
  with the store and the daemon that you have, so you can go back to another Nix at any time. `evaluator/docs/nix.md` says what the evaluator does
  in it, and `evaluator/docs/testing.md` has the known differences.
- `libiets` is the evaluator as a library: `lib/libnixcore.a` and `include/eval_core.h`. `nix` uses exactly this package. **The library has no stable
  interface yet**: each version can change the header. The program `iets` does not use it yet, and has an evaluator of its own.

All commands and paths here start in the root of the repository.

## Try it

    nix build .#nix
    result/bin/nix --version
    result/bin/nix build 'FLAKE#nixosConfigurations.HOST.config.system.build.toplevel'

The build needs about 10 minutes with 16 processors, because it runs the tests of Nix and of the evaluator. One more test fails if the evaluator did no
work. Do not use `nixos-rebuild` for a test: it puts another Nix before all others in `PATH`.

`_NIX_EVAL_CORE_LOG` names a file that says who evaluated:

    echo '1 + 1' >two.nix
    _NIX_EVAL_CORE_LOG=$PWD/log result/bin/nix-instantiate --eval -E 'import ./two.nix'
    cat log

| Line | Meaning |
|---|---|
| `on` | this evaluator evaluated files |
| `off: REASON` | the evaluator of Nix did all |
| `again without the core: REASON` | this evaluator stopped, and the program started again with that of Nix |
| no log | there was nothing for this evaluator, see below |

Other lines have details. Nix itself evaluates the texts of the command line, and FILE in `nix-instantiate FILE`, `nix-build FILE` and
`nix-shell FILE`. This evaluator gets the files that they import. So use `-E 'import FILE'` for a test.

`NIX_EVAL_CORE=off` turns it off for a command. Do this first if a result looks wrong, and compare. `nixVersions.nix_2_36` of Nixpkgs is a Nix 2.36
without this evaluator.

The folder `~/.cache/nix/eval-core` has the compiled code of your Nix files, at most 256 MiB. You can delete it at any time.

## Use it in NixOS

With this repository as the input `iets` of your flake:

    { pkgs, inputs, ... }:
    {
      nix.package = inputs.iets.packages.${pkgs.stdenv.hostPlatform.system}.nix;
    }

- The option of home-manager and of nix-darwin has the same name.
- `iets.classic.enable` of the module in this repository also sets `nix.package`, so use only one of them.
- If `iets` follows your Nixpkgs, that one must have `nixVersions.nixComponents_2_36`. Nix stays the version of this repository.

On x86-64, the evaluator needs AVX2, BMI2 and FMA. On an older processor, the evaluator of Nix does all. This gives a slower form for such a
processor:

    nix.override { libiets = libiets.override { processor = "x86-64-v2"; }; }

## Use the libraries

`nix.components` has the libraries of this Nix, for programs that use them. Such a program must be a version for Nix 2.36. nix-eval-jobs 2.36.0
is one. Nixpkgs has nix-eval-jobs 2.35.4, which does not compile with Nix 2.36.0, also without our changes.

    (pkgs.nix-eval-jobs.override { nixComponents = nix.components; }).overrideAttrs { version = "2.36.0"; src = SOURCE; }

A program can also use `libiets` without Nix. On Linux:

    nix build .#libiets
    cc -Iresult/include main.c result/lib/libnixcore.a -lm

## Change the Nix side

`evaluator/nix` has our changes to Nix, and no copy of Nix:

| Place | Content |
|---|---|
| `version` | the version of Nix |
| `files/` | the files that Nix does not have, in the folders of Nix |
| `patches/` | the changes to files of Nix, one patch for each subject. Each file is in only one patch, so their order has no effect |
| `tree.sh` | makes a Git tree of Nix from them, and writes them again from such a tree |

`evaluator/crates/embed/eval_core.h` belongs to both sides. The package copies it into the source of Nix.

    evaluator/nix/tree.sh make TREE       a clone of Nix. `git diff` in it shows all our changes
    evaluator/nix/tree.sh save TREE       after your change, committed or not
    git add evaluator/nix                 a flake does not see a new file before this
    nix build .#nix

- If you change a file of Nix that is in no patch, `save` stops and says how to put it into one.
- Each patch starts with a text that says what it changes and why. Change this text in the patch itself.
- Make all other changes in TREE. `save` stops if it would delete a change that is only in `files/` or `patches/`.
- If Git has a conflict in a patch, repair it as in any other file. The numbers in the lines `@@` can be wrong after that. Then `make` a new
  tree and `save` it: this writes them again.

To see only if libexpr compiles, build it in TREE. ROOT is the root of this repository, and LIBIETS is the output of `nix build .#libiets`:

    cd TREE/src/libexpr
    nix develop ROOT#nix.components.nix-expr
    meson setup build -Devaluator-core=LIBIETS/lib/libnixcore.a
    ninja -C build

`nix build .#nix.components.nix-cli` builds the program without the tests. `evaluator/tests/gate.sh` has more tests for this side, in its parts
`access` and `package`.

After a change in `evaluator/crates`, the package builds `libiets`, the library `nix-expr` and what uses it. After a change in `evaluator/nix`, it
builds all of Nix.

## Go to a new version of Nix

NEW is the version. For a 2.37, the Nixpkgs of `flake.lock` must have `nixVersions.nixComponents_2_37`.

    evaluator/nix/tree.sh make TREE
    cd TREE
    git commit -am 'our changes'
    git fetch --depth 1 origin tag NEW
    git rebase --onto NEW 2.36.0          repair the conflicts here
    cd -
    echo NEW >evaluator/nix/version
    evaluator/nix/tree.sh save TREE
    nix build .#nix                       stops, and says the new `hash` for nix/nix-with-libiets.nix

The evaluator must also give the results of the new version. So change `referenceNix` in `flake.nix`, and run `evaluator/tests/gate.sh` with results
of the new version.

## Not tested

- Only `x86_64-linux` has built these two flake packages. `evaluator/docs/testing.md` says what ran on the other systems.
- The form for older processors, as a package. `evaluator/tests/gate.sh old-processor` tests the library.
- A computer that started with this Nix as its `nix.package`, home-manager and nix-darwin.
