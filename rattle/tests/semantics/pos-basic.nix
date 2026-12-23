# --strict | unsafeGetAttrPos of each form of definition
let l = import ./pos-lib.data; p = n: s: let r = builtins.unsafeGetAttrPos n s; in if r == null then null else "${toString r.line}:${toString r.column}"; b = builtins; in {
  plain = map (n: p n l) (b.attrNames l); nested = map (n: p n l.b) [ "c" "d" ]; missing = p "zz" l; formals = map (n: p n (b.functionArgs l.f)) [ "m" "n" ];
  update = map (n: p n (l // { a = 1; z = 1; })) [ "a" "b" "z" ]; remove = p "a" (removeAttrs l [ "b" ]); intersect = p "a" (b.intersectAttrs { a = 1; } l); mapA = p "a" (b.mapAttrs (n: v: v) l);
  zip = p "a" (b.zipAttrsWith (n: v: v) [ l ]); group = p "x" (b.groupBy (x: "x") [ 1 ]); lta = p "k" (b.listToAttrs [ { name = "k"; value = 1; } ]); json = p "a" (b.fromJSON "{\"a\":1}"); drv = p "name" (derivation { name = "d"; system = "x"; builder = "b"; }); drvOut = p "outPath" (derivation { name = "d"; system = "x"; builder = "b"; });
  try = p "value" (b.tryEval 1); part = p "right" (b.partition (x: true) [ ]); parse = p "name" (b.parseDrvName "a"); empty = p "a" { }; catch = p "a" (l // { }); readDir = p "a" (b.readDir ./tree); keys = b.attrNames (b.unsafeGetAttrPos "a" l);
}
