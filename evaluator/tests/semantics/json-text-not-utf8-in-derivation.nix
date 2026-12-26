# --strict | the JSON text of a derivation is not UTF-8: the error has no other line than that of the library
let
  d = derivation { name = "x"; system = "s"; builder = "/b"; __structuredAttrs = true; a = builtins.substring 0 1 "é"; };
in
builtins.toJSON d.outPath
