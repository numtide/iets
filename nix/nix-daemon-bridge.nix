# Standalone ConnectRPC StoreService and BuildService bridge for nix-daemon.
{
  lib,
  craneLib,
  commonArgs,
  sources,
}:
let
  args = commonArgs // {
    pname = "iets-nix-daemon-bridge";
    src = sources.crates;
    cargoExtraArgs = "--locked -p iets-nix-daemon-bridge";
  };
in
craneLib.buildPackage (
  args
  // {
    cargoArtifacts = craneLib.buildDepsOnly args;
    meta.license = lib.licenses.lgpl21Plus;
    meta.mainProgram = "iets-nix-daemon-bridge";
    # checks.test runs the workspace suite.
    doCheck = false;
  }
)
