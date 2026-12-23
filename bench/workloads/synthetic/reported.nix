# Errors no tryEval catches: eval-jobs reports each job's after a deep
# unwind, so this counts the frames pushed and the report made of them.
let
  deep = n: if n == 0 then throw "leaf" else { v = deep (n - 1); }.v;
in
builtins.listToAttrs (
  builtins.genList (i: {
    name = "j${toString i}";
    value = deep 50;
  }) 1000
)
