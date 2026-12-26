# --strict | with: an unused set is never forced; lexical names win; base names win
let x = 1; in with throw "never"; with { map = 5; x = 2; }; [ x (map (y: y) [ 1 ]) ]
