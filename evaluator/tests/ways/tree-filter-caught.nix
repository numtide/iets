# --json --strict | tryEval catches the error of a filter, and other trees come after it
let
  modules = <nixpkgs> + "/nixos/modules";
  tree = filter: builtins.path { inherit filter; path = modules; name = "tree"; };
  tried = name: builtins.tryEval (tree (path: _: baseNameOf path != name || throw "no ${name}"));
in
{
  caught = map tried [ "nginx.nix" "xserver.nix" "nobody.nix" "all-hardware.nix" ];
  after = tree (path: _: baseNameOf path != "nginx.nix");
}
