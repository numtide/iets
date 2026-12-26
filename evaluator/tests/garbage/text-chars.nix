# each character of a text on its own, as lib.stringToCharacters and lib.toUpper do
# memory 21
let
  lib = import <nixpkgs/lib>;
  text = builtins.readFile <nixpkgs/lib/lists.nix>;
  again = builtins.foldl' (text: _: lib.toLower (lib.toUpper text)) text (lib.range 1 40);
  escaped = lib.concatStrings (map (c: if c == "$" then "\\$" else c) (lib.stringToCharacters again));
in
map (builtins.hashString "sha256") [ again escaped ]
