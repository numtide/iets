# --strict | toJSON of control characters and DEL
builtins.toJSON (builtins.fromJSON "\"\\u0001\\u001f\\u007f\\u2028\\b\\f\"")
