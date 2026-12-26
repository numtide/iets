# --json --strict | trees that several threads read, with and without a filter
# parallel
let
  modules = <nixpkgs> + "/nixos/modules";
  tree = filter: path: builtins.path { inherit filter path; name = "tree"; };
  ends = suffix: path: builtins.match ".*${suffix}" (baseNameOf path) != null;
in
{
  all = tree (_: _: true) modules;
  whole = builtins.path { path = <nixpkgs> + "/nixos/tests"; };
  most = tree (path: type: type == "directory" || !ends "\\.nix" path) modules;
  few = tree (path: type: type != "directory" || !ends "services" path) modules;
  inside = map (sub: tree (path: _: !ends "default\\.nix" path) (modules + "/services/${sub}")) [ "web-apps" "misc" "networking" ];
  source = builtins.filterSource (_: type: type != "regular") modules;
  text = "${<nixpkgs> + "/pkgs/by-name/li"}";
}
