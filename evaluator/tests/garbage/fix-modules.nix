# small module systems, one after the other
# memory 86
let
  lib = import <nixpkgs/lib>;
  module = i: { config, ... }: {
    options.items = lib.mkOption { type = lib.types.attrsOf (lib.types.submodule ({ name, ... }: { options = { enable = lib.mkEnableOption name; port = lib.mkOption { type = lib.types.port; default = 80; }; lines = lib.mkOption { type = lib.types.lines; default = ""; }; }; })); default = { }; };
    config.items = lib.genAttrs (map (k: "item${toString k}") (lib.range 1 12)) (name: { enable = true; port = 1000 + i; lines = "a ${name}"; });
  };
  one = i: (lib.evalModules { modules = [ (module i) { items.item1.lines = "more"; items.item2.port = lib.mkForce i; } ]; }).config.items;
in
lib.foldl' (sum: i: sum + (one i).item2.port + lib.stringLength (one i).item1.lines + (one i).item9.port) 0 (lib.range 1 600)
