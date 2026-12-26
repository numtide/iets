# == of two sets, and each value makes garbage.
let
  work = k: builtins.length (builtins.filter (x: x == "") (builtins.genList (i: "${toString (i + k)}-text") 200000));
  set =
    k:
    builtins.listToAttrs (
      builtins.genList (i: {
        name = "n${toString i}";
        value = work (k + i);
      }) 60
    );
in
set 1 == set 2
