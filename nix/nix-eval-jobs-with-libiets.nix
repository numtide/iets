# nix-eval-jobs with libiets as its evaluator (evaluator/docs/package.md): the
# package of nixpkgs, with the changes of evaluator/nix-eval-jobs.
{
  lib,
  fetchFromGitHub,
  nix-eval-jobs,
  gtest,
  python3,
  gitMinimal,
  nixWithLibiets,
}:
let
  inherit (nixWithLibiets) components;
  version = lib.fileContents ../evaluator/nix-eval-jobs/version;
  patches = ../evaluator/nix-eval-jobs/patches;
in
(nix-eval-jobs.override { nixComponents = components; }).overrideAttrs {
  inherit version;

  src = fetchFromGitHub {
    # without the version in the name, an old hash gives the old source
    name = "nix-eval-jobs-${version}";
    owner = "NixOS";
    repo = "nix-eval-jobs";
    tag = "v${version}";
    hash = "sha256-hagMdrmYvx2TunYM5u53o11/M2CYVV59BIThROt62Lo=";
  };
  patches = map (name: patches + "/${name}") (lib.attrNames (builtins.readDir patches));
  # a text that is only similar is an error
  patchFlags = [
    "-p1"
    "--fuzz=0"
  ];

  doCheck = true;
  checkInputs = [
    gtest
    components.nix-util-test-support
  ];

  doInstallCheck = true;
  # some tests have an HTTP server
  __darwinAllowLocalNetworking = true;
  nativeInstallCheckInputs = [
    python3.pkgs.pytest
    components.nix-cli
    gitMinimal
  ];
  installCheckPhase = ''
    runHook preInstallCheck

    cd ../tests-functional
    export HOME=$TMPDIR NIX_STORE_DIR=$TMPDIR/store NIX_STATE_DIR=$TMPDIR/state
    export NIX_DATA_DIR=$TMPDIR/data NIX_LOG_DIR=$TMPDIR/log NIX_CONF_DIR=$TMPDIR/conf
    NIX_EVAL_JOBS_BIN=$out/bin/nix-eval-jobs pytest --verbose

    # a nix-eval-jobs that never uses libiets passes all other tests
    _NIX_EVAL_CORE_LOG=$TMPDIR/who $out/bin/nix-eval-jobs assets/ci.nix
    cat $TMPDIR/who
    grep -qx on $TMPDIR/who

    runHook postInstallCheck
  '';
}
