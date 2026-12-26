# removeAttrs with 60,000 lists of names for one large set.
# memory 230
let
  set = builtins.listToAttrs (
    builtins.genList (i: {
      name = "n${toString i}";
      value = i;
    }) 2000
  );
  names = i: [
    "n${toString (i - i / 2000 * 2000)}"
    "n${toString (i / 2000)}"
  ];
in
builtins.foldl' (a: i: a + builtins.length (builtins.attrNames (removeAttrs set (names i)))) 0 (
  builtins.genList (i: i) 60000
)
