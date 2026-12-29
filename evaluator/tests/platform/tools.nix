# The compiler, the tools and the Nix for ../platform.sh, for the system of this computer, from the Nixpkgs of the recorded results
{
  nixpkgs ? fetchTarball {
    url = "https://github.com/NixOS/nixpkgs/archive/f13cc2263db2091fb4650f8029eb334455cbde33.tar.gz";
    sha256 = "sha256-MUOpxIfAgUwK21CCfOOVW5fUuVQZp0NF0aIqd5iCPYA=";
  },
}:
let
  pkgs = import nixpkgs { };
in
{
  nixpkgs = toString nixpkgs;
  nix = pkgs.nixVersions.nix_2_36;
  source = pkgs.nixVersions.nix_2_36.src;
  bash = pkgs.bash;
  shell = pkgs.mkShell {
    packages = with pkgs; [
      cargo
      rustc
      bash
      coreutils
      diffutils
      findutils
      gawk
      git
      gnugrep
      gnused
      jq
      python3
      time
    ];
  };
}
