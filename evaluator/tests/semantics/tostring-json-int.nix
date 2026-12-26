# --strict | toJSON { __toString returns an integer } is an error, toString accepts it
builtins.toJSON { __toString = _: 5; }
