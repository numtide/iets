# toJSON of a large value again and again
# memory 165
let
  inherit (builtins) foldl' genList hashString toJSON;
  item = i: { id = i; name = "item number ${toString i}"; tags = [ "a" "b" (toString i) ]; size = i * 1.25; sub = { on = true; none = null; }; };
  data = genList item 15000;
in
foldl' (hash: i: hashString "sha256" (hash + toJSON { inherit data i; })) "" (genList (i: i) 40)
