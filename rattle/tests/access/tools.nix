# The programs of the small machine
{ nixpkgs }:
let
  pkgs = import nixpkgs { };
in
pkgs.buildEnv {
  name = "access-tools";
  paths = with pkgs; [ bashInteractive bubblewrap coreutils findutils gitMinimal gnugrep gnused gnutar gzip python3 ];
}
