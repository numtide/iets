# --strict | a dynamic name that __overrides added is a duplicate
rec { __overrides = { a = 2; z = 1; }; a = 1; ${"z"  + ""} = a; }
