# a writer that keeps its text and a number in a set, as many parsers do
# memory 24
let
  inherit (builtins) deepSeq elemAt foldl' genList hashString;
  words = [ "let" "in" "inherit" "with" "assert" "rec" ];
  step = state: i: let
      next = state // {
        out = state.out + elemAt words state.kind + " ";
        kind = if state.kind == 5 then 0 else state.kind + 1;
        count = state.count + 1;
      };
    in
    deepSeq next next;
  end = foldl' step { out = ""; kind = 0; count = 0; } (genList (i: i) 40000);
in
[ end.count (hashString "sha256" end.out) ]
