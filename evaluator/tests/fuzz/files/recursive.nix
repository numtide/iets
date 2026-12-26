let
  z = { y = z; inherit x; };
  x = import ./set.nix;
in
z
