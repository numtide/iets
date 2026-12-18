let pkgs = rec { x = { v = y.v + 1; }; y = { v = x.v; }; }; in pkgs.x.v
