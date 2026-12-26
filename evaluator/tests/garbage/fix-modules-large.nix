# one module system with 3,000 options
# memory 31
let
  lib = import <nixpkgs/lib>;
  names = map (i: "option${toString i}") (lib.range 1 3000);
  module = {
    options.settings = lib.genAttrs names (name: lib.mkOption { type = lib.types.nullOr (lib.types.either lib.types.int lib.types.str); default = null; description = name; });
    config.settings = lib.genAttrs (lib.take 1500 names) (name: lib.mkDefault name);
  };
  more = i: { settings = lib.genAttrs (lib.take (i * 100) names) (name: lib.mkOverride (900 - i) i); };
  config = (lib.evalModules { modules = [ module ] ++ map more (lib.range 1 10); }).config;
in
builtins.hashString "sha256" (builtins.toJSON config)
