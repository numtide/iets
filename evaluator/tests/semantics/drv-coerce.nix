# --strict | attributes: Boolean, integer, float, null, nested list, set with outPath, path in args
(derivation { name = "d"; system = "x"; builder = "b"; t = true; f = false; i = 1; fl = 1.5; n = null; l = [ 1 [ "a" null ] [ ] "b" ]; o = { outPath = "/x"; }; s = { __toString = _: "S"; }; args = [ "-c" 1 true null [ "a" "b" ] ./tree/a-b ]; e = ""; q = "a\"b\\c\n\r\td"; "a b" = "c"; }).drvPath
