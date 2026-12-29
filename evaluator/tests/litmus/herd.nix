# The simulator of the memory model of ARM. Nixpkgs does not have it.
let
  pkgs = import (import ../platform/tools.nix { }).nixpkgs { };
in
pkgs.stdenv.mkDerivation {
  name = "herdtools7-7.58";
  src = fetchTarball {
    url = "https://github.com/herd/herdtools7/archive/refs/tags/7.58.tar.gz";
    sha256 = "sha256-0+tyzuEPji/mCsN6ez4C+iJz5IroV3zAjVsbgG6lPJo=";
  };
  nativeBuildInputs = [ pkgs.which ] ++ (with pkgs.ocamlPackages; [ ocaml dune_3 menhir findlib ]);
  buildInputs = with pkgs.ocamlPackages; [ zarith menhirLib ];
  buildPhase = "patchShebangs . ; make build D=dune PREFIX=$out";
  installPhase = "make install D=dune PREFIX=$out";
}
