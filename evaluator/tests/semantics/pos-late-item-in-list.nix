# --strict | As pos-late-item, for a list in a list, and for a path with a value in it
{ a = 1; } // [ [ (../missing/folder/${"a" + "b"}/file.nix { first = 1; second = 2; third = 3; fourth = 4; }) ] ]
