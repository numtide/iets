# --strict | map, filter, genList, sort, elemAt: the last argument is first; any, all, partition, groupBy, concatMap: the function is first
let t = builtins.trace; f = n: t "f-${n}"; l = n: t "l-${n}" [ 1 ]; b = builtins; in [
  (b.map (f "map" (x: x)) (l "map")) (b.filter (f "filter" (x: true)) (l "filter")) (b.genList (f "genList" (x: x)) (t "n-genList" 1))
  (b.sort (f "sort" (x: y: true)) (l "sort")) (b.elemAt (l "elemAt") (t "i-elemAt" 0)) (b.any (f "any" (x: true)) (l "any")) (b.all (f "all" (x: true)) (l "all"))
  (b.partition (f "partition" (x: true)) (l "partition")) (b.groupBy (f "groupBy" (x: "k")) (l "groupBy")) (b.concatMap (f "concatMap" (x: [ x ])) (l "concatMap"))
  (b.elem (t "x-elem" 1) (l "elem")) (b.mapAttrs (f "mapAttrs" (n: v: v)) (t "s-mapAttrs" { a = 1; })) (b.zipAttrsWith (f "zip" (n: v: v)) (t "l-zip" [ { a = 1; } ]))
]
