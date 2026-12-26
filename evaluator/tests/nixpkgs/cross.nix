# One package in many package sets for other processors: some expensive items in one result.
let
  pkgs = import <nixpkgs> { };
  names = builtins.filter (name: builtins.match "(aarch64|riscv|arm|mips|power|ppc|raspi|musl|gnu|s390|loong|mingw).*" name != null) (
    builtins.attrNames pkgs.pkgsCross
  );
  path = name: builtins.tryEval pkgs.pkgsCross.${name}.git.drvPath;
in
builtins.listToAttrs (map (name: { inherit name; value = if (path name).success then (path name).value else null; }) names)
