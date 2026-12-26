# --strict | position after a merge of nested definitions and of a dynamic name
let p = n: s: let r = builtins.unsafeGetAttrPos n s; in "${toString r.line}:${toString r.column}"; s = {
  a.b = 1;
  a = { c = 2; };
  a.${"d" + "e"} = 3;
}; in [ (p "a" s) (p "b" s.a) (p "c" s.a) (p "de" s.a) ]
