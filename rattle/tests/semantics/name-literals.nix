# --strict | true, false, null are names
let true = 0; null = 5; in [ true null (if false then 1 else 2) ]
