# --json --strict | what the evaluator remembers about one result is not wrong for the next one, which can have the same places
# often
let
  inherit (builtins) concatStringsSep elemAt genList length listToAttrs unsafeDiscardStringContext;
  big = listToAttrs (genList (i: { name = "n${toString i}"; value = i; }) 300);
  one = i: listToAttrs [ { name = "n${toString i}"; value = 1000 + i; } ];
  search = i: let set = ((big // one 1) // { y = i; }) // one 2; in [ set.y set.n1 set.n7 set.y ];
  remove = i: let list = [ (elemAt [ "a" "b" "c" "d" ] (i - i / 4 * 4)) ]; in removeAttrs { a = 1; b = 2; c = 3; d = 4; } list;
  text = concatStringsSep "" (genList (i: "line ${toString i};") 100);
  path = i: unsafeDiscardStringContext (derivation { name = "n"; system = "s"; builder = "/b"; script = toString (1000 + i) + text; }).drvPath;
  position = i: (builtins.unsafeGetAttrPos "b" (listToAttrs ([ { name = "a"; value = i; } ({ name = "b"; } // { value = 1; }) ] ++ genList (k: { name = "c${toString k}"; value = i; }) i))).line;
  # The first result that needs a file is not the first one.
  file = i: if i < 26 then null else [ (import ./files/numbers.nix).sum (elemAt (import ./files/numbers.nix).list (i / 3)) (length (import ./files/function.nix { a = i; }).g) ];
  # Few calls for each result, so that a collection does not come before the next one.
  short = i: "text number ${toString (i / 7)} that is long enough";
in genList search 100 ++ genList remove 100 ++ genList path 100 ++ genList (i: position (i - i / 5 * 5)) 100 ++ genList file 100 ++ genList short 100
