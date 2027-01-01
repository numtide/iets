# The evaluator of evaluator/ as a static library behind `eval_core.h` (evaluator/docs/package.md).
{
  lib,
  stdenv,
  rustPlatform,
  gitMinimal,
  sources,
  # only for x86-64, in place of the one in evaluator/.cargo/config.toml:
  # "x86-64-v2" is for processors without AVX2
  processor ? null,
}:
rustPlatform.buildRustPackage {
  pname = "libiets";
  version = (lib.importTOML ../evaluator/Cargo.toml).workspace.package.version;
  src = sources.core;
  cargoLock.lockFile = ../evaluator/Cargo.lock;

  # Cargo ignores the flags in evaluator/.cargo/config.toml here, because the
  # hooks of nixpkgs set `target.*.rustflags`
  env = lib.optionalAttrs stdenv.hostPlatform.isx86_64 {
    RUSTFLAGS = toString (
      (lib.importTOML ../evaluator/.cargo/config.toml).target."cfg(target_arch = \"x86_64\")".rustflags
      ++ lib.optional (processor != null) "-Ctarget-cpu=${processor}"
    );
  };
  auditable = false;

  cargoBuildFlags = [ "--package=embed" ];
  cargoTestFlags = [
    "--package=nixeval"
    "--package=native"
  ];
  nativeCheckInputs = [ gitMinimal ];
  # the sandbox has no /sys
  checkFlags = [ "--skip=files::tests::a_short_file_is_an_error" ];

  installPhase = ''
    runHook preInstall
    install -Dm644 -t $out/lib target/*/release/libnixcore.a
    install -Dm644 -t $out/include crates/embed/eval_core.h
    runHook postInstall
  '';

  meta = {
    description = "Evaluator for the Nix language, as a library for Nix";
    license = lib.licenses.lgpl21Plus;
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
      "aarch64-darwin"
    ];
  };
}
