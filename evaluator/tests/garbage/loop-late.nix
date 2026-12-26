# Values of a set that make garbage, after garbage of an earlier value.
let
  slow = k: builtins.foldl' (a: i: if i > a then i else a) k (builtins.genList (i: i) 100);
  first = builtins.foldl' (a: i: a + slow i) 0 (builtins.genList (i: i) 300000);
  work = k: builtins.length (builtins.filter (x: x == "") (builtins.genList (i: "${toString (i + k)}-text") 20000));
  set = builtins.listToAttrs (
    builtins.genList (i: {
      name = "n${toString i}";
      value = if i == 0 then first else work i;
    }) 1000
  );
in
builtins.foldl' builtins.add 0 (builtins.attrValues (builtins.mapAttrs (n: v: v) set))
