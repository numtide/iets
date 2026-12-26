# --json --strict | derivations that need each other nearly up to max-call-depth. A helper that has to give up loses all that it did
let
  packages = builtins.genList (i: derivation {
    name = "p${toString i}"; system = "x"; builder = "b";
    inputs = builtins.genList (k: builtins.elemAt packages (i - 1 - k)) (if i < 5 then i else 5);
  }) 3300;
in builtins.hashString "sha256" (builtins.elemAt packages 3299).drvPath
