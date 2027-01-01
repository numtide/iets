# Nix with this evaluator

The flake of this repository has three packages with this evaluator, for `x86_64-linux`, `aarch64-linux` and `aarch64-darwin`:

- `nix` is the complete Nix 2.36.0, as Nixpkgs builds it, with all outputs, libraries and tests. All commands and settings are those of Nix. It works
  with the store and the daemon that you have, so you can go back to another Nix at any time. `evaluator/docs/nix.md` says what the evaluator does
  in it, and `evaluator/docs/testing.md` has the known differences.
- `nix-eval-jobs` is nix-eval-jobs 2.36.0 with the libraries of `nix` and some changes. A CI uses it to evaluate many jobs with several processes.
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

## Use nix-eval-jobs

    nix build .#nix-eval-jobs
    result/bin/nix-eval-jobs --workers 4 --flake FLAKE#hydraJobs

All options are those of nix-eval-jobs 2.36.0. Each job has the same line, except `stats`. `_NIX_EVAL_CORE_LOG` and `NIX_EVAL_CORE=off` work as in
`nix`. The build runs all unit tests and functional tests of nix-eval-jobs, and one more test that fails if the evaluator did no work.

Time of 3 runs and the median of the memory of all processes, on a busy computer with 32 threads, with 4 workers, 2027-01-01:

| Jobs | nix-eval-jobs 2.36.0 | `iets eval-jobs` 0.5.1 | this package |
|---|---|---|---|
| `pkgs/top-level/release.nix`, x86_64-linux, without .drv files: 83,865 jobs | 101 to 154 s, 11.4 GiB | 39 to 41 s, 10.9 GiB | 20 to 34 s, 10.2 GiB |
| `nixos/release-small.nix`: 112 jobs | 182 to 252 s, 11.8 GiB | 34 to 48 s, 12.6 GiB | 19 to 38 s, 5.9 GiB |
| a flake with 7 NixOS systems and 6 other jobs (memory not measured) | 22 to 34 s | 5 to 7 s | 13 to 16 s |

The programs of Nixpkgs that use nix-eval-jobs are `hydra`, `nix-fast-build`, `nixpkgs-review`, `colmena` and `npb`. In the configuration of NixOS
above, this overlay gives all of them this package:

    nixpkgs.overlays = [
      (final: prev: {
        inherit (inputs.iets.packages.${final.stdenv.hostPlatform.system}) nix-eval-jobs;
      })
    ];

For Hydra, `hydra.override { nix-eval-jobs = ...; }` is not enough: it changes only the version that Hydra shows, and Hydra still starts the
nix-eval-jobs of Nixpkgs. The test `nixosTests.hydra` of Nixpkgs is good with the overlay. The Nix and the daemon of the computer can stay as they are.

`evaluator/nix-eval-jobs/patches` has our changes. They and the package are under the license of nix-eval-jobs, GPL-3.0 (`LICENSE.GPL`).

| Patch | Effect | Needs our changes to Nix |
|---|---|---|
| `01-early-end` | a worker that ends before its signal does not stop the evaluation | no |
| `02-lines` | the process that prints the lines does not parse them: it needs less time and memory | no |
| `03-json-text` | `meta` and the result of `--apply` stay text | no |
| `04-neighbours` | each worker evaluates jobs that are neighbours, because they share dependencies | no |
| `05-next-job` | a busy worker already has its next job | no |
| `06-meta` | one question for all of `meta` | yes |

Differences and limits:

- **The order of the lines.** With several workers, it is not that of the original. There, it also changes from run to run. With
  `--check-cache-status`, both programs change it with one worker, too.
- **The trace of an error.** With several workers, the lines before the message can be different, because they depend on what the worker evaluated
  before. In the original, they also change from run to run. The same is true for the job that has a warning in its line.
- `stats.allocBytes` is nearly 0, because it does not know the memory of this evaluator.
- Each worker has one thread of this evaluator, so few large jobs gain less than in `iets`, which uses all processors for them.
- **A large job can wait for another one.** A busy worker already has its next job (`05-next-job`), and no other worker takes this job back. With 4
  workers, two neighbours that each wait 10 s for a build need 20 s, and 10 s in the original. The evaluation ends later by at most the time of one
  job. With as many workers as jobs, this does not occur.
- **`--check-cache-status` can be slower than in the original**, up to 3 times: nix-eval-jobs looks at all waiting jobs in each round, and with this
  evaluator more jobs wait. `--shallow-cache-status` is faster than in the original, but its lines do not say what must be built.
- **A dynamic derivation** (`builtins.outputOf`) with `--no-instantiate`: if its .drv file is already in the store, the worker crashes, and
  nix-eval-jobs ends with status 1. Use `NIX_EVAL_CORE=off`, or leave `--no-instantiate` out.

## Change nix-eval-jobs

Each patch is one commit in a clone of nix-eval-jobs. ROOT is the absolute path of this repository:

    git clone --branch v2.36.0 https://github.com/NixOS/nix-eval-jobs.git TREE
    cd TREE
    for patch in ROOT/evaluator/nix-eval-jobs/patches/*.patch; do git apply --index $patch && git commit -qm $patch; done

The message of each commit is the path of its patch. Change the commits, for example with `git commit --fixup COMMIT` and
`git rebase -i --autosquash v2.36.0`. Then write the patches again:

    for commit in $(git rev-list v2.36.0..); do
      patch=$(git log -1 --format=%s $commit)
      { sed '/^diff --git /,$d' $patch; git diff-tree -p --full-index $commit^ $commit; } >new && mv new $patch
    done

- Each patch starts with a text that says what it changes and why. Change this text in the patch itself.
- For a new patch, first write a file with this text and an empty line at the end. Then make the commit with its path. At the end, `git add` the file
  in this repository: a flake does not see a new file before this.
- For a new version, `git rebase --onto vNEW v2.36.0`, and write the patches again with `vNEW..`. Write NEW into `evaluator/nix-eval-jobs/version`.
  Then `nix build .#nix-eval-jobs` stops, and says the new `hash` for `nix/nix-eval-jobs-with-libiets.nix`.
- NEW must be a version for the Nix in `evaluator/nix/version`.

## Use the libraries

`nix.components` has the libraries of this Nix, for programs that use them. Such a program must be a version for Nix 2.36.
`nix/nix-eval-jobs-with-libiets.nix` is an example.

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

- The form for older processors, as a package. `evaluator/tests/gate.sh old-processor` tests the library.
- A computer that started with this Nix as its `nix.package`, home-manager and nix-darwin.
- `nix-eval-jobs` with large job sets, and with Hydra, on `aarch64-linux` and `aarch64-darwin`. There, only the tests of the build ran.
