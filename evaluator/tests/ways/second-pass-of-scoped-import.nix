# --json --strict | the second pass has one thread and a part of the heap that a helper shared, and it collects at each step
# often
# fails
builtins.scopedImport { q = 1; } ./files/fails-late.nix
