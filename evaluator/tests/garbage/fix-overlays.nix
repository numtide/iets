# 120 overlays on 1,000 packages
# memory 47
let
  lib = import <nixpkgs/lib>;
  base = final: lib.genAttrs (map (i: "p${toString i}") (lib.range 1 1000)) (name: { inherit name; deps = [ ]; level = 0; });
  overlay = i: final: prev: {
    "p${toString i}" = prev."p${toString i}" // { deps = [ final."p${toString (i + 1)}" ]; level = i; };
    "new${toString i}" = final."p${toString (i + 2)}";
    all = (prev.all or [ ]) ++ [ i ];
  };
  final = lib.fix (lib.extends (lib.composeManyExtensions (map overlay (lib.range 1 120))) base);
  sizes = map (i: (lib.fix (lib.extends (lib.composeManyExtensions (map overlay (lib.range 1 i))) base)).p1.level) (lib.range 1 120);
in
[ (lib.length (lib.attrNames final)) (lib.length final.all) final.p1.level (lib.head final.p100.deps).level (lib.foldl' lib.add 0 sizes) ]
