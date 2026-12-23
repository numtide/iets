# --json --strict | many items make the same new names and derivations at the same time
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000);
  warm = builtins.deepSeq (builtins.genList work 4000) 1;
  range = n: builtins.genList (i: i) n;
  names = i: map (k: "name-${toString ((k * 37 + i) - (k * 37 + i) / 101 * 101)}") (range 40);
  set = i: builtins.listToAttrs (map (name: { inherit name; value = builtins.stringLength name + i; }) (names i));
  drv = i: derivation { name = "d${toString (i - i / 7 * 7)}"; system = "s"; builder = "/b"; inherit (set 1) name-1; };
  item = i: { keys = builtins.attrNames (set i); values = builtins.attrValues (set (i + 1)); sum = work i; path = (drv i).drvPath; };
in
builtins.seq warm (map item (range 300))
