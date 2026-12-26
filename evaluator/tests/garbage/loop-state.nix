# a loop with a set as its state
# memory 197
let
  inherit (builtins) foldl' genList;
  step = { position, line, column, depth }: i: {
    position = position + 1;
    line = if i / 80 * 80 == i then line + 1 else line;
    column = if i / 80 * 80 == i then 0 else column + 1;
    depth = if i / 7 * 7 == i then depth + 1 else depth;
  };
  end = foldl' (state: i: let next = step state i; in builtins.deepSeq next next) { position = 0; line = 1; column = 0; depth = 0; } (genList (i: i) 1000000);
in
end
