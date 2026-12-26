{
  outputs = { self }: {
    s = "${self}";
    sorted = builtins.sort builtins.lessThan [ "${self}" "/nix/store/m" "/nix/store/3" "/nix/store/x" "/nix/store/c" ];
    less = "${self}" < "/nix/store/h";
    split = builtins.split "[a-m]" (builtins.unsafeDiscardStringContext "${self}");
    match = builtins.match ".*/([0-9]*)([^-]*)-source" (builtins.unsafeDiscardStringContext "${self}");
    repl = builtins.replaceStrings [ "a" "b" "c" "1" ] [ "A" "B" "C" "_" ] (builtins.unsafeDiscardStringContext "${self}");
    sub = builtins.substring 11 5 "${self}";
    len = builtins.stringLength "${self}";
    hash = builtins.hashString "sha256" (builtins.unsafeDiscardStringContext "${self}");
    attr = builtins.attrNames { ${builtins.unsafeDiscardStringContext "${self}"} = 1; "/nix/store/m" = 2; "/nix/store/4" = 3; };
    file = "${builtins.toFile "x" (builtins.unsafeDiscardStringContext "${self}")}";
    nar = self.narHash;
    drv = (derivation { name = "x"; system = "x"; builder = "${self}/b"; }).drvPath;
    esc = builtins.toJSON [ "${self}" ];
    json = builtins.fromJSON (builtins.unsafeDiscardStringContext (builtins.toJSON { a = "${self}"; }));
    v = import ./v.nix;
  };
}
