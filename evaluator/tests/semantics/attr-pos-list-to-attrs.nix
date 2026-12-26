# --strict | the position of a name of listToAttrs is that of `value` in its element, also with several origins and the same name twice
let
  element = name: value: { inherit name value; };
  mixed = builtins.listToAttrs [
    { name = "a"; value = 1; }
    (element "b" 2)
    { value = 3; name = "c"; }
    ({ name = "d"; } // { value = 4; })
    { name = "a"; value = 5; }
    (element "c" 6)
  ];
  same = builtins.listToAttrs (map (name: { inherit name; value = 1; }) [ "a" "b" ]);
  positions = set: map (name: let at = builtins.unsafeGetAttrPos name set; in [ name (if at == null then null else [ at.line at.column ]) ]) (builtins.attrNames set);
in
[ (positions mixed) (positions same) (positions (mixed // { b = 1; })) (positions (builtins.mapAttrs (_: v: v) mixed)) ]
