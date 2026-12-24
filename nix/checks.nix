{
  lib,
  pkgs,
  stdenv,
  runCommand,
  git,
  jq,
  nix,
  openssh,
  util-linux,
  nix-eval-jobs,
  path,
  ast-grep,
  buf,
  craneLib,
  commonArgs,
  sources,
  ietsRiscv64,
  ietsWasi,
  nodejs,
  fuzz,
  benchmarks,
}:
let
  # the dev profile, as `cargo test` in the dev shell: the release profile is
  # LTO, minutes for no extra coverage
  dev = commonArgs // {
    src = sources.test;
    CARGO_PROFILE = "dev";
  };
  withDev = dev // {
    cargoArtifacts = craneLib.buildDepsOnly (dev // { cargoCheckExtraArgs = "--workspace --all-targets"; });
    doInstallCargoArtifacts = false;
  };
  # A CLI edit can reuse the libraries and their test binaries. Match the
  # testkit feature that the root package enables through its dev-dependencies.
  testCrates = craneLib.mkCargoDerivation (dev // {
    src = sources.testCrates;
    pnameSuffix = "-test-crates";
    inherit (withDev) cargoArtifacts;
    buildPhaseCargoCommand = "cargo test --locked --workspace --exclude iets --features iets-core/testkit --no-run";
    installPhaseCommand = ''
      mkdir -p "$out"
      pwd -P > "$out/source-root"
    '';
  });
