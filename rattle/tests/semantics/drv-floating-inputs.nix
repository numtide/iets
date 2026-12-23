# --strict --extra-experimental-features ca-derivations | paths of derivations whose outputs have no path before the build
let
  base = { system = "s"; builder = "/b"; };
  floating = name: more: derivation (base // { inherit name; __contentAddressed = true; outputHashMode = "recursive"; outputHashAlgo = "sha256"; } // more);
  one = floating "one" { };
  two = floating "two" { inherit one; };
  flat = floating "flat" { outputHashMode = "flat"; outputHashAlgo = "sha1"; };
  many = floating "many" { outputs = [ "out" "dev" ]; args = [ one two ]; };
  plain = derivation (base // { name = "plain"; inherit two many; dev = many.dev; });
  deep = derivation (base // { name = "deep"; inherit plain; });
in
map (drv: [ drv.drvPath (builtins.unsafeDiscardStringContext drv.outPath) ]) [ one two flat many plain deep ]
