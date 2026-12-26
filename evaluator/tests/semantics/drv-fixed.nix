# --strict | outputHash forms: base 16, base 32, base 64, SRI, empty, each algorithm, each mode
let d = x: let r = derivation ({ name = "f"; system = "x"; builder = "b"; } // x); in [ r.drvPath r.outPath ]; h = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"; b = builtins; c = f: b.convertHash { hash = h; hashAlgo = "sha256"; toHashFormat = f; }; in [
  (d { outputHash = h; outputHashAlgo = "sha256"; }) (d { outputHash = c "nix32"; outputHashAlgo = "sha256"; }) (d { outputHash = c "base64"; outputHashAlgo = "sha256"; }) (d { outputHash = c "sri"; }) (d { outputHash = c "sri"; outputHashAlgo = null; }) (d { outputHash = c "sri"; outputHashAlgo = "sha256"; })
  (d { outputHash = h; outputHashAlgo = "sha256"; outputHashMode = "recursive"; }) (d { outputHash = h; outputHashAlgo = "sha256"; outputHashMode = "nar"; }) (d { outputHash = h; outputHashAlgo = "sha256"; outputHashMode = "flat"; }) (d { outputHash = "sha256:${h}"; })
  (d { outputHash = "d41d8cd98f00b204e9800998ecf8427e"; outputHashAlgo = "md5"; }) (d { outputHash = "da39a3ee5e6b4b0d3255bfef95601890afd80709"; outputHashAlgo = "sha1"; outputHashMode = "recursive"; })
]
