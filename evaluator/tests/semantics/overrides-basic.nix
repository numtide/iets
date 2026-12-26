# --strict | __overrides changes what the other names see, also plain copies
rec { __overrides = { a = 2; n = 9; }; a = 1; b = a; c = a + 1; d = [ a ]; e = { inherit a; }; }
