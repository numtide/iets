# --strict --json | a frame can have old words of the operand stack in the places of `let` names that are not evaluated
# often
let
  parts = map (i: baseNameOf (let l = builtins.split "-" "1"; in builtins.concatStringsSep "/" [ ])) (builtins.genList (i: i * 2) 17);
  last = let t = builtins.tryEval 1; in if t.success then t.value else let s = { a = 1; }; in s // { b = 2; } // s;
in [ 1 parts last ]
