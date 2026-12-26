# --json --strict | the filter of a tree writes texts after many files
# again order
let
  filter = path: type: if type == "directory" then builtins.trace (baseNameOf path) true else true;
in
builtins.path { inherit filter; path = <nixpkgs> + "/nixos/modules/services"; name = "tree"; }
