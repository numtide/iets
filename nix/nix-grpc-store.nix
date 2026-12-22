# nix-grpc-daemon, the gRPC build server that tests/e2e_grpc.rs runs
# against: the daemon only, built with the project's own package files
# against the Nix that runs the test's daemons. Its flake inputs (niks3, a
# Nix master pin) serve its farm mode and its own tests, which the test does
# not use.
{ pkgs, nix }:
let
  # fetched at evaluation, not by a derivation: the package files are
  # imported from it, and a check may not import from a derivation.
  # Mic92/nix-grpc-store#562: a builder takes floating content-addressed
  # derivations and offers `ca-derivations` and `builder-rpc-v0`.
  src = builtins.fetchTarball {
    url = "https://github.com/Mic92/nix-grpc-store/archive/bf43cd8670d4b19e009b2c2ad3f001873aa9850c.tar.gz";
    sha256 = "sha256-/rCTNsyd3V1kQj48Hmc2nFS11gDa/8E0NhCKnmeUoAA=";
  };
  jwt-cpp = pkgs.callPackage "${src}/nix/packages/jwt-cpp.nix" { };
  server = pkgs.callPackage "${src}/nix/packages/nix-grpc-store.nix" {
    inherit jwt-cpp;
    # A builder offers `builder-rpc-v0` only when it links Nix 2.36 or later.
    inherit (nix.libs) nix-store nix-util;
    stdenv = pkgs.clangStdenv;
  };
in
server.overrideAttrs {
  pname = "nix-grpc-daemon";
  ninjaFlags = [ "nix-grpc-daemon" ];
  doCheck = false;
  separateDebugInfo = false;
  installPhase = ''
    runHook preInstall
    install -Dm755 nix-grpc-daemon $out/bin/nix-grpc-daemon
    runHook postInstall
  '';
}
