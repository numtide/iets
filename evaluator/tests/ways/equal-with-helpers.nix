# --json --strict | the pairs of cells that `==` still has to compare, when a collection moves them. A helper has run, so the order is not known
# often
let
  inherit (builtins) deepSeq foldl' genList length seq;
  work = k: foldl' (a: i: a + i) k (genList (i: i - i) 5);
  # So much that the main thread needs a new part of the heap, and looks.
  much = k: foldl' (a: i: a + i) k (genList (i: i - i) 30);
  text = k: "${toString k}-${toString (k + 1)}-0123456789-0123456789-0123456789";
  # Makes garbage that nothing can free before the comparison has begun.
  garbage = k: length ([ k ] ++ [ k (k + 1) ] ++ [ (text k) (text (k + 2)) ]);
  # The cells of both sides lie in another order.
  one =
    k:
    let
      e = work (k + 4);
      d = [ (work (k + 3)) (text k) ];
      c = work (k + 2);
      b = text (k + 1);
      a = work k;
    in
    if garbage k != 5 then
      null
    else
      { inherit a b c d e; f = { g = a; h = b; i = c; }; }
      == { a = much k; b = text (k + 1); c = much (k + 2); d = [ (much (k + 3)) (text k) ]; e = work (k + 4 + k / 7 - k / 8); f = { g = work k; h = text (k + 1); i = work (k + 2); }; };
  tasks = genList (i: map work (genList (j: i + j) 20)) 30;
  # No native code waits here. What it has would not move.
  go = i: found: if i == 800 then found else if one i then go (i + 1) (found ++ [ 1 ]) else go (i + 1) (found ++ [ 0 ]);
in
seq (deepSeq tasks 1) (go 0 [ ])
