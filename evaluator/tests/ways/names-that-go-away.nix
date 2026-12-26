# --json --strict | sets with names of their own that die, and sets with the same names later: names, order, positions, defaults
# often
let
  inherit (builtins) attrNames attrValues foldl' genList mapAttrs;
  set = i: { "k${toString i}" = i; b = i; } // { "a${toString i}" = i; c = i; };
  line = n: s: let p = builtins.unsafeGetAttrPos n s; in if p == null then null else p.line * 100 + p.column;
  pick = { b, c ? 7, ... }@args: [ b c (attrNames args) ];
  one = i: let s = set i; in [ (attrNames s) (attrValues s) (pick s) (attrNames (removeAttrs s [ "b" "k${toString i}" ])) (line "c" s) (line "k${toString i}" s) ];
  kept = genList (i: set (i * 5)) 8;
  grown = foldl' (a: i: { s = a.s // { "g${toString i}" = i; }; n = a.n + builtins.length (attrValues a.s); }) { s = { }; n = 0; } (genList (i: i) 40);
in
{
  one = genList one 40;
  kept = map (s: [ (attrValues s) (line "b" s) (mapAttrs (n: v: n) s) ]) kept;
  again = genList (i: one (i / 7)) 40;
  grown = [ grown.n (attrNames grown.s) (line "g3" grown.s) ];
  equal = genList (i: set i == set (i / 2 * 2)) 10;
}
