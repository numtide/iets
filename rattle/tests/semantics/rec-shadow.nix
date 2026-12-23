# --strict | shadowing: let, lambda, rec, with
let a = 1; b = 10; in [ (let a = 2; in a) ((a: a) 3) (rec { a = 4; c = a; }).c (with { a = 5; z = 6; }; [ a z ]) ((x: x: x) 1 2) (({ a, b ? a }: [ a b ]) { a = 7; }) (let a = b; b = 8; in a) ((a@{ b ? 9, ... }: [ a b ]) { }) ]
