# --strict | inherited names in a rec with __overrides
let x = 1; in rec { inherit x; __overrides = { x = 5; }; y = x; }
