# 20,000 derivations with long scripts and lists of inputs
# memory 206
let
  inherit (builtins) concatStringsSep elemAt foldl' genList hashString stringLength;
  script = i: concatStringsSep "\n" (genList (k: "echo step ${toString k} of ${toString i} >> $out/log-${toString k}") 30);
  packages = genList (i: derivation {
    name = "package-${toString i}";
    system = "x86_64-linux";
    builder = "/bin/sh";
    args = [ "-c" (script i) ];
    inputs = genList (k: if k < i then elemAt packages (i - k - 1) else "") 5;
    buildPhase = script (i + 1);
  }) 20000;
in
foldl' (hash: package: hashString "sha256" (hash + package.drvPath)) "" packages
