# --strict | the hash of a long text is not that of a text that had the same place before
let
  inherit (builtins) concatStringsSep foldl' genList length unsafeDiscardStringContext;
  text = concatStringsSep "" (genList (i: "line ${toString i};") 100);
  # A list of another length each time, and few calls.
  waste = i: length (genList (x: x) (i * 7919 - i * 7919 / 1024 * 1024));
  path = i: (derivation {
    name = "n"; system = "s"; builder = "/b";
    script = toString (1000 + i) + text + toString (1000 + waste i);
  }).drvPath;
  all = foldl' (set: i: set // { ${unsafeDiscardStringContext (path i)} = i; }) { } (genList (i: i) 1500);
in { count = length (builtins.attrNames all); hash = builtins.hashString "sha256" (builtins.toJSON all); }
