# --strict | the names of `scopedImport` stay in the code while other threads and a collection work
# often
let
  inherit (builtins) foldl' genList length scopedImport;
  work = i: foldl' (a: b: a + b) i (genList (x: x) 50);
  one = i: let r = work i; in scopedImport {
    val = [ "x${toString r}" "yy${toString (r + 1)}" ];
    fun = x: [ x r (r + x) ];
    nested = { a = { b = "text ${toString r} with some words that are long"; }; };
  } ./files/scoped.nix;
  functions = genList one 60;
  garbage = genList (i: length (genList work (20 + i))) 60;
in [ (map (f: f 1) functions) garbage (map (f: f 2) functions) ]
