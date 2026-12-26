# --strict | `elem` finds a text that becomes a name while it evaluates the items before it
# often
let
  inherit (builtins) attrNames elem foldl' genList head length seq tail;
  nameOf = text: head (attrNames { ${text} = 1; });
  work = k: foldl' (a: i: a + i) k (genList (i: i) 100);
  # The two lists share their items, and the inner `elem` evaluates the name in one of them.
  shared = k: let
    items = [ (if elem 5 others then 1 else 2) (nameOf "shared-${toString k}") ] ++ genList (i: i + 6) 20;
    others = tail items;
  in elem ("shar" + "ed-${toString k}") items;
  # A collection writes the name into the list.
  alone = k: let name = nameOf "alone-${toString k}"; in
    elem ("al" + "one-${toString k}") ([ (seq name (work 1)) ] ++ genList work 40 ++ [ name 3 4 ]);
  known = k: let text = "known-${toString k}"; in [ (elem text [ (work 1) (nameOf text) ]) (elem text [ (nameOf "${text}?") (work 2) "known" ]) ];
in map (k: [ (shared k) (alone k) (known k) ]) (genList (k: k) 15)
