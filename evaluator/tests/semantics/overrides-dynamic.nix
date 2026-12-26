# --strict | dynamic names come after __overrides and see it
rec { __overrides = { a = 2; }; a = 1; ${"d${toString a}"} = a; }
