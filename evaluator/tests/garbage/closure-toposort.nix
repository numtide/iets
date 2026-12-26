# lib.toposort and a search for dependencies
# memory 25
let
  lib = import <nixpkgs/lib>;
  before = a: b: a * 2 == b || a * 3 == b;
  sorted = lib.toposort before (lib.range 1 1500);
  closure = lib.closePropagation (lib.genList (i: { name = toString i; outPath = toString i; propagatedBuildInputs = [ ]; }) 3000);
in
[ (lib.length sorted.result) (lib.head sorted.result) (lib.length closure) ]
