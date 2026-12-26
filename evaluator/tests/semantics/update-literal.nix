# --strict | // with a literal on one side: names, values, places, order
let
  many = builtins.listToAttrs (builtins.genList (i: { name = "n${toString i}"; value = i; }) 300);
  names = s: builtins.length (builtins.attrNames s);
  both = a: [
    (a // { b = a; })
    ({ b = a; } // a)
    (a // { inherit a; } // { c = x: x; })
  ];
  place = name: s: (builtins.unsafeGetAttrPos name s).line or null;
  left = { a = 1; b = 1; };
  pairs = v: [
    (left // { b = v; })
    ({ b = v; } // left)
  ];
  tried = e: (builtins.tryEval (builtins.seq e "a value")).value;
in
{
  sets = map (a: map builtins.attrNames (both a)) [ { } { a = 1; } { a = 1; b = 2; } (removeAttrs { a = 1; } [ "a" ]) ];
  values = map (s: s.b) (pairs 2);
  places = map (s: [ (place "a" s) (place "b" s) ]) (pairs 2);
  large = map names [ (many // { a = 1; }) ({ a = 1; } // many) (many // { n1 = 1; }) ];
  late = (many // { n1 = "new"; }).n1 + ({ n1 = "old"; x = "x"; } // { x = "y"; }).n1;
  recursive = let s = { a = 1; } // { b = s.a + 1; }; in s.b;
  lazy = names ({ a = throw "a"; } // { b = throw "b"; });
  errors = map tried [ ((throw "left") // { a = 1; }) ({ a = 1; } // (throw "right")) ];
  order = builtins.trace "1" ((builtins.trace "3" { a = 1; }) // (builtins.trace "2" { b = 1; }));
}
