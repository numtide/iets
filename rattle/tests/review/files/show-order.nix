# Prints each name of a value at the moment when `==` takes it.
let
  shown = path: value:
    if builtins.isAttrs value then
      builtins.mapAttrs (name: v: builtins.trace "${path}.${name}" (shown "${path}.${name}" v)) value
    else if builtins.isList value then
      builtins.genList (i: shown "${path}/${toString i}" (builtins.elemAt value i)) (builtins.length value)
    else value;
in value: value == shown "" value