in
{
  bench-smoke = benchmarks.smoke;
  test = craneLib.cargoNextest (
    withDev
    // {
      # nix runs the private daemon of tests/e2e
      # ssh-keygen checks the signed commits of the fetchGit tests
      nativeCheckInputs = [
        git
        nix
        openssh
      ]
      ++ lib.optional stdenv.hostPlatform.isLinux util-linux;
      # no e2e test may skip for want of nix-daemon
      IETS_TEST_E2E = "1";
      cargoNextestExtraArgs = "--workspace --no-fail-fast";
      # cargo would create /homeless-shelter, and then that daemon refuses to
      # build without a sandbox
      postUnpack = "export HOME=$(mktemp -d)";
      IETS_TEST_NIXPKGS = "${path}";
      IETS_TEST_NIX_EVAL_JOBS = lib.getExe nix-eval-jobs;
    }
    // lib.optionalAttrs stdenv.hostPlatform.isLinux {
      IETS_TEST_NIX_GRPC_DAEMON = "${import ./nix-grpc-store.nix { inherit pkgs nix; }}/bin/nix-grpc-daemon";
      # Tests embed absolute fixture paths. Linux sandboxes normally share
      # /build/source, while Darwin uses a fresh directory for every build.
      # Choose the artifacts before Crane restores them in postPatch.
      cargoArtifacts = testCrates;
      prePatch = ''
        if [[ $(<"$cargoArtifacts/source-root") != "$(pwd -P)" ]]; then
          cargoArtifacts=${withDev.cargoArtifacts}
        fi
      '';
    }
  );
  stats2 = craneLib.cargoNextest (
    withDev
    // {
      cargoNextestExtraArgs = "-p iets-core --features stats2 --lib runtime::value::tests";
    }
  );
  # every nixpkgs drv against nix-eval-jobs (tests/nixpkgs_eval.rs), with
  # optimized code to keep it short. Nix's side depends on nixpkgs alone, so
  # it is a derivation of its own that a change to iets does not rebuild.
  nixpkgs-eval =
    let
      args = commonArgs // {
        src = sources.test;
      };
    in
    craneLib.cargoNextest (
      args
      // {
        cargoArtifacts = craneLib.buildDepsOnly (args // { cargoCheckExtraArgs = "--all-targets"; });
        doInstallCargoArtifacts = false;
        cargoNextestExtraArgs = "--test nixpkgs_eval --run-ignored only";
        IETS_TEST_NIXPKGS = "${path}";
        IETS_TEST_NIX_EVAL_JOBS = lib.getExe nix-eval-jobs;
        # the test reads attr, drvPath and whether there is an error: the rest
        # is hundreds of MB
        IETS_TEST_NIXPKGS_NIX =
          runCommand "nixpkgs-eval-nix"
            {
              nativeBuildInputs = [
                nix-eval-jobs
                jq
              ];
            }
            ''
              export HOME=$(mktemp -d) NIX_CONF_DIR=/nonexistent NIX_USER_CONF_FILES= XDG_CACHE_HOME=$(mktemp -d)
              nix-eval-jobs --store 'dummy://?read-only=false' --impure --no-instantiate --workers 4 \
                --arg nixpkgs ${path} --arg limit null ${../tests/nixpkgs_eval.nix} \
                | jq -c 'if has("error") then {attr, error} else {attr, drvPath} end' > $out
            '';
      }
    );
  # nextest runs no doctests
  doctest = craneLib.cargoDocTest (withDev // { cargoTestExtraArgs = "--workspace"; });
  doc = craneLib.cargoDoc (withDev // { RUSTDOCFLAGS = "-D warnings"; cargoDocExtraArgs = "--workspace --no-deps"; });
  clippy = craneLib.cargoClippy (
    withDev // { cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings"; }
  );
  # the library facade: every example links the library only (docs/reference/library.md)
  examples = craneLib.mkCargoDerivation (
    withDev
    // {
      pnameSuffix = "-examples";
      buildPhaseCargoCommand = "cargoWithProfile build --examples";
      installPhaseCommand = "touch $out";
    }
  );
  fmt = craneLib.cargoFmt (commonArgs // { src = sources.test; });
  # nix/ast-grep, through sgconfig.yml
  ast-grep = runCommand "iets-ast-grep" {
    nativeBuildInputs = [ ast-grep ];
  } "cd ${sources.astGrep} && ast-grep scan && touch $out";
  # crates/core/proto/buf.yaml; nix_remote.proto is vendored verbatim
  buf = runCommand "iets-buf" {
    nativeBuildInputs = [ buf ];
  } ''
    export HOME=$TMPDIR
    cd ${sources.proto}/crates/core/proto
    buf lint
    buf format --diff --exit-code --exclude-path nix_remote.proto
    touch $out
  '';
  # VERSION is what the release effect publishes; cargo cannot read it
  version =
    let
      cargo = (lib.importTOML ../Cargo.toml).workspace.package.version;
    in
    runCommand "iets-version" { } (
      if cargo == commonArgs.version then
        "touch $out"
      else
        ''
          echo "VERSION is ${commonArgs.version} but Cargo.toml is ${cargo}" >&2
          exit 1
        ''
    );
}
# catches a missing per-arch cfg
// lib.optionalAttrs (stdenv.hostPlatform.system == "x86_64-linux") {
  cross-riscv64 = ietsRiscv64;
  # no directories, no environment and the stack of a browser: this size holds
  # as many Nix calls as a web worker of Chromium 156
  cross-wasi = runCommand "iets-wasi" { nativeBuildInputs = [ nodejs ]; } ''
    run() { node --no-warnings --stack-size=500 ${./wasi-run.mjs} ${ietsWasi}/bin/iets.wasm "$@"; }
    # the output is $1, and the exit status is 0 (a trap is 99)
    is() { got="$(run "''${@:2}")" && test "$got" = "$1"; }
    is "iets ${commonArgs.version}" --version
    is 3 eval --expr '1 + 2'
    is '[2,4,6]' eval --json --expr 'builtins.map (x: x * 2) [ 1 2 3 ]'
    # flags that ask for threads or processes do not stop the instance
    is 3 eval --workers 4 --expr '1 + 2'
    jobs="$(run eval-jobs --no-instantiate --expr '{ a = derivation { name = "a"; system = "x"; builder = "/b"; }; }')"
    grep -q '"attr":"a"' <<< "$jobs"
    # recursion ends in an error, and a stack the engine runs out of does not
    deep() {
      rc=0
      run eval --expr "$1" 2> err || rc=$?
      test "$rc" = 1 && grep -q 'stack overflow' err
    }
    deep 'let f = n: 1 + f (n + 1); in f 0'
    deep 'let f = n: { a = (f (n + 1)).a; }; in (f 0).a'
    nest="n: builtins.foldl' (a: x: [ a ]) [ ] (builtins.genList (x: x) n)"
    deep "let nest = $nest; in nest 50000 == nest 50000"
    deep "let nest = $nest; in builtins.deepSeq (nest 50000) 1"
    many() { printf "$1%.0s" $(seq "$2"); }
    deep "$(many '(' 5000)1$(many ')' 5000)"
    # expressions nested in one function body, with few calls between them
    deep "let f = n: $(many '1 + (' 50)f (n + 1)$(many ')' 50); in f 0"
    deep 'let f = n: if { a = [ (f (n + 1)) ]; } == { a = [ 0 ]; } then 1 else 2; in f 0'
    # chains that parse in a loop and are deep trees after that
    deep "1$(many ' + 1' 5000)"
    deep "0$(many ' |> (x: x)' 5000)"
    deep "{ a$(many '.a' 5000) = 1; }"
    deep "$(many '{ }.a or ' 5000)0"
    # a chain is a tree above the operands that come before it
    chains=1; for _ in $(seq 100); do chains="($chains)$(many ' - 1' 190)"; done
    deep "$chains"
    attrs=1; for _ in $(seq 100); do attrs="{ } ? \''${$attrs}$(many '||true' 150)"; done
    deep "$attrs"
    # builtins that recurse stop at their own limits
    fails() {
      rc=0
      run eval --expr "$1" 2> /dev/null || rc=$?
      test "$rc" = 1
    }
    # what needs a thread or a temporary directory ends in an error too
    clean() {
      rc=0
      run "''${@:2}" 2> err || rc=$?
      test "$rc" != 0 && test "$rc" != 99 && grep -q "$1" err
    }
    clean 'has no network' eval --expr 'builtins.fetchClosure { fromStore = "https://cache.invalid"; fromPath = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x"; inputAddressed = true; }'
    clean 'scratch file' prefetch --unpack https://example.invalid/a.tar.gz
    fails "builtins.fromJSON \"$(many '[' 5000)\""
    fails "builtins.match \"$(many '(' 5000)a$(many ')' 5000)\" \"a\""
    fails "builtins.match \"a$(many '*' 5000)\" \"a\""
    # the regex limit is on nesting, not on length, and the deepest pattern
    # below it does not overflow the stack
    is true eval --expr "builtins.match \"$(many 'a**' 5000)\" \"a\" != null"
    is true eval --expr "builtins.match \"$(many '(' 499)a$(many ')*' 499)\" \"a\" != null"
    # the call depth leaves room to parse at the bottom of it
    file="$(many '{ a = ' 249)1$(many '; }' 249)"
    leaf="builtins.seq (import (builtins.toFile \"x.nix\" \"$file\")) 0"
    is 240 eval --expr "let f = n: if n == 0 then $leaf else 1 + f (n - 1); in f 240"
    touch $out
  '';
}
# the differential fuzzers against Nix (nix/fuzz.nix)
// fuzz.checks
