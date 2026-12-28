# --strict | A list has the position of its first item, also if this is a long value with a relative path
[ (import ./missing/folder/file.nix { first = 1; second = 2; third = 3; fourth = 4; }) ] // { a = 1; }
