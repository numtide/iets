# --strict | toJSON with bytes that are not UTF-8
builtins.toJSON (builtins.substring 0 1 "é")
