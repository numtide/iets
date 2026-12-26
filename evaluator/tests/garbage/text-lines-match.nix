# a parser that takes one line with a regular expression and keeps the rest
# memory 21
let
  inherit (builtins) elemAt match readFile stringLength substring;
  text = substring 0 60000 (readFile <nixpkgs/lib/lists.nix>);
  go = rest: count: let
      found = match "([^\n]*)\n(.*)" rest;
    in
    if found == null then count else go (elemAt found 1) (count + stringLength (elemAt found 0));
in
go text 0
