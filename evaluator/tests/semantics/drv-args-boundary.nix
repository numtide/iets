# --strict | args ["a b"] and ["a" "b"] are different derivations; the same for a list in an attribute they are equal
let d = a: x: (derivation { name = "d"; system = "x"; builder = "b"; args = a; v = x; }).drvPath; in [ (d [ "a b" ] 1 == d [ "a" "b" ] 1) (d [ ] "a b" == d [ ] [ "a" "b" ]) (d [ ] null == d [ ] "") (d [ ] null == d [ ] false) (d [ ] true == d [ ] 1) ]
