# --json --strict | the position of a name in `a // b`, when nothing has the pair of its two literals any more and another pair comes
# often
let
  inherit (builtins) elemAt foldl' genList length;
  sites = [
    (i: { a = i; } // { b = i; })
    (i: { b = i; } // { a = i; })
    (i: { a = i; b = 0; } // { b = i; })
    (i: { a = i; } // { b = 0; a = i; })
    (i: { c = 0; a = i; } // { b = i; })
    (i: { a = i; } // { c = 0; b = i; })
    (i: { a = 0; } // { b = i; } // { a = i; })
    (i: ({ b = 0; } // { a = i; }) // { b = i; })
    (i: { a = i; } // ({ b = 0; } // { b = i; }))
    (i: { "a" = i; } // { "b" = i; })
    (i: { a = i; } // builtins.listToAttrs [ { name = "b"; value = i; } ])
  ];
  count = length sites;
  mod = a: b: a - a / b * b;
  line = n: s: let p = builtins.unsafeGetAttrPos n s; in p.line * 100 + p.column;
  work = k: foldl' (a: i: a + i) k (genList (i: i - i) 25);
  # All of them die at once.
  one = step: i: let s = elemAt sites (mod (i * step) count) (work i); in line "a" s * 10000 + line "b" s;
  # These live for some time.
  kept = step: let all = genList (i: elemAt sites (mod (i * step) count) i) 15; in map (s: [ (work 1) (line "a" s) (line "b" s) ]) all;
  # The positions wait for the question for their line, and nothing has the sets.
  waiting =
    step:
    let
      all = genList (i: builtins.unsafeGetAttrPos "b" (elemAt sites (mod (i * step) count) i)) 22;
    in
    builtins.seq (foldl' (a: p: builtins.seq p (a + work 1)) 0 all) (map (p: [ (work 1) (p.line * 100 + p.column) ]) all);
in
genList (n: [ (waiting (n + 1)) (genList (one (n + 1)) 40) (kept (n + 1)) (genList (one 3) (n * 2)) ]) 10
