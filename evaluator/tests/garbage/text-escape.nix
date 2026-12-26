# lib.escapeShellArgs, lib.escapeNixString and lib.escapeXML of many texts
# memory 91
let
  lib = import <nixpkgs/lib>;
  texts = lib.genList (i: "it's item ${toString i} with \"quotes\", \${dollars} & <tags>, which is a text of usual length") 40000;
  all = f: builtins.hashString "sha256" (lib.concatStringsSep " " (map f texts));
in
map all [ lib.escapeShellArg lib.strings.escapeNixString lib.escapeXML (lib.escape [ " " "'" ]) lib.escapeRegex ]
