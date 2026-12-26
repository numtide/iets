# --strict | the last set with a dynamic name gives a function its name, so its trace needs the order of Nix
let
  name = "f";
  set = { ${name} = x: x; };
in
builtins.trace set.f (builtins.trace [ set.f ] (map (i: i + 1) (builtins.genList (i: i) 200)))
