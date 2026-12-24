# a script that refers to many store paths
# memory 20
let
  inherit (builtins) attrNames foldl' genList getContext hashString length;
  package = i: derivation { name = "package-${toString i}"; system = "x86_64-linux"; builder = "/bin/sh"; };
  packages = genList package 200;
  round = text: i: foldl' (text: p: text + "PATH=${p}/bin:$PATH\n") text packages;
  script = foldl' round "" (genList (i: i) 40);
in
[ (hashString "sha256" script) (length (attrNames (getContext script))) ]
