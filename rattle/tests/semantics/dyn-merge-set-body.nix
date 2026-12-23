# --strict | a = { ... } after a.b = ..: the body sees the outer scope
let x = "outer"; in { a.x = 1; a = { y = x; }; a.${"z" + ""} = 3; }
