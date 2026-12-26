# toXML and the text formats of lib.generators
# memory 123
let
  lib = import <nixpkgs/lib>;
  settings = lib.genAttrs (map (i: "section${toString i}") (lib.range 1 2000)) (name: lib.genAttrs (map (i: "key${toString i}") (lib.range 1 25)) (key: "${name}.${key}"));
  texts = [ (builtins.toXML settings) (lib.generators.toINI { } settings) (lib.generators.toPretty { } settings) (lib.generators.toKeyValue { } settings.section1) (lib.generators.toLua { } settings) ];
in
map (builtins.hashString "sha256") texts
