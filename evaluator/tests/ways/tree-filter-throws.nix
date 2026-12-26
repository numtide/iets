# --json --strict | the filter of a tree fails after many files
# fails
let
  filter = path: _: if baseNameOf path == "nginx.nix" then throw "no ${baseNameOf path}" else true;
in
builtins.path { inherit filter; path = <nixpkgs> + "/nixos/modules/services"; name = "tree"; }
