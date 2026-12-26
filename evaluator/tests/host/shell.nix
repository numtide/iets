# The libraries of Nix 2.36.0 for host.cc
{ nixpkgs }:
let
  pkgs = import nixpkgs { };
in
pkgs.mkShell {
  nativeBuildInputs = [ pkgs.pkg-config ];
  buildInputs = with pkgs.nixVersions.nixComponents_2_36; [ nix-flake nix-expr nix-store nix-main nix-cmd nix-util ];
  hardeningDisable = [ "all" ];
}
