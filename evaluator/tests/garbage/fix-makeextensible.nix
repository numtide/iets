# many small packages with an override each: lib.makeOverridable
# memory 170
let
  lib = import <nixpkgs/lib>;
  package = { name, version ? "1", flags ? [ ], doCheck ? true }: { inherit name version; text = "${name}-${version}${toString flags}"; ok = doCheck; };
  one = i: let
      first = lib.makeOverridable package { name = "p${toString i}"; };
      second = first.override { version = "2"; };
      third = second.override (old: { flags = [ "-O2" ] ++ (old.flags or [ ]); });
    in
    builtins.stringLength third.text + (if (third.override { doCheck = false; }).ok then 1 else 0);
in
lib.foldl' (sum: i: sum + one i) 0 (lib.range 1 100000)
