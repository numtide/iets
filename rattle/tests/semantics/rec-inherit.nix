# --strict | rec with inherit: outer scope for inherit a, own scope for inherit (s) a
let a = 1; s = { q = "outer"; }; in rec { inherit a; b = a; s = { q = "inner"; }; inherit (s) q; }
