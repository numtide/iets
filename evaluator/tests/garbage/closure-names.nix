# genericClosure with 300,000 keys that are texts
# memory 129
let
  inherit (builtins) genericClosure length genList;
  mod = a: b: a - a / b * b;
  closure = genericClosure {
    startSet = genList (i: { key = "node-${toString i}"; id = i; }) 10;
    operator = node: map (k: let id = mod (node.id * 3 + k) 300000; in { key = "node-${toString id}"; inherit id; }) [ 1 2 5 ];
  };
in
length closure
