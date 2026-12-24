# fromJSON of a large text again and again
# memory 137
let
  inherit (builtins) elemAt foldl' fromJSON genList stringLength toJSON;
  item = i: { id = i; name = "item number ${toString i}"; tags = [ "a" "b" (toString i) ]; size = i * 1.25; sub = { on = true; none = null; }; };
  text = toJSON (genList item 15000);
  one = sum: i: let data = fromJSON text; in sum + (elemAt data (i * 300)).id + stringLength (elemAt data i).name;
in
foldl' one 0 (genList (i: i) 40)
