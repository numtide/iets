# --strict | context through each string builtin (key present = kept)
let b = builtins; c = b.appendContext "ab.c" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; }; k = x: b.hasContext x; in {
  substring = k (b.substring 0 1 c); substring-empty = k (b.substring 0 0 c); substring-past = k (b.substring 9 1 c); toString = k (toString c); interp = k "x${c}"; plus = k ("x" + c); concatSep = k (b.concatStringsSep "," [ "a" c ]); sep-unused = k (b.concatStringsSep c [ "a" ]); sep-empty = k (b.concatStringsSep c [ ]);
  replace-from = k (b.replaceStrings [ c ] [ "z" ] "ab.c"); replace-to-used = k (b.replaceStrings [ "a" ] [ c ] "xa"); replace-to-unused = k (b.replaceStrings [ "q" ] [ c ] "xa"); replace-in = k (b.replaceStrings [ "q" ] [ "" ] c);
  split = map (x: b.isString x && k x) (b.split "b" c); split-nomatch = map k (b.split "Q" c); match = map k (b.match "(a).*" c); splitVersion = map k (b.splitVersion "1.2");
  toJSON = k (b.toJSON { x = c; }); toJSON-name = b.attrNames { x = c; }; toXML = k (b.toXML c); baseNameOf = k (baseNameOf c); dirOf = k (dirOf c); hashString = k (b.hashString "sha256" c); stringLength = b.stringLength c;
  discard = k (b.unsafeDiscardStringContext c); discardOut = k (b.unsafeDiscardOutputDependency c); compare = c == "ab.c"; less = c < "b"; sort = map k (b.sort b.lessThan [ c "a" ]); toStringList = k (toString [ "a" c ]); fromJSON = b.tryEval (k (b.toString (b.fromJSON (b.unsafeDiscardStringContext "\"x\""))));
  placeholder = k (b.placeholder "out"); trace = k (b.trace c c); throwMsg = (b.tryEval (throw c)).success; getContext = b.getContext "x${c}${c}";
}
