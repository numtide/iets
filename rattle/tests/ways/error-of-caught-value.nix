# --json --strict --show-trace | an error that was caught before is thrown again with the trace of its first evaluation
# fails
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 300);
  package = i: rec {
    name = "p-${version}";
    version = if work i == 0 then "1" else throw "broken ${toString i}";
    path = "${name}/out";
  };
  packages = builtins.genList package 40;
  caught = map (p: (builtins.tryEval p.path).success) packages;
in
caught ++ map work (builtins.genList (i: i) 60) ++ [ (builtins.elemAt packages 7).name ]
