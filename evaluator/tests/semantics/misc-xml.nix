# --strict | toXML: functions, derivation, special characters, set order
builtins.toXML { b = "a<b>&\"'\n"; a = [ 1 null true ./x ]; f = { x, y ? 1, ... }@z: x; g = q: q; d = { type = "derivation"; drvPath = "p"; outPath = "o"; }; e = { }; }
