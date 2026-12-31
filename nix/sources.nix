# One source per consumer, so an edit rebuilds only what reads it. The binary
# embeds docs/reference (src/cli/docs.rs) and no other page.
{ lib }:
let
  fs = lib.fileset;
  root = ../.;
  sourceOf =
    files:
    fs.toSource {
      inherit root;
      fileset = fs.unions files;
    };
  crates = [
    ../Cargo.toml
    ../Cargo.lock
    ../crates
  ];
  bin = crates ++ [
    ../src
    ../docs/reference
  ];
in
{
  crates = sourceOf crates;
  bin = sourceOf bin;
  # rstest expands the syntax and e2e test cases at compile time.
  testCrates = sourceOf (crates ++ [ ../tests/lang ]);
  test = sourceOf (
    bin
    ++ [
      ../tests
      ../examples
      ../.config/nextest.toml
      ../hegel.toml
    ]
  );
  ab = sourceOf [
    ../bench/Cargo.toml
    ../bench/Cargo.lock
    ../bench/ab.rs
  ];
  bench = sourceOf [
    ../bench/Cargo.toml
    ../bench/Cargo.lock
    ../bench/eval.rs
  ];
  fuzz = sourceOf (
    bin
    ++ [
      ../fuzz/Cargo.toml
      ../fuzz/Cargo.lock
      ../fuzz/divergences.toml
      ../fuzz/src
      ../fuzz/fuzz_targets
    ]
  );
  astGrep = sourceOf [
    ../sgconfig.yml
    ./ast-grep
    (fs.fileFilter (f: f.hasExt "rs") root)
  ];
  proto = sourceOf [ ../crates/core/proto ];
}
