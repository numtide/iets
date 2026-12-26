# --strict | values that contain themselves: a helper goes through each of them one time
let
  package = i: derivation {
    name = "package-${toString i}";
    system = "x86_64-linux";
    builder = "/bin/sh";
    outputs = [ "out" "dev" ];
  };
  loop = i: let self = { a = self; b = self; c = { inherit self; again = self; }; d = i + 1; }; in self;
in
builtins.deepSeq (builtins.genList loop 200) (map package (builtins.genList (i: i) 30))
