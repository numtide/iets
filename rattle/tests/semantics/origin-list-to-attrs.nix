# --strict | the trace of an error in a value of listToAttrs names the right element, also if two have the same name
let
  element = name: value: { inherit name value; };
  set = builtins.listToAttrs [ (element "a" 1) (element "b" (1 + "x")) (element "c" (throw "c")) (element "b" (throw "second")) ];
in
[ set.a set.b ]
