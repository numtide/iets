{
  description = "d";
  inputs = {
    input.url = "path:./input";
    other = {
      url = "path:./other";
      inputs.input.follows = "input";
    };
    data = {
      url = "path:./sub";
      flake = false;
    };
  };
  outputs =
    { self, input, other, data }@inputs:
    {
      value = input.value + other.value;
      text = "a text";
      names = builtins.attrNames inputs;
      attrs = builtins.mapAttrs (_: builtins.attrNames) inputs;
      paths = map (flake: "${flake}") [ self input other data ];
      hashes = map (flake: flake.narHash) [ self input other data ];
      data = builtins.readFile "${data}/text";
      function = x: x;
      broken = throw "broken";
      packages.x86_64-linux = {
        default = derivation { name = "default"; system = "x86_64-linux"; builder = "${self}/builder"; };
        other = derivation { name = "other"; system = "x86_64-linux"; builder = "/b"; args = [ input ]; };
      };
      legacyPackages.x86_64-linux.set."a.b".c = 5;
    };
}
