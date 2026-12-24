# Package names available both at the top level and in the Python package set.
# lib.intersectLists probes the same list once per Python attribute.
let
  pkgs = import <nixpkgs> { config = {}; overlays = []; };
in
pkgs.lib.intersectLists (builtins.attrNames pkgs) (builtins.attrNames pkgs.python3Packages)
