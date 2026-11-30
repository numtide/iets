let
  data = builtins.fromTOML ''
    [nested."$__toml_private_datetime"]
    value = 7

    [[items]]
    "$__toml_private_datetime" = "2026-11-29"
    other = 11
  '';
  escaped = builtins.fromTOML ''
    [item]
    "\u0024__toml_private_\u0064atetime" = "2026-11-30"
    actual = 2026-11-30
  '';
in
[
  data.nested."$__toml_private_datetime".value
  (builtins.head data.items)."$__toml_private_datetime"
  (builtins.head data.items).other
  escaped.item."$__toml_private_datetime"
]
