# --json --strict | derivations with nearly equal arguments, each made twice
let
  d = a: derivation ({ name = "x"; system = "s"; builder = "/b"; } // a);
  i = builtins.toFile "i" "i";
  twice = a: [ (d a).drvPath (d a).drvPath (d (a // { z = null; })).drvPath (d a).outPath ];
in map twice [
  { } { a = 1; } { a = "1"; } { a = true; } { a = [ 1 "2" ]; } { a = "1 2"; } { a = null; } { a = ""; } { __ignoreNulls = true; a = null; }
  { __structuredAttrs = true; a = 1; } { __structuredAttrs = true; a = "1"; } { __structuredAttrs = true; a = 1.0; } { __structuredAttrs = true; a = [ [ ] { } ]; }
  { __structuredAttrs = true; allowedReferences = [ ]; } { __structuredAttrs = true; outputs = [ "out" "dev" ]; } { outputs = [ "out" "dev" ]; } { outputs = [ "dev" "out" ]; }
  { a = i; } { a = builtins.unsafeDiscardStringContext i; } { a = "${i}"; } { args = [ "a" "b" ]; } { args = [ "a b" ]; }
  { outputHash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="; outputHashAlgo = "sha256"; } { outputHash = ""; outputHashAlgo = "sha256"; } { outputHash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"; outputHashAlgo = "sha256"; outputHashMode = "recursive"; }
  { exportReferencesGraph = [ "g" i ]; } { __contentAddressed = false; } { a.outPath = "/q"; } { a.__toString = _: "/q"; } { preferLocalBuild = true; } { __json = "{}"; }
  { "b c" = 1; } { passAsFile = [ "a" ]; a = "t"; } { requiredSystemFeatures = [ "kvm" ]; } { a = builtins.placeholder "out"; } { a = -0.0; } { a = 0.0; } { __structuredAttrs = true; a = -0.0; } { __structuredAttrs = true; a = 0.0; }
]
