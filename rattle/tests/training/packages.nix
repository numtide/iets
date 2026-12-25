# Packages of several languages.
let
  pkgs = import <nixpkgs> { system = "x86_64-linux"; config = { }; };
  some = set: names: map (name: set.${name}.drvPath) names;
in
some pkgs [ "blender" "libreoffice" "qemu" "chromium" "rustc" "julia" "octave" "gdb" "llvm" "kubernetes" ]
++ some pkgs.python3Packages [ "numpy" "scipy" "django" "torch" "jupyter" ]
++ some pkgs.haskellPackages [ "pandoc" "lens" "aeson" ]
++ some pkgs.perlPackages [ "Moose" "DBI" ]
++ map (name: builtins.toJSON pkgs.${name}.meta) [ "hello" "bash" "curl" ]
