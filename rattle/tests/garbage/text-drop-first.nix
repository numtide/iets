# a parser that keeps the rest of its text: substring 1 (-1)
# memory 32
let
  inherit (builtins) foldl' genList substring stringLength readFile;
  text = readFile <nixpkgs/lib/lists.nix>;
  count = text: spaces: if text == "" then spaces else count (substring 1 (-1) text) (if substring 0 1 text == " " then spaces + 1 else spaces);
  # The parts have less than 10,000 characters, because each call is one level deeper.
  part = sum: i: sum + count (substring (i * 40) 9000 text) 0;
in
foldl' part 0 (genList (i: i) 20)
